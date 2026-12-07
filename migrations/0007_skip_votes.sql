-- 0007: Guest vote-to-skip votes for the currently playing track.

CREATE TABLE IF NOT EXISTS skip_votes (
    request_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (request_id, user_id),
    FOREIGN KEY (request_id) REFERENCES music_requests(id) ON DELETE CASCADE,
    FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_skip_votes_request_id ON skip_votes(request_id);
