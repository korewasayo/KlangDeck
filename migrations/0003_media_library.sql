-- 0003: Media Library table for deduplicated local MP3 reuse, disk quotas, and Auto-DJ.

CREATE TABLE IF NOT EXISTS media_library (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    title TEXT NOT NULL,
    artist TEXT NOT NULL DEFAULT '',
    mp3_path TEXT NOT NULL UNIQUE,
    file_sha256 TEXT,
    canonical_source_url TEXT,
    file_size_bytes INTEGER NOT NULL DEFAULT 0,
    duration_seconds REAL NOT NULL DEFAULT 0,
    loudness_lufs REAL,
    thumbnail_url TEXT NOT NULL DEFAULT '',
    source_type TEXT NOT NULL DEFAULT 'download' CHECK(source_type IN ('download', 'upload')),
    play_count INTEGER NOT NULL DEFAULT 0,
    last_played_at TEXT,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX IF NOT EXISTS idx_media_library_source_url ON media_library(canonical_source_url);
CREATE INDEX IF NOT EXISTS idx_media_library_sha256 ON media_library(file_sha256);

ALTER TABLE music_requests ADD COLUMN library_id INTEGER REFERENCES media_library(id) ON DELETE SET NULL;
