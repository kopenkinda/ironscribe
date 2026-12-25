-- v0.16.0: Per-chat illustration opt-in/opt-out and durable <= 4 campaign cap (#42).
-- illustrations_enabled: NULL = unset (falls back to ILLUSTRATED_CHAT_IDS), 1 = on, 0 = off.

ALTER TABLE bot_chats ADD COLUMN illustrations_enabled INTEGER;

CREATE TABLE IF NOT EXISTS campaign_illustrations (
    campaign_id   TEXT    NOT NULL REFERENCES campaigns(id) ON DELETE CASCADE,
    slot_key      TEXT    NOT NULL,
    cover_key     TEXT    NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (campaign_id, slot_key)
);
