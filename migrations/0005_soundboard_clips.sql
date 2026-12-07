-- 0005: Soundboard / jingle clips table for real-time SFX mixing over the music bus.

CREATE TABLE IF NOT EXISTS soundboard_clips (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    emoji TEXT NOT NULL DEFAULT '🔊',
    file_path TEXT NOT NULL UNIQUE,
    duration_seconds REAL NOT NULL DEFAULT 0,
    gain REAL NOT NULL DEFAULT 1.0,
    created_by INTEGER,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    FOREIGN KEY (created_by) REFERENCES users(id) ON DELETE SET NULL
);
