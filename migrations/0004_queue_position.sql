-- 0004: Persistent drag-and-drop queue position overrides for approved requests.

ALTER TABLE music_requests ADD COLUMN queue_position INTEGER;

CREATE INDEX IF NOT EXISTS idx_music_requests_queue_order
    ON music_requests(status, queue_position, priority);
