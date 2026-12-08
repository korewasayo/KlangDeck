-- 0010: Guest Experience & Venue Displays — Per-track live reactions and guest favorites/bookmarks.

CREATE TABLE IF NOT EXISTS track_reactions (
    request_id INTEGER NOT NULL,
    reaction TEXT NOT NULL,
    count INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (request_id, reaction),
    FOREIGN KEY (request_id) REFERENCES music_requests(id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS guest_favorites (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER NOT NULL,
    media_library_id INTEGER,
    title TEXT NOT NULL,
    artist TEXT NOT NULL DEFAULT '',
    source_url TEXT NOT NULL DEFAULT '',
    thumbnail_url TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE,
    FOREIGN KEY (media_library_id) REFERENCES media_library(id) ON DELETE SET NULL
);

CREATE INDEX IF NOT EXISTS idx_guest_favorites_user
    ON guest_favorites(user_id, created_at DESC, id DESC);

CREATE UNIQUE INDEX IF NOT EXISTS idx_guest_favorites_user_library
    ON guest_favorites(user_id, media_library_id)
    WHERE media_library_id IS NOT NULL;

CREATE UNIQUE INDEX IF NOT EXISTS idx_guest_favorites_user_title_artist
    ON guest_favorites(user_id, LOWER(TRIM(title)), LOWER(TRIM(artist)))
    WHERE media_library_id IS NULL;
