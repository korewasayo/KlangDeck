//! Media Library indexing, source-URL & SHA-256 deduplication, reference-safe
//! MP3 deletion, and LRU disk-quota enforcement.

use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{FromRow, SqlitePool};
use std::fs;
use std::io::Read;
use std::path::Path;

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct MediaLibraryRow {
    pub id: i64,
    pub title: String,
    pub artist: String,
    pub mp3_path: String,
    pub file_sha256: Option<String>,
    pub canonical_source_url: Option<String>,
    pub file_size_bytes: i64,
    pub duration_seconds: f64,
    pub loudness_lufs: Option<f64>,
    pub thumbnail_url: String,
    pub source_type: String,
    pub play_count: i64,
    pub last_played_at: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone)]
pub struct LibraryRegistrationResult {
    pub library_id: i64,
    pub mp3_path: String,
    pub reused_existing: bool,
    pub loudness_lufs: Option<f64>,
}

/// Normalize a media URL so equivalent links (e.g. `youtu.be/<id>`, `music.youtube.com`,
/// tracking query parameters) map to a single canonical deduplication key.
pub fn canonicalize_source_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))?;

    // Strip URL fragment first
    let without_frag = rest.split('#').next().unwrap_or(rest);
    let (authority, path_and_query) = match without_frag.find('/') {
        Some(idx) => (&without_frag[..idx], &without_frag[idx..]),
        None => (without_frag, "/"),
    };

    // Reject embedded credentials
    if authority.contains('@') || authority.is_empty() {
        return None;
    }

    let host = authority
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }

    let (path, query) = match path_and_query.find('?') {
        Some(idx) => (&path_and_query[..idx], Some(&path_and_query[idx + 1..])),
        None => (path_and_query, None),
    };

    // YouTube canonicalization -> https://www.youtube.com/watch?v=<id>
    if host == "youtu.be" {
        let vid = path.trim_matches('/').split('/').next().unwrap_or("");
        if is_valid_id_segment(vid) {
            return Some(format!("https://www.youtube.com/watch?v={vid}"));
        }
    }
    if host == "youtube.com" || host.ends_with(".youtube.com") {
        let trimmed_path = path.trim_matches('/');
        if trimmed_path == "watch" {
            if let Some(q) = query {
                for pair in q.split('&') {
                    if let Some(vid) = pair.strip_prefix("v=") {
                        if is_valid_id_segment(vid) {
                            return Some(format!("https://www.youtube.com/watch?v={vid}"));
                        }
                    }
                }
            }
        } else if let Some(vid) = trimmed_path
            .strip_prefix("shorts/")
            .or_else(|| trimmed_path.strip_prefix("embed/"))
            .map(|s| s.split('/').next().unwrap_or(""))
        {
            if is_valid_id_segment(vid) {
                return Some(format!("https://www.youtube.com/watch?v={vid}"));
            }
        }
    }

    // Spotify track canonicalization -> https://open.spotify.com/track/<id>
    if host == "open.spotify.com" || host == "play.spotify.com" {
        let segments: Vec<&str> = path
            .trim_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        // Handle optional locale segment like /intl-de/track/<id>
        for win in segments.windows(2) {
            if win[0] == "track" && is_valid_id_segment(win[1]) {
                return Some(format!("https://open.spotify.com/track/{}", win[1]));
            }
        }
    }

    // Generic media URL: lowercase host, normalized path, strip common tracking params
    let clean_path = path.trim_end_matches('/');
    let mut kept_params: Vec<&str> = query
        .unwrap_or("")
        .split('&')
        .filter(|p| !p.is_empty())
        .filter(|p| {
            let key = p.split('=').next().unwrap_or("").to_ascii_lowercase();
            !matches!(
                key.as_str(),
                "si" | "feature" | "pp" | "t" | "index" | "fbclid" | "gclid"
            ) && !key.starts_with("utm_")
        })
        .collect();
    kept_params.sort_unstable();

    if kept_params.is_empty() {
        Some(format!("https://{host}{clean_path}"))
    } else {
        Some(format!("https://{host}{clean_path}?{}", kept_params.join("&")))
    }
}

fn is_valid_id_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg.len() <= 64
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Stream a file in 64 KiB chunks to compute its SHA-256 hex digest and size in bytes.
pub fn compute_file_sha256_and_size(path: &Path) -> std::io::Result<(String, u64)> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65_536];
    let mut total: u64 = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((hex::encode(hasher.finalize()), total))
}

/// Look up an existing library entry by canonicalized source URL, verifying the MP3 exists on disk.
pub async fn find_library_by_source_url(
    pool: &SqlitePool,
    raw_url: &str,
) -> Result<Option<MediaLibraryRow>, sqlx::Error> {
    let Some(canonical) = canonicalize_source_url(raw_url) else {
        return Ok(None);
    };
    let rows: Vec<MediaLibraryRow> = sqlx::query_as(
        "SELECT id, title, artist, mp3_path, file_sha256, canonical_source_url, \
                file_size_bytes, duration_seconds, loudness_lufs, thumbnail_url, \
                source_type, play_count, last_played_at, created_at \
         FROM media_library \
         WHERE canonical_source_url = ? \
         ORDER BY id DESC LIMIT 5",
    )
    .bind(&canonical)
    .fetch_all(pool)
    .await?;

    for row in rows {
        if Path::new(&row.mp3_path).is_file() {
            return Ok(Some(row));
        }
    }
    Ok(None)
}

/// Look up an existing library entry by SHA-256 content hash, verifying the MP3 exists on disk.
pub async fn find_library_by_sha256(
    pool: &SqlitePool,
    sha256: &str,
) -> Result<Option<MediaLibraryRow>, sqlx::Error> {
    let rows: Vec<MediaLibraryRow> = sqlx::query_as(
        "SELECT id, title, artist, mp3_path, file_sha256, canonical_source_url, \
                file_size_bytes, duration_seconds, loudness_lufs, thumbnail_url, \
                source_type, play_count, last_played_at, created_at \
         FROM media_library \
         WHERE file_sha256 = ? \
         ORDER BY id DESC LIMIT 5",
    )
    .bind(sha256)
    .fetch_all(pool)
    .await?;

    for row in rows {
        if Path::new(&row.mp3_path).is_file() {
            return Ok(Some(row));
        }
    }
    Ok(None)
}

/// Register a newly downloaded or uploaded MP3 in `media_library`, deduplicating
/// by canonical source URL or SHA-256 file hash. When an existing live library file
/// matches, removes the redundant `mp3_path` (if distinct) and returns the existing entry.
#[allow(clippy::too_many_arguments)]
pub async fn register_or_dedup_media(
    pool: &SqlitePool,
    title: &str,
    artist: &str,
    mp3_path: &Path,
    raw_source_url: Option<&str>,
    duration_seconds: f64,
    loudness_lufs: Option<f64>,
    thumbnail_url: &str,
    source_type: &str,
) -> Result<LibraryRegistrationResult, sqlx::Error> {
    let path_for_hash = mp3_path.to_path_buf();
    let (file_sha256, file_size_bytes) = tokio::task::spawn_blocking(move || {
        compute_file_sha256_and_size(&path_for_hash)
    })
    .await
    .ok()
    .and_then(Result::ok)
    .unwrap_or_else(|| (String::new(), 0));

    let canonical_url = raw_source_url.and_then(canonicalize_source_url);
    let new_path_str = mp3_path.to_string_lossy().into_owned();

    // 1. Check SHA-256 deduplication first (exact audio match across uploads & downloads)
    if !file_sha256.is_empty() {
        if let Some(existing) = find_library_by_sha256(pool, &file_sha256).await? {
            if existing.mp3_path != new_path_str {
                let _ = fs::remove_file(mp3_path);
            }
            if existing.canonical_source_url.is_none() && canonical_url.is_some() {
                let _ = sqlx::query(
                    "UPDATE media_library SET canonical_source_url = ? WHERE id = ?",
                )
                .bind(canonical_url.as_deref())
                .bind(existing.id)
                .execute(pool)
                .await;
            }
            return Ok(LibraryRegistrationResult {
                library_id: existing.id,
                mp3_path: existing.mp3_path,
                reused_existing: true,
                loudness_lufs: existing.loudness_lufs.or(loudness_lufs),
            });
        }
    }

    // 2. Check canonical URL deduplication
    if let Some(ref url) = canonical_url {
        if let Some(existing) = find_library_by_source_url(pool, url).await? {
            if existing.mp3_path != new_path_str {
                let _ = fs::remove_file(mp3_path);
            }
            return Ok(LibraryRegistrationResult {
                library_id: existing.id,
                mp3_path: existing.mp3_path,
                reused_existing: true,
                loudness_lufs: existing.loudness_lufs.or(loudness_lufs),
            });
        }
    }

    // 3. Insert new library record
    let sha_opt = if file_sha256.is_empty() {
        None
    } else {
        Some(file_sha256.as_str())
    };
    let clean_source_type = if source_type == "upload" {
        "upload"
    } else {
        "download"
    };
    let res = sqlx::query(
        "INSERT INTO media_library \
         (title, artist, mp3_path, file_sha256, canonical_source_url, file_size_bytes, \
          duration_seconds, loudness_lufs, thumbnail_url, source_type) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(mp3_path) DO UPDATE SET \
             title = excluded.title, \
             artist = excluded.artist, \
             file_sha256 = COALESCE(excluded.file_sha256, media_library.file_sha256), \
             canonical_source_url = COALESCE(excluded.canonical_source_url, media_library.canonical_source_url), \
             file_size_bytes = excluded.file_size_bytes, \
             duration_seconds = excluded.duration_seconds, \
             loudness_lufs = COALESCE(excluded.loudness_lufs, media_library.loudness_lufs), \
             thumbnail_url = CASE WHEN excluded.thumbnail_url != '' THEN excluded.thumbnail_url ELSE media_library.thumbnail_url END \
         RETURNING id",
    )
    .bind(title)
    .bind(artist)
    .bind(&new_path_str)
    .bind(sha_opt)
    .bind(canonical_url.as_deref())
    .bind(file_size_bytes as i64)
    .bind(duration_seconds)
    .bind(loudness_lufs)
    .bind(thumbnail_url)
    .bind(clean_source_type)
    .fetch_one(pool)
    .await?;

    let library_id: i64 = sqlx::Row::try_get(&res, 0)?;
    Ok(LibraryRegistrationResult {
        library_id,
        mp3_path: new_path_str,
        reused_existing: false,
        loudness_lufs,
    })
}

/// Increment play statistics for any library entry matching `mp3_path`.
pub async fn record_library_play_by_path(pool: &SqlitePool, mp3_path: &str) {
    if mp3_path.is_empty() {
        return;
    }
    let _ = sqlx::query(
        "UPDATE media_library \
         SET play_count = play_count + 1, last_played_at = datetime('now') \
         WHERE mp3_path = ?",
    )
    .bind(mp3_path)
    .execute(pool)
    .await;
}

/// Return true if `mp3_path` is still referenced by `media_library` or by any
/// `music_requests` row other than `exclude_request_id`.
pub async fn is_mp3_referenced(
    pool: &SqlitePool,
    mp3_path: &str,
    exclude_request_id: Option<i64>,
) -> Result<bool, sqlx::Error> {
    if mp3_path.is_empty() {
        return Ok(false);
    }

    let lib_refs: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_library WHERE mp3_path = ?")
            .bind(mp3_path)
            .fetch_one(pool)
            .await?;
    if lib_refs > 0 {
        return Ok(true);
    }

    let req_refs: i64 = match exclude_request_id {
        Some(excluded) => {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM music_requests WHERE mp3_path = ? AND id != ?",
            )
            .bind(mp3_path)
            .bind(excluded)
            .fetch_one(pool)
            .await?
        }
        None => {
            sqlx::query_scalar("SELECT COUNT(*) FROM music_requests WHERE mp3_path = ?")
                .bind(mp3_path)
                .fetch_one(pool)
                .await?
        }
    };

    Ok(req_refs > 0)
}

/// Remove `mp3_path` from disk ONLY when no `media_library` row and no other
/// `music_requests` row references it.
pub async fn remove_mp3_if_unreferenced(
    pool: &SqlitePool,
    mp3_path: &str,
    exclude_request_id: Option<i64>,
) -> bool {
    if mp3_path.is_empty() {
        return false;
    }
    match is_mp3_referenced(pool, mp3_path, exclude_request_id).await {
        Ok(false) if Path::new(mp3_path).exists() => fs::remove_file(mp3_path).is_ok(),
        _ => false,
    }
}

/// Return `(track_count, total_bytes)` for `media_library`.
pub async fn get_library_usage(pool: &SqlitePool) -> Result<(i64, i64), sqlx::Error> {
    sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(file_size_bytes), 0) FROM media_library",
    )
    .fetch_one(pool)
    .await
}

/// Enforce a maximum Media Library disk quota (in MiB; `0` = unlimited) by evicting
/// least-recently-played entries that are not actively queued or playing.
pub async fn enforce_library_disk_quota(
    pool: &SqlitePool,
    max_mb: i64,
) -> Result<u64, sqlx::Error> {
    if max_mb <= 0 {
        return Ok(0);
    }
    let limit_bytes = max_mb.saturating_mul(1024 * 1024);
    let (_, mut total_bytes) = get_library_usage(pool).await?;
    if total_bytes <= limit_bytes {
        return Ok(0);
    }

    let candidates: Vec<(i64, String, i64)> = sqlx::query_as(
        "SELECT l.id, l.mp3_path, l.file_size_bytes \
         FROM media_library l \
         WHERE NOT EXISTS ( \
             SELECT 1 FROM music_requests r \
             WHERE r.mp3_path = l.mp3_path \
               AND r.status IN ('playing', 'approved', 'pending') \
         ) \
         ORDER BY COALESCE(l.last_played_at, l.created_at) ASC, l.id ASC",
    )
    .fetch_all(pool)
    .await?;

    let mut evicted = 0u64;
    for (id, mp3_path, size_bytes) in candidates {
        if total_bytes <= limit_bytes {
            break;
        }
        let res = sqlx::query("DELETE FROM media_library WHERE id = ?")
            .bind(id)
            .execute(pool)
            .await?;
        if res.rows_affected() > 0 {
            // Clear historical mp3_path pointers on already-played rows so file can be reclaimed
            let _ = sqlx::query(
                "UPDATE music_requests SET mp3_path = NULL, library_id = NULL \
                 WHERE mp3_path = ? AND status IN ('played', 'rejected')",
            )
            .bind(&mp3_path)
            .execute(pool)
            .await;
            remove_mp3_if_unreferenced(pool, &mp3_path, None).await;
            total_bytes = total_bytes.saturating_sub(size_bytes.max(0));
            evicted += 1;
        }
    }

    Ok(evicted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::db::connect_in_memory;
    use crate::database::models::init_db;

    #[test]
    fn canonicalizes_youtube_spotify_and_generic_urls() {
        assert_eq!(
            canonicalize_source_url("https://youtu.be/dQw4w9WgXcQ?si=abc123&t=42").as_deref(),
            Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ")
        );
        assert_eq!(
            canonicalize_source_url(
                "https://music.youtube.com/watch?v=dQw4w9WgXcQ&feature=share&list=PL123"
            )
            .as_deref(),
            Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ")
        );
        assert_eq!(
            canonicalize_source_url("https://www.youtube.com/shorts/abcDEF12345").as_deref(),
            Some("https://www.youtube.com/watch?v=abcDEF12345")
        );
        assert_eq!(
            canonicalize_source_url(
                "https://open.spotify.com/intl-de/track/4cOdK2wGLETKBW3PvgPWqT?si=xyz"
            )
            .as_deref(),
            Some("https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT")
        );
        assert_eq!(
            canonicalize_source_url("https://SoundCloud.com/artist/track/?utm_source=x&a=1#top")
                .as_deref(),
            Some("https://soundcloud.com/artist/track?a=1")
        );
        assert_eq!(canonicalize_source_url("not a url"), None);
    }

    #[tokio::test]
    async fn deduplicates_by_sha256_and_url_and_enforces_lru_quota() {
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        let dir = tempfile::tempdir().unwrap();

        let file1 = dir.path().join("track1.mp3");
        let file1_dup = dir.path().join("track1_dup.mp3");
        let file2 = dir.path().join("track2.mp3");
        fs::write(&file1, vec![0xAAu8; 700_000]).unwrap();
        fs::write(&file1_dup, vec![0xAAu8; 700_000]).unwrap();
        fs::write(&file2, vec![0xBBu8; 700_000]).unwrap();

        let reg1 = register_or_dedup_media(
            &pool,
            "Track One",
            "Artist A",
            &file1,
            Some("https://youtu.be/abc12345678?si=1"),
            180.0,
            Some(-14.2),
            "",
            "download",
        )
        .await
        .unwrap();
        assert!(!reg1.reused_existing);

        // Identical audio bytes deduplicate and remove the redundant file
        let reg_dup = register_or_dedup_media(
            &pool,
            "Track One Copy",
            "Artist A",
            &file1_dup,
            None,
            180.0,
            None,
            "",
            "upload",
        )
        .await
        .unwrap();
        assert!(reg_dup.reused_existing);
        assert_eq!(reg_dup.library_id, reg1.library_id);
        assert_eq!(reg_dup.mp3_path, reg1.mp3_path);
        assert!(!file1_dup.exists(), "duplicate file should be removed");
        assert!(file1.exists(), "canonical library file must remain");

        // Canonical URL lookup matches variant YouTube link
        let by_url = find_library_by_source_url(
            &pool,
            "https://music.youtube.com/watch?v=abc12345678&feature=share",
        )
        .await
        .unwrap()
        .expect("should hit cached library entry");
        assert_eq!(by_url.id, reg1.library_id);

        // Register second 700 KB track -> total ~1.4 MB
        let reg2 = register_or_dedup_media(
            &pool,
            "Track Two",
            "Artist B",
            &file2,
            None,
            200.0,
            None,
            "",
            "upload",
        )
        .await
        .unwrap();
        assert!(!reg2.reused_existing);

        // Mark track 2 as recently played so track 1 is oldest LRU candidate,
        // and protect track 2 as active in music_requests
        record_library_play_by_path(&pool, &reg2.mp3_path).await;
        sqlx::query(
            "INSERT INTO music_requests (title, status, mp3_path, library_id) VALUES ('Track Two', 'approved', ?, ?)",
        )
        .bind(&reg2.mp3_path)
        .bind(reg2.library_id)
        .execute(&pool)
        .await
        .unwrap();

        // Enforce 1 MiB quota: evicts Track One (oldest unqueued), preserves Track Two
        let evicted = enforce_library_disk_quota(&pool, 1).await.unwrap();
        assert_eq!(evicted, 1);
        assert!(!file1.exists(), "evicted file should be removed from disk");
        assert!(file2.exists(), "active queued track must not be evicted");

        let (count, bytes) = get_library_usage(&pool).await.unwrap();
        assert_eq!(count, 1);
        assert_eq!(bytes, 700_000);
    }
}
