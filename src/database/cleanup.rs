//! Periodic database hygiene and orphan MP3 storage cleanup.
//!
//! Runs in the background to prevent unbounded SQLite and disk growth by pruning:
//! 1. Expired sessions
//! 2. Old `access_attempts` records (> 7 days)
//! 3. Old `audit_log` records (> `AUDIT_LOG_RETENTION_DAYS`)
//! 4. Unreferenced temporary `guest` accounts (> 24 hours old)
//! 5. Orphaned `.mp3` files in `upload_dir` not referenced by `music_requests`

use sqlx::SqlitePool;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tracing::{info, warn};

use crate::database::library::enforce_library_disk_quota;
use crate::database::models::load_station_rules;
use crate::security::tokens::cleanup_expired_sessions;

/// How frequently the background cleanup task runs.
pub const CLEANUP_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Minimum age an unreferenced `.mp3` file must reach before deletion,
/// avoiding races with active uploads or downloads.
pub const ORPHAN_MP3_MIN_AGE: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CleanupStats {
    pub expired_sessions: u64,
    pub old_access_attempts: u64,
    pub old_audit_logs: u64,
    pub orphaned_guests: u64,
    pub orphan_mp3_files: u64,
}

impl CleanupStats {
    pub fn total(&self) -> u64 {
        self.expired_sessions
            + self.old_access_attempts
            + self.old_audit_logs
            + self.orphaned_guests
            + self.orphan_mp3_files
    }
}

/// Spawn the background cleanup task, running every 15 minutes until aborted.
pub fn spawn_cleanup_task(
    pool: SqlitePool,
    upload_dir: PathBuf,
    audit_retention_days: i64,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(CLEANUP_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            ticker.tick().await;
            match run_cleanup_once(&pool, &upload_dir, audit_retention_days, ORPHAN_MP3_MIN_AGE)
                .await
            {
                Ok(stats) if stats.total() > 0 => {
                    info!(
                        "Periodic cleanup removed {} expired sessions, {} old access attempts, {} old audit logs, {} orphaned guests, {} orphan MP3 files.",
                        stats.expired_sessions,
                        stats.old_access_attempts,
                        stats.old_audit_logs,
                        stats.orphaned_guests,
                        stats.orphan_mp3_files
                    );
                }
                Ok(_) => {}
                Err(err) => {
                    warn!("Periodic database/storage cleanup failed: {err}");
                }
            }
        }
    })
}

/// Execute a single cleanup sweep across SQLite and `upload_dir`.
pub async fn run_cleanup_once(
    pool: &SqlitePool,
    upload_dir: &Path,
    audit_retention_days: i64,
    mp3_min_age: Duration,
) -> Result<CleanupStats, sqlx::Error> {
    let expired_sessions = cleanup_expired_sessions(pool).await?;

    let old_access_attempts = sqlx::query(
        "DELETE FROM access_attempts WHERE datetime(created_at) IS NULL OR datetime(created_at) < datetime('now', '-7 days')",
    )
    .execute(pool)
    .await?
    .rows_affected();

    let audit_window = format!("-{} days", audit_retention_days.max(1));
    let old_audit_logs = sqlx::query(
        "DELETE FROM audit_log WHERE datetime(timestamp) IS NULL OR datetime(timestamp) < datetime('now', ?)",
    )
    .bind(&audit_window)
    .execute(pool)
    .await?
    .rows_affected();

    let orphaned_guests = sqlx::query(
        r#"DELETE FROM users
           WHERE role = 'guest'
             AND datetime(created_at) < datetime('now', '-24 hours')
             AND NOT EXISTS (SELECT 1 FROM sessions s WHERE s.user_id = users.id)
             AND NOT EXISTS (SELECT 1 FROM music_requests r WHERE r.user_id = users.id OR r.reviewed_by = users.id)
             AND NOT EXISTS (SELECT 1 FROM audit_log a WHERE a.user_id = users.id)
             AND NOT EXISTS (SELECT 1 FROM access_links l WHERE l.created_by = users.id OR l.used_by = users.id)
             AND NOT EXISTS (SELECT 1 FROM invite_codes i WHERE i.created_by = users.id)
             AND NOT EXISTS (SELECT 1 FROM audio_channels c WHERE c.created_by = users.id)
             AND NOT EXISTS (SELECT 1 FROM api_keys k WHERE k.user_id = users.id)
             AND NOT EXISTS (SELECT 1 FROM user_bans b WHERE b.user_id = users.id AND b.is_active = 1)"#,
    )
    .execute(pool)
    .await?
    .rows_affected();

    let rules = load_station_rules(pool).await;
    if rules.library_max_mb > 0 {
        let _ = enforce_library_disk_quota(pool, rules.library_max_mb).await;
    }

    let referenced_paths: Vec<String> = sqlx::query_scalar(
        "SELECT mp3_path FROM music_requests WHERE mp3_path IS NOT NULL AND mp3_path != '' \
         UNION \
         SELECT mp3_path FROM media_library WHERE mp3_path IS NOT NULL AND mp3_path != '' \
         UNION \
         SELECT file_path FROM soundboard_clips WHERE file_path IS NOT NULL AND file_path != ''",
    )
    .fetch_all(pool)
    .await?;

    let dir = upload_dir.to_path_buf();
    let orphan_mp3_files = tokio::task::spawn_blocking(move || {
        cleanup_orphan_mp3s(&dir, &referenced_paths, mp3_min_age)
    })
    .await
    .unwrap_or(0);

    Ok(CleanupStats {
        expired_sessions,
        old_access_attempts,
        old_audit_logs,
        orphaned_guests,
        orphan_mp3_files,
    })
}

fn normalize_filename(name: &str) -> String {
    if cfg!(windows) {
        name.to_ascii_lowercase()
    } else {
        name.to_string()
    }
}

fn extract_normalized_basename(raw_path: &str) -> Option<String> {
    let from_path = Path::new(raw_path)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty());
    let name = from_path.or_else(|| {
        raw_path
            .rsplit(['/', '\\'])
            .next()
            .filter(|s| !s.is_empty())
    })?;
    Some(normalize_filename(name))
}

fn cleanup_orphan_mp3s(
    upload_dir: &Path,
    referenced_paths: &[String],
    mp3_min_age: Duration,
) -> u64 {
    if !upload_dir.is_dir() {
        return 0;
    }

    let mut referenced_canonical = HashSet::new();
    let mut referenced_names = HashSet::new();

    for raw in referenced_paths {
        if let Some(name) = extract_normalized_basename(raw) {
            referenced_names.insert(name);
        }
        if let Ok(canon) = fs::canonicalize(Path::new(raw)) {
            referenced_canonical.insert(canon);
        }
    }

    let entries = match fs::read_dir(upload_dir) {
        Ok(e) => e,
        Err(err) => {
            warn!(
                "Could not read upload directory {} during orphan cleanup: {err}",
                upload_dir.display()
            );
            return 0;
        }
    };

    let now = SystemTime::now();
    let mut removed = 0u64;

    for entry in entries.flatten() {
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if !meta.is_file() {
            continue;
        }

        let is_mp3 = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mp3"));
        if !is_mp3 {
            continue;
        }

        let name_referenced = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(normalize_filename)
            .is_some_and(|name| referenced_names.contains(&name));
        let canonical_referenced = fs::canonicalize(&path)
            .ok()
            .is_some_and(|canon| referenced_canonical.contains(&canon));

        if name_referenced || canonical_referenced {
            continue;
        }

        let is_old_enough = if mp3_min_age.is_zero() {
            true
        } else {
            meta.modified()
                .ok()
                .and_then(|mtime| now.duration_since(mtime).ok())
                .is_some_and(|age| age >= mp3_min_age)
        };
        if !is_old_enough {
            continue;
        }

        match fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(err) => {
                warn!("Failed to remove orphan MP3 {}: {err}", path.display());
            }
        }
    }

    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::db::connect_in_memory;
    use crate::database::models::{init_db, seed_super_admin};
    use crate::security::tokens::{generate_session_token, utc_offset_iso};
    use tempfile::tempdir;

    #[tokio::test]
    async fn cleanup_prunes_stale_records_and_orphan_mp3s_while_preserving_active_data() {
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();
        let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();

        // 1. Sessions: 1 expired (ISO-8601 format) + 1 active
        let _active_tok = generate_session_token(&pool, admin_id, "127.0.0.1", 30)
            .await
            .unwrap();
        let expired_iso = utc_offset_iso(-15);
        sqlx::query(
            "INSERT INTO sessions (user_id, token, ip_address, expires_at) VALUES (?, 'expired_hash', '127.0.0.1', ?)",
        )
        .bind(admin_id)
        .bind(&expired_iso)
        .execute(&pool)
        .await
        .unwrap();

        // 2. Access attempts: 1 old (>7d) + 1 recent
        sqlx::query(
            "INSERT INTO access_attempts (ip_address, reason, created_at) VALUES ('198.51.100.1', 'old', datetime('now', '-10 days'))",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO access_attempts (ip_address, reason, created_at) VALUES ('198.51.100.2', 'recent', datetime('now', '-1 hour'))",
        )
        .execute(&pool)
        .await
        .unwrap();

        // 3. Audit log: 1 old (>30d) + 1 recent
        sqlx::query(
            "INSERT INTO audit_log (user_id, action, details, timestamp) VALUES (?, 'old_event', 'old', datetime('now', '-45 days'))",
        )
        .bind(admin_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO audit_log (user_id, action, details, timestamp) VALUES (?, 'recent_event', 'new', datetime('now', '-2 days'))",
        )
        .bind(admin_id)
        .execute(&pool)
        .await
        .unwrap();

        // 4. Guests:
        //    - guest_orphan: >24h old, no references -> SHOULD BE DELETED
        //    - guest_recent: <24h old, no references -> PRESERVED
        //    - guest_with_request: >24h old, owns music_request -> PRESERVED
        //    - guest_with_active_session: >24h old, has active session -> PRESERVED
        //    - guest_with_ban: >24h old, has active ban -> PRESERVED
        //    - regular_user: >24h old, role='user', no references -> PRESERVED
        let orphan_guest_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash, role, created_at) VALUES ('guest_orphan', 'x', 'guest', datetime('now', '-48 hours')) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        // Also attach an expired session & expired audit log to orphan_guest;
        // both are removed earlier in the same cleanup pass so the guest becomes prunable.
        sqlx::query(
            "INSERT INTO sessions (user_id, token, ip_address, expires_at) VALUES (?, 'orphan_expired_sess', '127.0.0.1', datetime('now', '-1 hour'))",
        )
        .bind(orphan_guest_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO audit_log (user_id, action, timestamp) VALUES (?, 'guest_login', datetime('now', '-45 days'))",
        )
        .bind(orphan_guest_id)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO users (username, password_hash, role, created_at) VALUES ('guest_recent', 'x', 'guest', datetime('now', '-2 hours'))",
        )
        .execute(&pool)
        .await
        .unwrap();

        let guest_req_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash, role, created_at) VALUES ('guest_with_req', 'x', 'guest', datetime('now', '-72 hours')) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();

        let guest_sess_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash, role, created_at) VALUES ('guest_active_sess', 'x', 'guest', datetime('now', '-72 hours')) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let _guest_tok = generate_session_token(&pool, guest_sess_id, "127.0.0.1", 30)
            .await
            .unwrap();

        let guest_ban_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash, role, created_at) VALUES ('guest_banned', 'x', 'guest', datetime('now', '-72 hours')) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO user_bans (user_id, reason, is_active) VALUES (?, 'abuse', 1)",
        )
        .bind(guest_ban_id)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO users (username, password_hash, role, created_at) VALUES ('regular_user', 'x', 'user', datetime('now', '-72 hours'))",
        )
        .execute(&pool)
        .await
        .unwrap();

        // 5. MP3 files in upload_dir
        let tmp = tempdir().unwrap();
        let referenced_mp3 = tmp.path().join("referenced.mp3");
        let orphan_mp3 = tmp.path().join("orphan.mp3");
        let note_txt = tmp.path().join("keep.txt");
        fs::write(&referenced_mp3, b"ID3referenced").unwrap();
        fs::write(&orphan_mp3, b"ID3orphan").unwrap();
        fs::write(&note_txt, b"not an mp3").unwrap();

        sqlx::query(
            "INSERT INTO music_requests (user_id, title, artist, status, source_type, mp3_path) VALUES (?, 'Keep Track', 'Artist', 'approved', 'upload', ?)",
        )
        .bind(guest_req_id)
        .bind(referenced_mp3.to_string_lossy().as_ref())
        .execute(&pool)
        .await
        .unwrap();

        // First run with 1-hour MP3 age threshold: DB records are cleaned,
        // but fresh orphan.mp3 is preserved against upload/download races.
        let stats1 = run_cleanup_once(&pool, tmp.path(), 30, Duration::from_secs(3600))
            .await
            .unwrap();
        assert_eq!(stats1.expired_sessions, 2);
        assert_eq!(stats1.old_access_attempts, 1);
        assert_eq!(stats1.old_audit_logs, 2);
        assert_eq!(stats1.orphaned_guests, 1);
        assert_eq!(stats1.orphan_mp3_files, 0);
        assert!(orphan_mp3.exists());
        assert!(referenced_mp3.exists());
        assert!(note_txt.exists());

        // Second run with zero MP3 age threshold: orphan.mp3 is deleted,
        // while referenced.mp3 and keep.txt remain intact.
        let stats2 = run_cleanup_once(&pool, tmp.path(), 30, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(stats2.expired_sessions, 0);
        assert_eq!(stats2.old_access_attempts, 0);
        assert_eq!(stats2.old_audit_logs, 0);
        assert_eq!(stats2.orphaned_guests, 0);
        assert_eq!(stats2.orphan_mp3_files, 1);
        assert!(!orphan_mp3.exists());
        assert!(referenced_mp3.exists());
        assert!(note_txt.exists());

        // Verify surviving DB state
        let remaining_sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(remaining_sessions, 2);

        let remaining_attempts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM access_attempts")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(remaining_attempts, 1);

        let remaining_audits: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(remaining_audits, 1);

        let remaining_users: Vec<String> =
            sqlx::query_scalar("SELECT username FROM users ORDER BY username")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            remaining_users,
            vec![
                "admin",
                "guest_active_sess",
                "guest_banned",
                "guest_recent",
                "guest_with_req",
                "regular_user",
            ]
        );

        // Old guest owning an API key must NOT be deleted by orphan guest cleanup
        let api_guest_id: i64 = sqlx::query(
            "INSERT INTO users (username, password_hash, role, created_at) VALUES ('guest_api_owner', '', 'guest', datetime('now', '-5 days'))",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let (_, _) = crate::security::api_keys::create_api_key(
            &pool,
            "GuestBot",
            "guest",
            api_guest_id,
            None,
        )
        .await
        .unwrap();
        let stats3 = run_cleanup_once(&pool, tmp.path(), 30, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(stats3.orphaned_guests, 0);
        let key_still_exists: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM api_keys WHERE user_id = ?")
                .bind(api_guest_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(key_still_exists, 1);
    }
}
