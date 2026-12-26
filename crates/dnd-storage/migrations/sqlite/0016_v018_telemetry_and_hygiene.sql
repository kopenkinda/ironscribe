-- 0016_v018_telemetry_and_hygiene.sql (SQLite)
-- is_test cohort split, historical turns_count repair, zombie left-chat window cleanup.

ALTER TABLE bot_chats ADD COLUMN is_test INTEGER NOT NULL DEFAULT 0;

-- Idempotent historical turns_count repair:
-- Campaign.turn starts at 1 before any resolved action, so resolved turns per campaign are turn - 1.
UPDATE bot_chats
   SET turns_count = COALESCE((
           SELECT SUM(CASE WHEN c.turn > 1 THEN c.turn - 1 ELSE 0 END)
             FROM campaigns c
            WHERE c.telegram_chat_id = bot_chats.chat_id
       ), 0)
 WHERE turns_count < COALESCE((
           SELECT SUM(CASE WHEN c.turn > 1 THEN c.turn - 1 ELSE 0 END)
             FROM campaigns c
            WHERE c.telegram_chat_id = bot_chats.chat_id
       ), 0);

-- Idempotent zombie window cleanup:
-- close open/closing windows whose chat already left or was kicked.
UPDATE action_windows
   SET status = 'closed',
       version = version + 1,
       window_json = CASE
           WHEN json_valid(window_json) = 1
               THEN json_set(window_json, '$.status', 'closed', '$.version', version + 1)
           ELSE window_json
       END,
       updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
 WHERE status IN ('open', 'closing')
   AND campaign_id IN (
           SELECT c.id
             FROM campaigns c
             JOIN bot_chats b ON b.chat_id = c.telegram_chat_id
            WHERE b.status IN ('left', 'kicked')
       );
