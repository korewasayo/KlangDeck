-- 0001: Initial KlangDeck schema, indexes, and one-time audit category backfill.

CREATE TABLE IF NOT EXISTS users (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    username TEXT UNIQUE NOT NULL,
    password_hash TEXT NOT NULL,
    role TEXT NOT NULL DEFAULT 'user' CHECK(role IN ('super_admin', 'admin', 'moderator', 'user', 'guest')),
    is_active INTEGER NOT NULL DEFAULT 1,
    source_link_id INTEGER,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    FOREIGN KEY (source_link_id) REFERENCES access_links(id)
);

CREATE TABLE IF NOT EXISTS sessions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER NOT NULL,
    token TEXT UNIQUE NOT NULL,
    ip_address TEXT,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    expires_at TEXT NOT NULL,
    FOREIGN KEY (user_id) REFERENCES users(id)
);

CREATE TABLE IF NOT EXISTS access_links (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    token TEXT UNIQUE NOT NULL,
    created_by INTEGER NOT NULL,
    used_by INTEGER,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    used_at TEXT,
    expires_at TEXT NOT NULL,
    is_used INTEGER NOT NULL DEFAULT 0,
    purpose TEXT NOT NULL DEFAULT 'all',
    allowed_role TEXT NOT NULL DEFAULT 'guest',
    can_request INTEGER NOT NULL DEFAULT 1,
    can_upload INTEGER NOT NULL DEFAULT 1,
    max_uses INTEGER NOT NULL DEFAULT 1,
    used_count INTEGER NOT NULL DEFAULT 0,
    per_ip_limit INTEGER NOT NULL DEFAULT 1,
    per_user_agent_limit INTEGER NOT NULL DEFAULT 1,
    per_user_limit INTEGER NOT NULL DEFAULT 1,
    quota_window_minutes INTEGER NOT NULL DEFAULT 60,
    cooldown_minutes INTEGER NOT NULL DEFAULT 0,
    max_uploads_per_window INTEGER NOT NULL DEFAULT 1,
    upload_window_minutes INTEGER NOT NULL DEFAULT 60,
    is_public INTEGER NOT NULL DEFAULT 0,
    FOREIGN KEY (created_by) REFERENCES users(id),
    FOREIGN KEY (used_by) REFERENCES users(id)
);

CREATE TABLE IF NOT EXISTS access_link_usage (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    link_id INTEGER NOT NULL,
    ip_address TEXT,
    user_agent_hash TEXT,
    used_at TEXT NOT NULL DEFAULT (datetime('now')),
    FOREIGN KEY (link_id) REFERENCES access_links(id)
);

CREATE TABLE IF NOT EXISTS invite_codes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    code TEXT UNIQUE NOT NULL,
    created_by INTEGER NOT NULL,
    role TEXT NOT NULL DEFAULT 'guest',
    expires_at TEXT NOT NULL,
    max_uses INTEGER NOT NULL DEFAULT 1,
    used_count INTEGER NOT NULL DEFAULT 0,
    allow_uploads INTEGER NOT NULL DEFAULT 1,
    allow_urls INTEGER NOT NULL DEFAULT 1,
    is_active INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    FOREIGN KEY (created_by) REFERENCES users(id)
);

CREATE TABLE IF NOT EXISTS access_attempts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER,
    ip_address TEXT,
    reason TEXT NOT NULL DEFAULT 'invalid_access',
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS user_bans (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER,
    ip_address TEXT,
    reason TEXT NOT NULL DEFAULT 'security_violation',
    banned_until TEXT,
    is_active INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS music_requests (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER,
    title TEXT NOT NULL,
    artist TEXT DEFAULT '',
    status TEXT NOT NULL DEFAULT 'pending' CHECK(status IN ('pending', 'approved', 'rejected', 'playing', 'played')),
    mp3_path TEXT,
    source_url TEXT,
    duration_seconds REAL NOT NULL DEFAULT 0,
    source_type TEXT NOT NULL DEFAULT 'text_request' CHECK(source_type IN ('upload', 'text_request')),
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    reviewed_by INTEGER,
    reviewed_at TEXT,
    reject_reason TEXT,
    is_looping INTEGER NOT NULL DEFAULT 0,
    thumbnail_url TEXT,
    loudness_lufs REAL,
    dedication TEXT DEFAULT '',
    priority INTEGER NOT NULL DEFAULT 0,
    FOREIGN KEY (user_id) REFERENCES users(id),
    FOREIGN KEY (reviewed_by) REFERENCES users(id)
);

CREATE TABLE IF NOT EXISTS audio_channels (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    source_ip TEXT NOT NULL,
    stream_name TEXT NOT NULL,
    dest_ip TEXT NOT NULL,
    dest_port INTEGER NOT NULL DEFAULT 6980,
    is_active INTEGER NOT NULL DEFAULT 1,
    created_by INTEGER,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    FOREIGN KEY (created_by) REFERENCES users(id)
);

CREATE TABLE IF NOT EXISTS audit_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER,
    action TEXT NOT NULL,
    details TEXT,
    ip_address TEXT,
    category TEXT NOT NULL DEFAULT 'system',
    request_method TEXT,
    request_path TEXT,
    user_agent TEXT,
    timestamp TEXT NOT NULL DEFAULT (datetime('now')),
    FOREIGN KEY (user_id) REFERENCES users(id)
);

CREATE TABLE IF NOT EXISTS request_votes (
    request_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (request_id, user_id),
    FOREIGN KEY (request_id) REFERENCES music_requests(id) ON DELETE CASCADE,
    FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS station_settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX IF NOT EXISTS idx_audit_log_category_timestamp ON audit_log(category, timestamp);
CREATE INDEX IF NOT EXISTS idx_request_votes_request_id ON request_votes(request_id);

UPDATE audit_log SET category = CASE
    WHEN action LIKE '%ban%' OR action LIKE '%rate_limit%' OR action LIKE '%security%' THEN 'security'
    WHEN action LIKE '%login%' OR action LIKE '%failed_access%' OR action LIKE '%invalid_code%' THEN 'authentication'
    WHEN action LIKE '%link%' OR action LIKE '%invite%' THEN 'access'
    WHEN action LIKE '%request%' OR action LIKE '%upload%' OR action LIKE '%download%' OR action LIKE '%play%' OR action LIKE '%stop%' THEN 'media'
    WHEN action LIKE '%user%' OR action LIKE '%role%' OR action LIKE '%password%' THEN 'administration'
    ELSE 'system'
END WHERE category = 'system';
