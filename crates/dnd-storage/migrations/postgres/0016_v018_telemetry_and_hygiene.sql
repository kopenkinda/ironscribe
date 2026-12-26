-- 0016_v018_telemetry_and_hygiene.sql (Postgres)
-- is_test cohort split, historical turns_count repair, zombie left-chat window cleanup.

ALTER TABLE bot_chats ADD COLUMN IF NOT EXISTS is_test BOOLEAN NOT NULL DEFAULT FALSE;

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
UPDATE action_windows aw
   SET status = 'closed',
       version = aw.version + 1,
       window_json = jsonb_set(
           jsonb_set(aw.window_json, '{status}', '"closed"'::jsonb),
           '{version}',
           to_jsonb(aw.version + 1)
       ),
       updated_at = now()
 WHERE aw.status IN ('open', 'closing')
   AND aw.window_json IS NOT NULL
   AND EXISTS (
           SELECT 1
             FROM campaigns c
             JOIN bot_chats b ON b.chat_id = c.telegram_chat_id
            WHERE c.id = aw.campaign_id
              AND b.status IN ('left', 'kicked')
       );
