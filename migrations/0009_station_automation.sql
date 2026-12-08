-- 0009: Station Automation — Library playlists, Auto-DJ time-slot schedules,
-- scheduled jingles / station IDs, and timestamped play history for event recaps.

CREATE TABLE IF NOT EXISTS library_playlists (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL UNIQUE,
    description TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS library_playlist_items (
    playlist_id INTEGER NOT NULL,
    library_id INTEGER NOT NULL,
    added_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (playlist_id, library_id),
    FOREIGN KEY (playlist_id) REFERENCES library_playlists(id) ON DELETE CASCADE,
    FOREIGN KEY (library_id) REFERENCES media_library(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_library_playlist_items_library
    ON library_playlist_items(library_id);

CREATE TABLE IF NOT EXISTS auto_dj_schedules (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    playlist_id INTEGER NOT NULL,
    days_of_week TEXT NOT NULL DEFAULT 'mon,tue,wed,thu,fri,sat,sun',
    start_time TEXT NOT NULL,
    end_time TEXT NOT NULL,
    priority INTEGER NOT NULL DEFAULT 0,
    enabled INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    FOREIGN KEY (playlist_id) REFERENCES library_playlists(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_auto_dj_schedules_enabled
    ON auto_dj_schedules(enabled, priority DESC, id ASC);

CREATE TABLE IF NOT EXISTS jingle_schedules (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    clip_id INTEGER NOT NULL,
    every_n_tracks INTEGER NOT NULL DEFAULT 0,
    every_n_minutes INTEGER NOT NULL DEFAULT 0,
    gain REAL NOT NULL DEFAULT 1.0,
    enabled INTEGER NOT NULL DEFAULT 1,
    last_triggered_at TEXT,
    tracks_since_trigger INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    FOREIGN KEY (clip_id) REFERENCES soundboard_clips(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_jingle_schedules_enabled
    ON jingle_schedules(enabled, id ASC);

CREATE TABLE IF NOT EXISTS play_history (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    request_id INTEGER,
    library_id INTEGER,
    title TEXT NOT NULL,
    artist TEXT NOT NULL DEFAULT '',
    source_type TEXT NOT NULL DEFAULT 'text_request',
    requested_by TEXT,
    duration_seconds REAL NOT NULL DEFAULT 0,
    play_origin TEXT NOT NULL DEFAULT 'queue',
    playlist_name TEXT,
    skipped INTEGER NOT NULL DEFAULT 0,
    played_at TEXT NOT NULL DEFAULT (datetime('now')),
    FOREIGN KEY (request_id) REFERENCES music_requests(id) ON DELETE SET NULL,
    FOREIGN KEY (library_id) REFERENCES media_library(id) ON DELETE SET NULL
);

CREATE INDEX IF NOT EXISTS idx_play_history_played_at
    ON play_history(played_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_play_history_artist
    ON play_history(LOWER(TRIM(artist)), played_at DESC);
CREATE INDEX IF NOT EXISTS idx_play_history_title
    ON play_history(LOWER(TRIM(title)), played_at DESC);
CREATE INDEX IF NOT EXISTS idx_play_history_library
    ON play_history(library_id, played_at DESC);
