-- 0002: Extend audio_channels to persist full VBAN route state (gain, mute, timestamps, unique key).

ALTER TABLE audio_channels ADD COLUMN gain REAL NOT NULL DEFAULT 1.0;
ALTER TABLE audio_channels ADD COLUMN muted INTEGER NOT NULL DEFAULT 0;
ALTER TABLE audio_channels ADD COLUMN updated_at TEXT NOT NULL DEFAULT (datetime('now'));

CREATE UNIQUE INDEX IF NOT EXISTS idx_audio_channels_route
    ON audio_channels(source_ip, stream_name, dest_ip);
