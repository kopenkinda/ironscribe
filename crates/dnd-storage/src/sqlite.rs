//! SQLite backend: WAL mode, foreign keys on, FTS5 full-text search over lore.

use std::str::FromStr;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use dnd_domain::event::{GameEvent, RecordedEvent, TurnSnapshot};
use dnd_domain::memory::EpisodeSummary;
use dnd_domain::model::{
    Campaign, CampaignId, CampaignMode, CampaignProjection, CharacterId, CharacterSheet,
    PartySecret, TurnNumber, UserId,
};
use dnd_domain::window::{ActionWindow, PlayerSlotState, WindowId, WindowStatus};
use sqlx::migrate::Migrator;
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
};

use crate::{
    ChatByokRecord, ChatEntitlements, ChatMemberTagRecord, LlmUsageRecord, LoreHit,
    PendingDelivery, Result, StarPaymentRecord, Storage, StorageError, TurnCommit,
    TurnCommitResult, UiCallback, parse_window_status, to_i32, to_i64, to_u64,
    validate_create_oneshot, validate_turn_commit, window_kind_str, window_status_str,
    window_write_error,
};

static MIGRATOR: Migrator = sqlx::migrate!("./migrations/sqlite");

pub struct SqliteStorage {
    writer: SqlitePool,
    reader: SqlitePool,
}

fn utc_now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

impl SqliteStorage {
    pub async fn new(database_url: &str) -> Result<Self> {
        let trimmed = database_url.trim();
        let is_memory = trimmed == ":memory:"
            || trimmed == "sqlite::memory:"
            || trimmed.contains("mode=memory");

        let parsed_opts = if trimmed.starts_with("sqlite:") {
            SqliteConnectOptions::from_str(trimmed)
        } else {
            SqliteConnectOptions::from_str(&format!("sqlite://{trimmed}"))
        };
        let writer_options = parsed_opts
            .unwrap_or_else(|_| {
                let path = trimmed
                    .strip_prefix("sqlite://")
                    .or_else(|| trimmed.strip_prefix("sqlite:"))
                    .unwrap_or(trimmed);
                let path = path.split('?').next().unwrap_or(path);
                SqliteConnectOptions::new().filename(path)
            })
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5))
            .create_if_missing(true);

        let writer_pool_opts = if is_memory {
            SqlitePoolOptions::new()
                .min_connections(1)
                .max_connections(1)
                .idle_timeout(None)
                .max_lifetime(None)
        } else {
            SqlitePoolOptions::new().max_connections(1)
        };
        let writer = writer_pool_opts
            .connect_with(writer_options.clone())
            .await?;

        let reader = if is_memory {
            writer.clone()
        } else {
            let reader_options = writer_options.read_only(true).create_if_missing(false);
            SqlitePoolOptions::new()
                .max_connections(4)
                .connect_with(reader_options)
                .await?
        };
        Ok(Self { writer, reader })
    }

    pub async fn close_pools(&self) {
        self.reader.close().await;
        let _ = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&self.writer)
            .await;
        self.writer.close().await;
    }
}

fn sync_window_columns(mut w: ActionWindow, col_version: i64, col_status: &str) -> ActionWindow {
    w.version = col_version;
    if let Some(st) = parse_window_status(col_status) {
        w.status = st;
    }
    w
}

#[derive(sqlx::FromRow)]
struct CampaignRow {
    id: String,
    telegram_chat_id: i64,
    telegram_thread_id: Option<i32>,
    name: String,
    settings_json: String,
    owner_id: i64,
    members_json: String,
    turn: i64,
    version: i64,
    initiative_json: String,
    active_character: Option<String>,
}

impl CampaignRow {
    fn into_model(self) -> Result<Campaign> {
        Ok(Campaign {
            id: CampaignId(self.id),
            telegram_chat_id: self.telegram_chat_id,
            telegram_thread_id: self.telegram_thread_id,
            name: self.name,
            settings: serde_json::from_str(&self.settings_json)?,
            owner: UserId(self.owner_id),
            members: serde_json::from_str(&self.members_json)?,
            turn: TurnNumber(
                u32::try_from(self.turn)
                    .map_err(|_| StorageError::OutOfRange(i128::from(self.turn)))?,
            ),
            version: self.version,
            initiative_order: serde_json::from_str(&self.initiative_json)?,
            active_character: self.active_character.map(CharacterId),
        })
    }
}

#[derive(sqlx::FromRow)]
struct VersionRow {
    version: i64,
}

#[derive(sqlx::FromRow)]
struct SheetRow {
    sheet_json: String,
}

#[derive(sqlx::FromRow)]
struct SeqRow {
    seq: i64,
}

#[derive(sqlx::FromRow)]
struct EventRow {
    seq: i64,
    at_ms: i64,
    event_json: String,
}

#[derive(sqlx::FromRow)]
struct SnapshotRow {
    snapshot_json: String,
}

#[derive(sqlx::FromRow)]
struct IdRow {
    id: i64,
}

#[derive(sqlx::FromRow)]
struct LoreRow {
    id: i64,
    campaign_id: String,
    title: String,
    body: String,
    is_secret: bool,
}

impl LoreRow {
    fn into_hit(self) -> LoreHit {
        LoreHit {
            id: self.id,
            campaign_id: CampaignId(self.campaign_id),
            title: self.title,
            body: self.body,
            is_secret: self.is_secret,
        }
    }
}

#[derive(sqlx::FromRow)]
struct UiCallbackRow {
    token: String,
    campaign_id: String,
    user_id: i64,
    action_kind: String,
    payload_json: String,
    expires_at_ms: i64,
}

impl UiCallbackRow {
    fn into_domain(self) -> Result<UiCallback> {
        Ok(UiCallback {
            token: self.token,
            campaign_id: CampaignId(self.campaign_id),
            user_id: UserId(self.user_id),
            action_kind: self.action_kind,
            payload: serde_json::from_str(&self.payload_json)?,
            expires_at_ms: to_u64(self.expires_at_ms)?,
        })
    }
}

#[derive(sqlx::FromRow)]
struct PendingDeliveryRow {
    id: String,
    campaign_id: String,
    chat_id: i64,
    thread_id: Option<i32>,
    payload_json: String,
    attempts: i64,
    next_attempt_at_ms: i64,
    sent_parts: i64,
}

impl PendingDeliveryRow {
    fn into_domain(self) -> Result<PendingDelivery> {
        Ok(PendingDelivery {
            id: self.id,
            campaign_id: CampaignId(self.campaign_id),
            chat_id: self.chat_id,
            thread_id: self.thread_id,
            payload_json: serde_json::from_str(&self.payload_json)?,
            attempts: u32::try_from(self.attempts)
                .map_err(|_| StorageError::OutOfRange(i128::from(self.attempts)))?,
            next_attempt_at_ms: to_u64(self.next_attempt_at_ms)?,
            sent_parts: u32::try_from(self.sent_parts)
                .map_err(|_| StorageError::OutOfRange(i128::from(self.sent_parts)))?,
        })
    }
}

#[derive(sqlx::FromRow)]
struct LlmUsageRow {
    chat_id: i64,
    chat_title: Option<String>,
    day_utc: String,
    model: String,
    stage: String,
    calls: i64,
    errors: i64,
    input_tokens: i64,
    output_tokens: i64,
    cached_tokens: i64,
    reasoning_tokens: i64,
    est_cost_micros: i64,
    is_test: i64,
}

impl LlmUsageRow {
    fn into_domain(self) -> LlmUsageRecord {
        LlmUsageRecord {
            chat_id: self.chat_id,
            chat_title: self.chat_title,
            day_utc: self.day_utc,
            model: self.model,
            stage: self.stage,
            calls: self.calls,
            errors: self.errors,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cached_tokens: self.cached_tokens,
            reasoning_tokens: self.reasoning_tokens,
            est_cost_micros: self.est_cost_micros,
            is_test: self.is_test != 0,
        }
    }
}

fn fts_match_query(query: &str) -> String {
    query
        .split_whitespace()
        .map(|token| format!("\"{}\"", token.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ")
}

#[async_trait]
impl Storage for SqliteStorage {
    async fn migrate(&self) -> Result<()> {
        MIGRATOR.run(&self.writer).await?;
        Ok(())
    }

    async fn upsert_campaign(&self, campaign: &Campaign) -> Result<Campaign> {
        let id = campaign.id.0.clone();
        let settings_json = serde_json::to_string(&campaign.settings)?;
        let members_json = serde_json::to_string(&campaign.members)?;
        let initiative_json = serde_json::to_string(&campaign.initiative_order)?;
        let active = campaign.active_character.as_ref().map(|c| c.0.clone());

        let mut tx = self.writer.begin_with("BEGIN IMMEDIATE").await?;
        let stored_version: Option<i64> =
            sqlx::query_as::<_, VersionRow>("SELECT version FROM campaigns WHERE id = ?1")
                .bind(&id)
                .fetch_optional(&mut *tx)
                .await?
                .map(|row| row.version);

        let updated;
        if let Some(stored) = stored_version {
            if stored != campaign.version {
                return Err(StorageError::VersionConflict {
                    campaign_id: id,
                    stored,
                    attempted: campaign.version,
                });
            }
            let new_version = campaign.version + 1;
            // Note: `telegram_chat_id` and `telegram_thread_id` are updated exclusively via
            // `migrate_chat_id`/`migrate_chat`/`set_campaign_thread_id` so stale in-memory
            // Campaign copies can never overwrite a concurrent chat/topic change.
            let result = sqlx::query(
                "UPDATE campaigns
                    SET name = ?2,
                        settings_json = ?3,
                        owner_id = ?4,
                        members_json = ?5,
                        turn = ?6,
                        version = ?7,
                        initiative_json = ?8,
                        active_character = ?9,
                        updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                  WHERE id = ?1 AND version = ?10",
            )
            .bind(&id)
            .bind(&campaign.name)
            .bind(settings_json)
            .bind(campaign.owner.0)
            .bind(members_json)
            .bind(i64::from(campaign.turn.0))
            .bind(new_version)
            .bind(initiative_json)
            .bind(active)
            .bind(campaign.version)
            .execute(&mut *tx)
            .await?;
            if result.rows_affected() == 0 {
                return Err(StorageError::VersionConflict {
                    campaign_id: id,
                    stored: campaign.version,
                    attempted: campaign.version,
                });
            }
            updated = true;
        } else {
            let result = sqlx::query(
                "INSERT INTO campaigns
                    (id, telegram_chat_id, telegram_thread_id, name, settings_json, owner_id, members_json,
                     turn, version, initiative_json, active_character, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(&id)
            .bind(campaign.telegram_chat_id)
            .bind(campaign.telegram_thread_id)
            .bind(&campaign.name)
            .bind(settings_json)
            .bind(campaign.owner.0)
            .bind(members_json)
            .bind(i64::from(campaign.turn.0))
            .bind(campaign.version)
            .bind(initiative_json)
            .bind(active)
            .execute(&mut *tx)
            .await?;
            if result.rows_affected() == 0 {
                return Err(StorageError::VersionConflict {
                    campaign_id: id,
                    stored: campaign.version,
                    attempted: campaign.version,
                });
            }
            updated = false;
        }
        tx.commit().await?;

        let mut campaign = campaign.clone();
        if updated {
            campaign.version += 1;
        }
        Ok(campaign)
    }

    #[allow(clippy::too_many_lines)]
    async fn create_oneshot(
        &self,
        campaign: &Campaign,
        hero: &CharacterSheet,
        window: &ActionWindow,
        scenario: &dnd_domain::scenario::ScenarioGraph,
        previous: Option<&Campaign>,
        replaced: Option<&ActionWindow>,
    ) -> Result<()> {
        validate_create_oneshot(campaign, hero, window, previous, replaced)?;
        let mut window_open = window.clone();
        window_open.status = WindowStatus::Open;
        window_open.closing_started_at_ms = None;

        let mut tx = self.writer.begin_with("BEGIN IMMEDIATE").await?;
        let current: Option<(String, i64)> = sqlx::query_as(
            "SELECT id, version FROM campaigns WHERE telegram_chat_id = ?1
             ORDER BY created_at DESC, rowid DESC LIMIT 1",
        )
        .bind(campaign.telegram_chat_id)
        .fetch_optional(&mut *tx)
        .await?;
        if current.as_ref().map(|(id, v)| (id.as_str(), *v))
            != previous.map(|p| (p.id.0.as_str(), p.version))
        {
            return Err(StorageError::OneshotChanged);
        }

        if let Some(old) = replaced {
            let mut closed = old.clone();
            closed.status = WindowStatus::Closed;
            closed.closing_started_at_ms = None;
            closed.version += 1;
            let result = sqlx::query(
                "UPDATE action_windows SET status = 'closed', window_json = ?1,
                     version = ?2, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                 WHERE id = ?3 AND campaign_id = ?4
                   AND status IN ('open', 'closing') AND version = ?5",
            )
            .bind(serde_json::to_string(&closed)?)
            .bind(closed.version)
            .bind(&old.id.0)
            .bind(&old.campaign_id.0)
            .bind(old.version)
            .execute(&mut *tx)
            .await?;
            if result.rows_affected() != 1 {
                return Err(StorageError::OneshotChanged);
            }
        } else if let Some(previous) = previous {
            let active: Option<String> = sqlx::query_scalar(
                "SELECT id FROM action_windows WHERE campaign_id = ?1
                 AND status IN ('open', 'closing') LIMIT 1",
            )
            .bind(&previous.id.0)
            .fetch_optional(&mut *tx)
            .await?;
            if active.is_some() {
                return Err(StorageError::OneshotChanged);
            }
        }

        sqlx::query(
            "INSERT INTO campaigns
                (id, telegram_chat_id, telegram_thread_id, name, settings_json, owner_id,
                 members_json, turn, version, initiative_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
        )
        .bind(&campaign.id.0)
        .bind(campaign.telegram_chat_id)
        .bind(campaign.telegram_thread_id)
        .bind(&campaign.name)
        .bind(serde_json::to_string(&campaign.settings)?)
        .bind(campaign.owner.0)
        .bind(serde_json::to_string(&campaign.members)?)
        .bind(i64::from(campaign.turn.0))
        .bind(campaign.version)
        .bind(serde_json::to_string(&campaign.initiative_order)?)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO characters (id, campaign_id, owner_id, sheet_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
        )
        .bind(&hero.id.0)
        .bind(&hero.campaign_id.0)
        .bind(hero.owner.0)
        .bind(serde_json::to_string(hero)?)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO action_windows (id, campaign_id, scene_id, kind, status, opens_at_ms, deadline_ms, version, window_json, updated_at)
             VALUES (?1, ?2, ?3, ?4, 'open', ?5, ?6, ?7, ?8, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
        )
        .bind(&window_open.id.0)
        .bind(&window_open.campaign_id.0)
        .bind(&window_open.scene_id)
        .bind(window_kind_str(window_open.kind))
        .bind(to_i64(window_open.opens_at_ms)?)
        .bind(to_i64(window_open.deadline_ms)?)
        .bind(window_open.version)
        .bind(serde_json::to_string(&window_open)?)
        .execute(&mut *tx)
        .await?;
        let event = GameEvent::TurnStarted {
            campaign_id: campaign.id.clone(),
            turn: campaign.turn,
            actor: hero.id.clone(),
        };
        sqlx::query("INSERT INTO game_events (campaign_id, at_ms, event_json) VALUES (?1, ?2, ?3)")
            .bind(&campaign.id.0)
            .bind(to_i64(window.opens_at_ms)?)
            .bind(serde_json::to_string(&event)?)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO campaign_scenarios (campaign_id, scenario_id, version, scenario_json, created_at)
             VALUES (?1, ?2, ?3, ?4, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
             ON CONFLICT(campaign_id) DO UPDATE SET
                scenario_id = excluded.scenario_id,
                version = excluded.version,
                scenario_json = excluded.scenario_json",
        )
        .bind(&campaign.id.0)
        .bind(&scenario.id)
        .bind(i64::from(scenario.version))
        .bind(serde_json::to_string(scenario)?)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn get_campaign(&self, id: &CampaignId) -> Result<Option<Campaign>> {
        let row = sqlx::query_as::<_, CampaignRow>(
            "SELECT id, telegram_chat_id, telegram_thread_id, name, settings_json, owner_id, members_json,
                    turn, version, initiative_json, active_character
               FROM campaigns
              WHERE id = ?1",
        )
        .bind(id.0.clone())
        .fetch_optional(&self.reader)
        .await?;
        row.map(CampaignRow::into_model).transpose()
    }

    async fn get_campaign_by_chat(&self, chat_id: i64) -> Result<Option<Campaign>> {
        let row = sqlx::query_as::<_, CampaignRow>(
            "SELECT id, telegram_chat_id, telegram_thread_id, name, settings_json, owner_id, members_json,
                    turn, version, initiative_json, active_character
               FROM campaigns
              WHERE telegram_chat_id = ?1
              ORDER BY created_at DESC, rowid DESC
              LIMIT 1",
        )
        .bind(chat_id)
        .fetch_optional(&self.reader)
        .await?;
        row.map(CampaignRow::into_model).transpose()
    }

    async fn migrate_chat_id(&self, id: &CampaignId, new_chat_id: i64) -> Result<()> {
        let result = sqlx::query(
            "UPDATE campaigns
                SET telegram_chat_id = ?2,
                    version = version + 1,
                    updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
              WHERE id = ?1",
        )
        .bind(id.0.clone())
        .bind(new_chat_id)
        .execute(&self.writer)
        .await?;
        if result.rows_affected() == 0 {
            return Err(StorageError::CampaignNotFound(id.0.clone()));
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    async fn migrate_chat(&self, old_chat_id: i64, new_chat_id: i64) -> Result<u64> {
        if old_chat_id == new_chat_id {
            return Ok(0);
        }
        let mut tx = self.writer.begin_with("BEGIN IMMEDIATE").await?;
        let camps = sqlx::query(
            "UPDATE campaigns
                SET telegram_chat_id = ?2,
                    version = version + 1,
                    updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
              WHERE telegram_chat_id = ?1",
        )
        .bind(old_chat_id)
        .bind(new_chat_id)
        .execute(&mut *tx)
        .await?;

        // Merge or move bot_chats row into new_chat_id.
        sqlx::query(
            "INSERT INTO bot_chats
                (chat_id, chat_type, title, status, added_at_ms, last_activity_ms, left_at_ms,
                 turns_count, rolls_count, commands_count, auto_cleanup_secs, changelog_enabled,
                 last_announced_version, changelog_thread_id, tags_enabled, short_delivery_enabled,
                 illustrations_enabled, is_test)
             SELECT ?2, 'supergroup', title, 'active', added_at_ms, last_activity_ms, NULL,
                    turns_count, rolls_count, commands_count, auto_cleanup_secs, changelog_enabled,
                    last_announced_version, changelog_thread_id, tags_enabled, short_delivery_enabled,
                    illustrations_enabled, is_test
               FROM bot_chats
              WHERE chat_id = ?1
             ON CONFLICT(chat_id) DO UPDATE SET
                chat_type = 'supergroup',
                title = COALESCE(bot_chats.title, excluded.title),
                status = 'active',
                left_at_ms = NULL,
                turns_count = bot_chats.turns_count + excluded.turns_count,
                rolls_count = bot_chats.rolls_count + excluded.rolls_count,
                commands_count = bot_chats.commands_count + excluded.commands_count,
                auto_cleanup_secs = excluded.auto_cleanup_secs,
                changelog_enabled = excluded.changelog_enabled,
                last_announced_version = COALESCE(bot_chats.last_announced_version, excluded.last_announced_version),
                changelog_thread_id = COALESCE(bot_chats.changelog_thread_id, excluded.changelog_thread_id),
                tags_enabled = MAX(bot_chats.tags_enabled, excluded.tags_enabled),
                short_delivery_enabled = excluded.short_delivery_enabled,
                illustrations_enabled = COALESCE(bot_chats.illustrations_enabled, excluded.illustrations_enabled),
                is_test = MAX(bot_chats.is_test, excluded.is_test)",
        )
        .bind(old_chat_id)
        .bind(new_chat_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM bot_chats WHERE chat_id = ?1")
            .bind(old_chat_id)
            .execute(&mut *tx)
            .await?;

        sqlx::query("UPDATE pending_deliveries SET chat_id = ?2 WHERE chat_id = ?1")
            .bind(old_chat_id)
            .bind(new_chat_id)
            .execute(&mut *tx)
            .await?;

        sqlx::query("UPDATE star_payments SET chat_id = ?2 WHERE chat_id = ?1")
            .bind(old_chat_id)
            .bind(new_chat_id)
            .execute(&mut *tx)
            .await?;

        sqlx::query(
            "INSERT OR IGNORE INTO chat_member_tags
                (chat_id, user_id, original_tag, active_role_tag, updated_at_ms)
             SELECT ?2, user_id, original_tag, active_role_tag, updated_at_ms
               FROM chat_member_tags
              WHERE chat_id = ?1",
        )
        .bind(old_chat_id)
        .bind(new_chat_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM chat_member_tags WHERE chat_id = ?1")
            .bind(old_chat_id)
            .execute(&mut *tx)
            .await?;

        sqlx::query(
            "INSERT INTO chat_entitlements
                (chat_id, evening_credits, saga_credits, patron_until_ms, updated_at_ms)
             SELECT ?2, evening_credits, saga_credits, patron_until_ms, updated_at_ms
               FROM chat_entitlements
              WHERE chat_id = ?1
             ON CONFLICT(chat_id) DO UPDATE SET
                evening_credits = chat_entitlements.evening_credits + excluded.evening_credits,
                saga_credits = chat_entitlements.saga_credits + excluded.saga_credits,
                patron_until_ms = NULLIF(MAX(COALESCE(chat_entitlements.patron_until_ms, 0), COALESCE(excluded.patron_until_ms, 0)), 0),
                updated_at_ms = MAX(chat_entitlements.updated_at_ms, excluded.updated_at_ms)",
        )
        .bind(old_chat_id)
        .bind(new_chat_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM chat_entitlements WHERE chat_id = ?1")
            .bind(old_chat_id)
            .execute(&mut *tx)
            .await?;

        sqlx::query(
            "INSERT OR IGNORE INTO chat_byok_keys
                (chat_id, aad_chat_id, owner_user_id, base_url, model_dm, model_router, encrypted_api_key, updated_at_ms)
             SELECT ?2, aad_chat_id, owner_user_id, base_url, model_dm, model_router, encrypted_api_key, updated_at_ms
               FROM chat_byok_keys
              WHERE chat_id = ?1",
        )
        .bind(old_chat_id)
        .bind(new_chat_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM chat_byok_keys WHERE chat_id = ?1")
            .bind(old_chat_id)
            .execute(&mut *tx)
            .await?;

        sqlx::query(
            "INSERT INTO llm_usage_daily
                (chat_id, day_utc, model, stage, calls, errors, input_tokens, output_tokens,
                 cached_tokens, reasoning_tokens, est_cost_micros)
             SELECT ?2, day_utc, model, stage, calls, errors, input_tokens, output_tokens,
                    cached_tokens, reasoning_tokens, est_cost_micros
               FROM llm_usage_daily
              WHERE chat_id = ?1
             ON CONFLICT (chat_id, day_utc, model, stage) DO UPDATE SET
                calls = llm_usage_daily.calls + excluded.calls,
                errors = llm_usage_daily.errors + excluded.errors,
                input_tokens = llm_usage_daily.input_tokens + excluded.input_tokens,
                output_tokens = llm_usage_daily.output_tokens + excluded.output_tokens,
                cached_tokens = llm_usage_daily.cached_tokens + excluded.cached_tokens,
                reasoning_tokens = llm_usage_daily.reasoning_tokens + excluded.reasoning_tokens,
                est_cost_micros = llm_usage_daily.est_cost_micros + excluded.est_cost_micros",
        )
        .bind(old_chat_id)
        .bind(new_chat_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM llm_usage_daily WHERE chat_id = ?1")
            .bind(old_chat_id)
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;
        Ok(camps.rows_affected())
    }

    #[allow(clippy::too_many_lines)]
    async fn commit_turn_resolution(&self, commit: &TurnCommit) -> Result<TurnCommitResult> {
        validate_turn_commit(commit)?;
        let mut tx = self.writer.begin_with("BEGIN IMMEDIATE").await?;
        let camp_row = sqlx::query_as::<_, CampaignRow>(
            "SELECT id, telegram_chat_id, telegram_thread_id, name, settings_json, owner_id, members_json,
                    turn, version, initiative_json, active_character
               FROM campaigns
              WHERE id = ?1",
        )
        .bind(&commit.campaign_id.0)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| StorageError::CampaignNotFound(commit.campaign_id.0.clone()))?;
        let mut campaign = camp_row.into_model()?;
        if campaign.version != commit.expected_campaign_version {
            return Err(StorageError::VersionConflict {
                campaign_id: commit.campaign_id.0.clone(),
                stored: campaign.version,
                attempted: commit.expected_campaign_version,
            });
        }

        let mut closed_window = commit.closed_window.clone();
        let expected_win_ver = closed_window.version;
        closed_window.status = WindowStatus::Closed;
        closed_window.closing_started_at_ms = None;
        closed_window.version = expected_win_ver + 1;
        let now_iso = utc_now_iso();
        let win_res = sqlx::query(
            "UPDATE action_windows
                SET scene_id = ?3, kind = ?4, status = 'closed', deadline_ms = ?5,
                    window_json = ?6, updated_at = ?7, version = ?8
              WHERE id = ?1 AND campaign_id = ?2 AND version = ?9",
        )
        .bind(&closed_window.id.0)
        .bind(&commit.campaign_id.0)
        .bind(&closed_window.scene_id)
        .bind(window_kind_str(closed_window.kind))
        .bind(to_i64(closed_window.deadline_ms)?)
        .bind(serde_json::to_string(&closed_window)?)
        .bind(&now_iso)
        .bind(closed_window.version)
        .bind(expected_win_ver)
        .execute(&mut *tx)
        .await
        .map_err(|e| window_write_error(e, &commit.campaign_id))?;
        if win_res.rows_affected() == 0 {
            return Err(StorageError::VersionConflict {
                campaign_id: commit.campaign_id.0.clone(),
                stored: expected_win_ver,
                attempted: expected_win_ver,
            });
        }

        for sheet in &commit.updated_characters {
            let res = sqlx::query(
                "INSERT INTO characters (id, campaign_id, owner_id, sheet_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)
                 ON CONFLICT (id) DO UPDATE SET
                    owner_id = excluded.owner_id,
                    sheet_json = excluded.sheet_json,
                    updated_at = excluded.updated_at
                 WHERE characters.campaign_id = excluded.campaign_id",
            )
            .bind(&sheet.id.0)
            .bind(&sheet.campaign_id.0)
            .bind(sheet.owner.0)
            .bind(serde_json::to_string(sheet)?)
            .bind(&now_iso)
            .execute(&mut *tx)
            .await?;
            if res.rows_affected() == 0 {
                return Err(StorageError::TenantMismatch {
                    entity_id: sheet.id.0.clone(),
                });
            }
        }

        for (event, at_ms) in &commit.events {
            sqlx::query(
                "INSERT INTO game_events (campaign_id, at_ms, event_json) VALUES (?1, ?2, ?3)",
            )
            .bind(&event.campaign_id().0)
            .bind(to_i64(*at_ms)?)
            .bind(serde_json::to_string(event)?)
            .execute(&mut *tx)
            .await?;
        }

        if let Some(snapshot) = &commit.snapshot {
            sqlx::query(
                "INSERT INTO turn_snapshots (campaign_id, turn, taken_at_ms, snapshot_json)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (campaign_id, turn) DO UPDATE SET
                    taken_at_ms = excluded.taken_at_ms,
                    snapshot_json = excluded.snapshot_json",
            )
            .bind(&snapshot.campaign_id.0)
            .bind(i64::from(snapshot.turn.0))
            .bind(to_i64(snapshot.taken_at_ms)?)
            .bind(serde_json::to_string(snapshot)?)
            .execute(&mut *tx)
            .await?;
        }

        if let Some(summary) = &commit.episode_summary {
            sqlx::query(
                "INSERT INTO episode_summaries
                    (id, campaign_id, episode_number, summary_json, approved, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (campaign_id, episode_number) DO UPDATE SET
                    id = excluded.id,
                    summary_json = excluded.summary_json,
                    approved = excluded.approved,
                    updated_at = excluded.updated_at",
            )
            .bind(&summary.id)
            .bind(&summary.campaign_id.0)
            .bind(to_i32(summary.episode_number)?)
            .bind(serde_json::to_string(summary)?)
            .bind(i32::from(summary.approved))
            .bind(&now_iso)
            .execute(&mut *tx)
            .await?;
        }

        if let Some(scenario) = &commit.updated_scenario {
            sqlx::query(
                "INSERT INTO campaign_scenarios (campaign_id, scenario_id, version, scenario_json, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(campaign_id) DO UPDATE SET
                    scenario_id = excluded.scenario_id,
                    version = excluded.version,
                    scenario_json = excluded.scenario_json",
            )
            .bind(&commit.campaign_id.0)
            .bind(&scenario.id)
            .bind(i64::from(scenario.version))
            .bind(serde_json::to_string(scenario)?)
            .bind(&now_iso)
            .execute(&mut *tx)
            .await?;
        }

        if let Some(projection) = &commit.updated_projection {
            let now_ms = to_i64(u64::try_from(Utc::now().timestamp_millis()).unwrap_or(0))?;
            sqlx::query(
                "INSERT INTO campaign_projections (campaign_id, state_json, updated_at_ms)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(campaign_id) DO UPDATE SET
                    state_json = excluded.state_json,
                    updated_at_ms = excluded.updated_at_ms",
            )
            .bind(&commit.campaign_id.0)
            .bind(serde_json::to_string(projection)?)
            .bind(now_ms)
            .execute(&mut *tx)
            .await?;
        }

        if let Some(record) = &commit.turn_record {
            let rec_res = sqlx::query(
                "INSERT INTO turn_records (id, campaign_id, turn_number, record_json, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(id) DO UPDATE SET
                    turn_number = excluded.turn_number,
                    record_json = excluded.record_json,
                    created_at_ms = excluded.created_at_ms
                 WHERE turn_records.campaign_id = excluded.campaign_id",
            )
            .bind(&record.id)
            .bind(&record.campaign_id.0)
            .bind(to_i32(record.turn_number)?)
            .bind(serde_json::to_string(record)?)
            .bind(to_i64(record.created_at_ms)?)
            .execute(&mut *tx)
            .await?;
            if rec_res.rows_affected() == 0 {
                return Err(StorageError::TenantMismatch {
                    entity_id: record.id.clone(),
                });
            }
        }

        if let Some(new_chapter) = commit.prune_stale_rest_before_chapter {
            let now_ms = to_i64(u64::try_from(Utc::now().timestamp_millis()).unwrap_or(0))?;
            sqlx::query(
                "UPDATE deferred_events
                    SET status = 'expired',
                        updated_at_ms = ?3
                  WHERE campaign_id = ?1
                    AND status = 'pending'
                    AND expire_on_chapter_change = 1
                    AND created_chapter < ?2",
            )
            .bind(&commit.campaign_id.0)
            .bind(to_i32(new_chapter)?)
            .bind(now_ms)
            .execute(&mut *tx)
            .await?;
        }

        for deferred in &commit.deferred_events {
            let status = match deferred.status.as_str() {
                "pending" | "delivered" | "expired" => deferred.status.as_str(),
                _ => "pending",
            };
            sqlx::query(
                "INSERT INTO deferred_events
                    (dedupe_key, campaign_id, source_id, event_kind, effect_key, recipient, reason,
                     created_chapter, expire_on_chapter_change, status, payload_json, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                 ON CONFLICT(dedupe_key) DO NOTHING",
            )
            .bind(&deferred.dedupe_key)
            .bind(&deferred.campaign_id.0)
            .bind(&deferred.source_id)
            .bind(&deferred.event_kind)
            .bind(&deferred.effect_key)
            .bind(&deferred.recipient)
            .bind(&deferred.reason)
            .bind(to_i32(deferred.created_chapter)?)
            .bind(i32::from(deferred.expire_on_chapter_change))
            .bind(status)
            .bind(serde_json::to_string(&deferred.payload_json)?)
            .bind(to_i64(deferred.created_at_ms)?)
            .bind(to_i64(deferred.updated_at_ms)?)
            .execute(&mut *tx)
            .await?;
        }

        if commit.advance_turn {
            campaign.next_turn();
        }
        let expected_camp_ver = campaign.version;
        campaign.version = expected_camp_ver + 1;
        let camp_res = sqlx::query(
            "UPDATE campaigns
                SET turn = ?2,
                    version = ?3,
                    updated_at = ?4
              WHERE id = ?1 AND version = ?5",
        )
        .bind(&campaign.id.0)
        .bind(i64::from(campaign.turn.0))
        .bind(campaign.version)
        .bind(&now_iso)
        .bind(expected_camp_ver)
        .execute(&mut *tx)
        .await?;
        if camp_res.rows_affected() == 0 {
            return Err(StorageError::VersionConflict {
                campaign_id: commit.campaign_id.0.clone(),
                stored: expected_camp_ver,
                attempted: expected_camp_ver,
            });
        }

        let next_window = if let Some(next) = &commit.next_window {
            let mut next_open = next.clone();
            next_open.status = WindowStatus::Open;
            next_open.closing_started_at_ms = None;
            sqlx::query(
                "INSERT INTO action_windows
                    (id, campaign_id, scene_id, kind, status, opens_at_ms, deadline_ms, version, window_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 'open', ?5, ?6, ?7, ?8, ?9)",
            )
            .bind(&next_open.id.0)
            .bind(&next_open.campaign_id.0)
            .bind(&next_open.scene_id)
            .bind(window_kind_str(next_open.kind))
            .bind(to_i64(next_open.opens_at_ms)?)
            .bind(to_i64(next_open.deadline_ms)?)
            .bind(next_open.version)
            .bind(serde_json::to_string(&next_open)?)
            .bind(&now_iso)
            .execute(&mut *tx)
            .await
            .map_err(|e| window_write_error(e, &commit.campaign_id))?;
            Some(next_open)
        } else {
            None
        };

        if let Some(delivery) = &commit.outbox_delivery {
            // Use the authoritative chat_id / thread_id from the locked campaign row so a
            // concurrent migrate_chat or /topic never routes this outbox row to a stale chat.
            let target_chat_id = campaign.telegram_chat_id;
            let target_thread_id = campaign.telegram_thread_id.or(delivery.thread_id);
            sqlx::query(
                "INSERT INTO pending_deliveries
                    (id, campaign_id, chat_id, thread_id, payload_json, attempts, next_attempt_at_ms, created_at, status, sent_parts)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?9)
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(&delivery.id)
            .bind(&delivery.campaign_id.0)
            .bind(target_chat_id)
            .bind(target_thread_id)
            .bind(serde_json::to_string(&delivery.payload_json)?)
            .bind(i64::from(delivery.attempts))
            .bind(to_i64(delivery.next_attempt_at_ms)?)
            .bind(&now_iso)
            .bind(i64::from(delivery.sent_parts))
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(TurnCommitResult {
            campaign,
            closed_window,
            next_window,
        })
    }

    async fn upsert_character(&self, sheet: &CharacterSheet) -> Result<()> {
        let now = utc_now_iso();
        let result = sqlx::query(
            "INSERT INTO characters (id, campaign_id, owner_id, sheet_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)
             ON CONFLICT (id) DO UPDATE SET
                owner_id = excluded.owner_id,
                sheet_json = excluded.sheet_json,
                updated_at = excluded.updated_at
             WHERE characters.campaign_id = excluded.campaign_id",
        )
        .bind(sheet.id.0.clone())
        .bind(sheet.campaign_id.0.clone())
        .bind(sheet.owner.0)
        .bind(serde_json::to_string(sheet)?)
        .bind(&now)
        .execute(&self.writer)
        .await?;
        if result.rows_affected() == 0 {
            return Err(StorageError::TenantMismatch {
                entity_id: sheet.id.0.clone(),
            });
        }
        Ok(())
    }

    async fn list_characters(&self, campaign_id: &CampaignId) -> Result<Vec<CharacterSheet>> {
        let rows = sqlx::query_as::<_, SheetRow>(
            "SELECT sheet_json FROM characters WHERE campaign_id = ?1 ORDER BY created_at, id",
        )
        .bind(campaign_id.0.clone())
        .fetch_all(&self.reader)
        .await?;
        rows.into_iter()
            .map(|row| Ok(serde_json::from_str(&row.sheet_json)?))
            .collect()
    }

    async fn append_event(&self, event: &GameEvent, at_ms: u64) -> Result<u64> {
        let row = sqlx::query_as::<_, SeqRow>(
            "INSERT INTO game_events (campaign_id, at_ms, event_json)
             VALUES (?1, ?2, ?3)
             RETURNING seq",
        )
        .bind(event.campaign_id().0.clone())
        .bind(to_i64(at_ms)?)
        .bind(serde_json::to_string(event)?)
        .fetch_one(&self.writer)
        .await?;
        to_u64(row.seq)
    }

    async fn list_events(
        &self,
        campaign_id: &CampaignId,
        after_seq: u64,
        limit: i64,
    ) -> Result<Vec<RecordedEvent>> {
        let rows = sqlx::query_as::<_, EventRow>(
            "SELECT seq, at_ms, event_json
               FROM game_events
              WHERE campaign_id = ?1 AND seq > ?2
              ORDER BY seq
              LIMIT ?3",
        )
        .bind(campaign_id.0.clone())
        .bind(to_i64(after_seq)?)
        .bind(limit.clamp(0, 5_000))
        .fetch_all(&self.reader)
        .await?;
        rows.into_iter()
            .map(|row| {
                Ok(RecordedEvent {
                    seq: to_u64(row.seq)?,
                    at_ms: to_u64(row.at_ms)?,
                    event: serde_json::from_str(&row.event_json)?,
                })
            })
            .collect()
    }

    async fn list_recent_events(
        &self,
        campaign_id: &CampaignId,
        limit: i64,
    ) -> Result<Vec<RecordedEvent>> {
        let rows = sqlx::query_as::<_, EventRow>(
            "SELECT seq, at_ms, event_json
               FROM game_events
              WHERE campaign_id = ?1
              ORDER BY seq DESC
              LIMIT ?2",
        )
        .bind(campaign_id.0.clone())
        .bind(limit.max(0))
        .fetch_all(&self.reader)
        .await?;
        let mut out: Vec<RecordedEvent> = rows
            .into_iter()
            .map(|row| {
                Ok(RecordedEvent {
                    seq: to_u64(row.seq)?,
                    at_ms: to_u64(row.at_ms)?,
                    event: serde_json::from_str(&row.event_json)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        out.reverse();
        Ok(out)
    }

    async fn save_snapshot(&self, snapshot: &TurnSnapshot) -> Result<()> {
        sqlx::query(
            "INSERT INTO turn_snapshots (campaign_id, turn, taken_at_ms, snapshot_json)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (campaign_id, turn) DO UPDATE SET
                taken_at_ms = excluded.taken_at_ms,
                snapshot_json = excluded.snapshot_json",
        )
        .bind(snapshot.campaign_id.0.clone())
        .bind(i64::from(snapshot.turn.0))
        .bind(to_i64(snapshot.taken_at_ms)?)
        .bind(serde_json::to_string(snapshot)?)
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    async fn pop_latest_snapshot(&self, campaign_id: &CampaignId) -> Result<Option<TurnSnapshot>> {
        let row = sqlx::query_as::<_, SnapshotRow>(
            "DELETE FROM turn_snapshots
              WHERE campaign_id = ?1
                AND turn = (SELECT MAX(turn) FROM turn_snapshots WHERE campaign_id = ?1)
              RETURNING snapshot_json",
        )
        .bind(campaign_id.0.clone())
        .fetch_optional(&self.writer)
        .await?;
        row.map(|row| Ok(serde_json::from_str(&row.snapshot_json)?))
            .transpose()
    }

    async fn add_lore(
        &self,
        campaign_id: &CampaignId,
        title: &str,
        body: &str,
        is_secret: bool,
    ) -> Result<i64> {
        let row = sqlx::query_as::<_, IdRow>(
            "INSERT INTO lore_entries (campaign_id, title, body, is_secret)
             VALUES (?1, ?2, ?3, ?4)
             RETURNING id",
        )
        .bind(campaign_id.0.clone())
        .bind(title)
        .bind(body)
        .bind(is_secret)
        .fetch_one(&self.writer)
        .await?;
        Ok(row.id)
    }

    async fn search_lore(
        &self,
        campaign_id: &CampaignId,
        query: &str,
        include_secret: bool,
    ) -> Result<Vec<LoreHit>> {
        let cid = campaign_id.0.clone();
        let trimmed = query.trim();
        let secret_flag = i64::from(include_secret);

        if trimmed.is_empty() {
            let pattern = format!("%{trimmed}%");
            let rows = sqlx::query_as::<_, LoreRow>(
                "SELECT l.id, l.campaign_id, l.title, l.body, l.is_secret
                   FROM lore_entries l
                  WHERE l.campaign_id = ?1
                    AND (l.title LIKE ?2 OR l.body LIKE ?2)
                    AND (?3 = 1 OR l.is_secret = 0)
                  ORDER BY l.id
                  LIMIT 50",
            )
            .bind(&cid)
            .bind(pattern)
            .bind(secret_flag)
            .fetch_all(&self.reader)
            .await?;
            return Ok(rows.into_iter().map(LoreRow::into_hit).collect());
        }

        let rows = sqlx::query_as::<_, LoreRow>(
            "SELECT l.id, l.campaign_id, l.title, l.body, l.is_secret
               FROM lore_entries l
               JOIN lore_fts ON lore_fts.rowid = l.id
              WHERE lore_fts MATCH ?1
                AND l.campaign_id = ?2
                AND (?3 = 1 OR l.is_secret = 0)
              ORDER BY rank
              LIMIT 50",
        )
        .bind(fts_match_query(trimmed))
        .bind(&cid)
        .bind(secret_flag)
        .fetch_all(&self.reader)
        .await?;
        Ok(rows.into_iter().map(LoreRow::into_hit).collect())
    }

    async fn upsert_window(&self, window: &ActionWindow) -> Result<ActionWindow> {
        let opens_at_ms = to_i64(window.opens_at_ms)?;
        let deadline_ms = to_i64(window.deadline_ms)?;
        let updated_at = utc_now_iso();
        let kind = window_kind_str(window.kind);
        let status = window_status_str(window.status);
        let campaign_id = window.campaign_id.clone();

        let mut tx = self.writer.begin_with("BEGIN IMMEDIATE").await?;

        let stored: Option<(String, i64)> =
            sqlx::query_as("SELECT campaign_id, version FROM action_windows WHERE id = ?1")
                .bind(&window.id.0)
                .fetch_optional(&mut *tx)
                .await?;

        let mut out = window.clone();
        match stored {
            None => {
                let json = serde_json::to_string(&out)?;
                sqlx::query(
                    "INSERT INTO action_windows
                        (id, campaign_id, scene_id, kind, status, opens_at_ms, deadline_ms, version, window_json, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                )
                .bind(&out.id.0)
                .bind(&campaign_id.0)
                .bind(&out.scene_id)
                .bind(kind)
                .bind(status)
                .bind(opens_at_ms)
                .bind(deadline_ms)
                .bind(out.version)
                .bind(&json)
                .bind(&updated_at)
                .execute(&mut *tx)
                .await
                .map_err(|e| window_write_error(e, &campaign_id))?;
            }
            Some((existing_cid, _)) if existing_cid != campaign_id.0 => {
                return Err(StorageError::TenantMismatch {
                    entity_id: window.id.0.clone(),
                });
            }
            Some((_, v)) if v != window.version => {
                return Err(StorageError::VersionConflict {
                    campaign_id: campaign_id.0,
                    stored: v,
                    attempted: window.version,
                });
            }
            Some((_, v)) => {
                out.version = v + 1;
                let json = serde_json::to_string(&out)?;
                let res = sqlx::query(
                    "UPDATE action_windows
                        SET scene_id = ?3, kind = ?4, status = ?5, opens_at_ms = ?6,
                            deadline_ms = ?7, window_json = ?8, updated_at = ?9, version = ?10
                      WHERE id = ?1 AND campaign_id = ?2 AND version = ?11 AND status <> 'closed'",
                )
                .bind(&out.id.0)
                .bind(&campaign_id.0)
                .bind(&out.scene_id)
                .bind(kind)
                .bind(status)
                .bind(opens_at_ms)
                .bind(deadline_ms)
                .bind(&json)
                .bind(&updated_at)
                .bind(out.version)
                .bind(v)
                .execute(&mut *tx)
                .await
                .map_err(|e| window_write_error(e, &campaign_id))?;
                if res.rows_affected() == 0 {
                    return Err(StorageError::VersionConflict {
                        campaign_id: campaign_id.0,
                        stored: v,
                        attempted: window.version,
                    });
                }
            }
        }
        tx.commit().await?;
        Ok(out)
    }

    async fn get_open_window(&self, campaign_id: &CampaignId) -> Result<Option<ActionWindow>> {
        let row: Option<(i64, String, String)> = sqlx::query_as(
            "SELECT version, status, window_json FROM action_windows
              WHERE campaign_id = ?1 AND status IN ('open', 'closing')
              ORDER BY updated_at DESC LIMIT 1",
        )
        .bind(&campaign_id.0)
        .fetch_optional(&self.reader)
        .await?;
        row.map(|(ver, status, j)| {
            let w: ActionWindow = serde_json::from_str(&j)?;
            Ok(sync_window_columns(w, ver, &status))
        })
        .transpose()
    }

    async fn get_last_closed_window(
        &self,
        campaign_id: &CampaignId,
    ) -> Result<Option<ActionWindow>> {
        let row: Option<(i64, String, String)> = sqlx::query_as(
            "SELECT version, status, window_json FROM action_windows WHERE campaign_id = ?1 AND status = 'closed'
             ORDER BY opens_at_ms DESC, updated_at DESC, id DESC
             LIMIT 1",
        )
        .bind(&campaign_id.0)
        .fetch_optional(&self.reader)
        .await?;
        row.map(|(ver, status, json)| {
            let w: ActionWindow = serde_json::from_str(&json)?;
            Ok(sync_window_columns(w, ver, &status))
        })
        .transpose()
    }

    async fn get_current_scene_id(&self, campaign_id: &CampaignId) -> Result<Option<String>> {
        let scene_id = sqlx::query_scalar(
            "SELECT scene_id FROM action_windows WHERE campaign_id = ?1
              ORDER BY CASE WHEN status IN ('open', 'closing') THEN 0 ELSE 1 END,
                       opens_at_ms DESC,
                       updated_at DESC, id DESC
              LIMIT 1",
        )
        .bind(&campaign_id.0)
        .fetch_optional(&self.reader)
        .await?;
        Ok(scene_id)
    }

    async fn list_expired_open_windows(&self, now_ms: u64) -> Result<Vec<ActionWindow>> {
        // Explicit `w.status IN ('open', 'closing')` lets SQLite use `action_windows_active_deadline_idx`.
        // Also includes early-close open windows whose `next_retry_at_ms <= now_ms` after a DM error.
        let rows: Vec<(String, i64, String, String)> = sqlx::query_as(
            "SELECT w.id, w.version, w.status, w.window_json
               FROM action_windows w
               JOIN campaigns c ON c.id = w.campaign_id
               LEFT JOIN bot_chats bc ON bc.chat_id = c.telegram_chat_id
              WHERE w.status IN ('open', 'closing')
                AND (
                    w.status = 'closing'
                    OR w.deadline_ms <= ?1
                    OR (
                        json_valid(w.window_json) = 1
                        AND json_extract(w.window_json, '$.next_retry_at_ms') IS NOT NULL
                        AND CAST(json_extract(w.window_json, '$.next_retry_at_ms') AS INTEGER) <= ?1
                    )
                )
                AND COALESCE(bc.status, 'active') = 'active'
              ORDER BY w.deadline_ms
              LIMIT 100",
        )
        .bind(to_i64(now_ms)?)
        .fetch_all(&self.reader)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for (id, ver, status, json) in rows {
            match serde_json::from_str::<ActionWindow>(&json) {
                Ok(w) => out.push(sync_window_columns(w, ver, &status)),
                Err(err) => {
                    tracing::error!(
                        window_id = %id,
                        error = %err,
                        "skipping corrupt action_window row during deadline sweep"
                    );
                }
            }
        }
        Ok(out)
    }

    async fn list_windows_needing_reminder(
        &self,
        now_ms: u64,
        horizon_ms: u64,
    ) -> Result<Vec<ActionWindow>> {
        let upper = now_ms.saturating_add(horizon_ms);
        let min_duration = horizon_ms.saturating_mul(2);
        let live_delay: u64 = 20 * 60 * 1000;
        let live_open_before = now_ms.saturating_sub(live_delay);
        let rows: Vec<(String, i64, String, String)> = sqlx::query_as(
            "SELECT w.id, w.version, w.status, w.window_json
               FROM action_windows w
               JOIN campaigns c ON c.id = w.campaign_id
               LEFT JOIN bot_chats bc ON bc.chat_id = c.telegram_chat_id
              WHERE w.status = 'open'
                AND w.deadline_ms > ?1
                AND (
                    ((w.deadline_ms - w.opens_at_ms) > ?3 AND w.opens_at_ms <= ?4)
                    OR ((w.deadline_ms - w.opens_at_ms) >= ?3 AND w.deadline_ms <= ?2)
                )
                AND json_valid(w.window_json) = 1
                AND COALESCE(json_extract(w.window_json, '$.reminded_before_deadline'), 0) = 0
                AND COALESCE(bc.status, 'active') = 'active'
              ORDER BY w.deadline_ms
              LIMIT 50",
        )
        .bind(to_i64(now_ms)?)
        .bind(to_i64(upper)?)
        .bind(to_i64(min_duration)?)
        .bind(to_i64(live_open_before)?)
        .fetch_all(&self.reader)
        .await?;
        let mut out = Vec::new();
        for (id, ver, status, json) in rows {
            match serde_json::from_str::<ActionWindow>(&json) {
                Ok(w) => {
                    let w = sync_window_columns(w, ver, &status);
                    let duration = w.deadline_ms.saturating_sub(w.opens_at_ms);
                    let long_due = duration > min_duration && w.opens_at_ms <= live_open_before;
                    let short_due = duration >= min_duration && w.deadline_ms <= upper;
                    if !w.reminded_before_deadline && (long_due || short_due) {
                        out.push(w);
                    }
                }
                Err(err) => {
                    tracing::error!(
                        window_id = %id,
                        error = %err,
                        "skipping corrupt action_window row during reminder sweep"
                    );
                }
            }
        }
        Ok(out)
    }

    async fn close_open_windows_for_campaign(&self, campaign_id: &CampaignId) -> Result<u64> {
        let now = utc_now_iso();
        let res = sqlx::query(
            "UPDATE action_windows
                SET status = 'closed',
                    window_json = CASE
                        WHEN json_valid(window_json) = 1
                            THEN json_set(window_json, '$.status', 'closed', '$.version', version + 1)
                        ELSE window_json
                    END,
                    version = version + 1,
                    updated_at = ?2
              WHERE campaign_id = ?1
                AND status IN ('open', 'closing')",
        )
        .bind(&campaign_id.0)
        .bind(&now)
        .execute(&self.writer)
        .await?;
        Ok(res.rows_affected())
    }

    async fn mark_window_reminded(
        &self,
        campaign_id: &CampaignId,
        window_id: &WindowId,
    ) -> Result<bool> {
        let now = utc_now_iso();
        let res = sqlx::query(
            "UPDATE action_windows
                SET window_json = json_set(
                        window_json,
                        '$.reminded_before_deadline', json('true'),
                        '$.version', version + 1
                    ),
                    version = version + 1,
                    updated_at = ?3
              WHERE id = ?1
                AND campaign_id = ?2
                AND status = 'open'
                AND json_valid(window_json) = 1
                AND COALESCE(json_extract(window_json, '$.reminded_before_deadline'), 0) = 0",
        )
        .bind(&window_id.0)
        .bind(&campaign_id.0)
        .bind(&now)
        .execute(&self.writer)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    async fn set_window_scoreboard_message(
        &self,
        campaign_id: &CampaignId,
        window_id: &WindowId,
        message_id: i32,
    ) -> Result<bool> {
        let now = utc_now_iso();
        let res = sqlx::query(
            "UPDATE action_windows
                SET window_json = json_set(
                        window_json,
                        '$.scoreboard_message_id', ?3,
                        '$.version', version + 1
                    ),
                    version = version + 1,
                    updated_at = ?4
              WHERE id = ?1
                AND campaign_id = ?2
                AND status IN ('open', 'closing')
                AND json_valid(window_json) = 1",
        )
        .bind(&window_id.0)
        .bind(&campaign_id.0)
        .bind(message_id)
        .bind(&now)
        .execute(&self.writer)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    async fn clear_window_stakes_messages(&self, campaign_id: &CampaignId) -> Result<()> {
        let now = utc_now_iso();
        let mut tx = self.writer.begin_with("BEGIN IMMEDIATE").await?;
        let row: Option<(String, i64, String, String)> = sqlx::query_as(
            "SELECT id, version, status, window_json
               FROM action_windows
              WHERE campaign_id = ?1 AND status IN ('open', 'closing')
              ORDER BY updated_at DESC LIMIT 1",
        )
        .bind(&campaign_id.0)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((wid, ver, status, json)) = row
            && let Ok(parsed) = serde_json::from_str::<ActionWindow>(&json)
        {
            let mut w = sync_window_columns(parsed, ver, &status);
            let mut changed = false;
            for slot in w.slots.values_mut() {
                if let PlayerSlotState::ActionRecorded {
                    stakes_message_id, ..
                } = slot
                    && stakes_message_id.take().is_some()
                {
                    changed = true;
                }
            }
            if changed {
                w.version = ver + 1;
                let updated_json = serde_json::to_string(&w)?;
                sqlx::query(
                    "UPDATE action_windows
                        SET window_json = ?3, version = ?4, updated_at = ?5
                      WHERE id = ?1 AND version = ?2",
                )
                .bind(&wid)
                .bind(ver)
                .bind(&updated_json)
                .bind(w.version)
                .bind(&now)
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    async fn save_episode_summary(&self, summary: &EpisodeSummary) -> Result<()> {
        sqlx::query(
            "INSERT INTO episode_summaries
                (id, campaign_id, episode_number, summary_json, approved, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (campaign_id, episode_number) DO UPDATE SET
                id = excluded.id,
                summary_json = excluded.summary_json,
                approved = excluded.approved,
                updated_at = excluded.updated_at",
        )
        .bind(&summary.id)
        .bind(&summary.campaign_id.0)
        .bind(to_i32(summary.episode_number)?)
        .bind(serde_json::to_string(summary)?)
        .bind(i32::from(summary.approved))
        .bind(utc_now_iso())
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    async fn get_latest_episode_summary(
        &self,
        campaign_id: &CampaignId,
    ) -> Result<Option<EpisodeSummary>> {
        let json: Option<String> = sqlx::query_scalar::<_, String>(
            "SELECT summary_json FROM episode_summaries
              WHERE campaign_id = ?1
              ORDER BY episode_number DESC LIMIT 1",
        )
        .bind(&campaign_id.0)
        .fetch_optional(&self.reader)
        .await?;
        json.map(|j| Ok(serde_json::from_str(&j)?)).transpose()
    }

    async fn put_ui_callback(&self, cb: &UiCallback) -> Result<()> {
        sqlx::query(
            "INSERT INTO ui_callbacks (token, campaign_id, user_id, action_kind, payload_json, expires_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (token) DO UPDATE SET
                campaign_id = excluded.campaign_id,
                user_id = excluded.user_id,
                action_kind = excluded.action_kind,
                payload_json = excluded.payload_json,
                expires_at_ms = excluded.expires_at_ms",
        )
        .bind(&cb.token)
        .bind(&cb.campaign_id.0)
        .bind(cb.user_id.0)
        .bind(&cb.action_kind)
        .bind(serde_json::to_string(&cb.payload)?)
        .bind(to_i64(cb.expires_at_ms)?)
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    async fn insert_ui_callback_if_absent(&self, cb: &UiCallback) -> Result<bool> {
        let res = sqlx::query(
            "INSERT INTO ui_callbacks (token, campaign_id, user_id, action_kind, payload_json, expires_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (token) DO NOTHING",
        )
        .bind(&cb.token)
        .bind(&cb.campaign_id.0)
        .bind(cb.user_id.0)
        .bind(&cb.action_kind)
        .bind(serde_json::to_string(&cb.payload)?)
        .bind(to_i64(cb.expires_at_ms)?)
        .execute(&self.writer)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    async fn get_ui_callback(&self, token: &str, now_ms: u64) -> Result<Option<UiCallback>> {
        sqlx::query_as::<_, UiCallbackRow>(
            "SELECT token, campaign_id, user_id, action_kind, payload_json, expires_at_ms
               FROM ui_callbacks
              WHERE token = ?1 AND expires_at_ms > ?2",
        )
        .bind(token)
        .bind(to_i64(now_ms)?)
        .fetch_optional(&self.reader)
        .await?
        .map(UiCallbackRow::into_domain)
        .transpose()
    }

    async fn consume_ui_callback(
        &self,
        token: &str,
        user: UserId,
        expected_action_kind: &str,
        now_ms: u64,
    ) -> Result<Option<UiCallback>> {
        let row = sqlx::query_as::<_, UiCallbackRow>(
            "DELETE FROM ui_callbacks
              WHERE token = ?1
                AND user_id = ?2
                AND action_kind = ?3
                AND expires_at_ms > ?4
              RETURNING token, campaign_id, user_id, action_kind, payload_json, expires_at_ms",
        )
        .bind(token)
        .bind(user.0)
        .bind(expected_action_kind)
        .bind(to_i64(now_ms)?)
        .fetch_optional(&self.writer)
        .await?;
        row.map(UiCallbackRow::into_domain).transpose()
    }

    async fn extend_window_callbacks(
        &self,
        campaign_id: &CampaignId,
        new_expires_at_ms: u64,
    ) -> Result<u64> {
        let res = sqlx::query(
            "UPDATE ui_callbacks
                SET expires_at_ms = MAX(expires_at_ms, ?2)
              WHERE campaign_id = ?1
                AND action_kind IN (
                    'roll_now', 'safe_fallback', 'confirm_action',
                    'scene_menu', 'scene_stakes',
                    'vote', 'vote_option',
                    'join_fighter', 'join_rogue', 'join_cleric', 'join_wizard', 'join_pregen'
                )",
        )
        .bind(&campaign_id.0)
        .bind(to_i64(new_expires_at_ms)?)
        .execute(&self.writer)
        .await?;
        Ok(res.rows_affected())
    }

    async fn consume_oneshot_confirmation(
        &self,
        token: &str,
        user: UserId,
        now_ms: u64,
    ) -> Result<bool> {
        let result = sqlx::query(
            "DELETE FROM ui_callbacks WHERE token = ?1 AND user_id = ?2
             AND expires_at_ms > ?3 AND action_kind = 'replace_oneshot'",
        )
        .bind(token)
        .bind(user.0)
        .bind(to_i64(now_ms)?)
        .execute(&self.writer)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    async fn prune_expired_callbacks(&self, now_ms: u64) -> Result<u64> {
        let res = sqlx::query("DELETE FROM ui_callbacks WHERE expires_at_ms <= ?1")
            .bind(to_i64(now_ms)?)
            .execute(&self.writer)
            .await?;
        Ok(res.rows_affected())
    }

    async fn ping(&self) -> Result<()> {
        let _: (i64,) = sqlx::query_as("SELECT 1").fetch_one(&self.reader).await?;
        Ok(())
    }

    async fn upsert_bot_chat(
        &self,
        chat_id: i64,
        chat_type: &str,
        title: Option<&str>,
        status: &str,
        now_ms: u64,
    ) -> Result<()> {
        let now = to_i64(now_ms)?;
        let left_at = (status != "active").then_some(now);
        sqlx::query(
            "INSERT INTO bot_chats (chat_id, chat_type, title, status, added_at_ms, last_activity_ms, left_at_ms, changelog_enabled)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, 0)
             ON CONFLICT(chat_id) DO UPDATE SET
               chat_type = CASE WHEN excluded.chat_type = 'unknown' THEN bot_chats.chat_type ELSE excluded.chat_type END,
               title = COALESCE(excluded.title, bot_chats.title),
               status = excluded.status,
               last_activity_ms = CASE WHEN excluded.status = 'active' THEN excluded.last_activity_ms ELSE bot_chats.last_activity_ms END,
               left_at_ms = CASE WHEN excluded.status = 'active' THEN NULL ELSE COALESCE(excluded.left_at_ms, bot_chats.left_at_ms) END",
        )
        .bind(chat_id)
        .bind(chat_type)
        .bind(title)
        .bind(status)
        .bind(now)
        .bind(left_at)
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    async fn increment_chat_activity(
        &self,
        chat_id: i64,
        turns_delta: i64,
        rolls_delta: i64,
        commands_delta: i64,
        now_ms: u64,
    ) -> Result<()> {
        let now = to_i64(now_ms)?;
        sqlx::query(
            "UPDATE bot_chats
                SET turns_count = turns_count + ?2,
                    rolls_count = rolls_count + ?3,
                    commands_count = commands_count + ?4,
                    last_activity_ms = ?5
              WHERE chat_id = ?1",
        )
        .bind(chat_id)
        .bind(turns_delta)
        .bind(rolls_delta)
        .bind(commands_delta)
        .bind(now)
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    async fn get_business_stats(&self, now_ms: u64) -> Result<crate::BusinessStats> {
        #[derive(sqlx::FromRow)]
        struct ChatAggRow {
            total_chats: i64,
            active_chats: i64,
            left_chats: i64,
            organic_active_chats: i64,
            test_active_chats: i64,
            chats_active_24h: i64,
            chats_active_7d: i64,
            organic_chats_active_24h: i64,
            organic_chats_active_7d: i64,
            chats_zero_turns: i64,
            organic_chats_zero_turns: i64,
            total_turns: i64,
            total_rolls: i64,
        }
        #[derive(sqlx::FromRow)]
        struct ChatRow {
            chat_id: i64,
            chat_type: String,
            title: Option<String>,
            status: String,
            added_at_ms: i64,
            last_activity_ms: i64,
            left_at_ms: Option<i64>,
            turns_count: i64,
            rolls_count: i64,
            commands_count: i64,
            is_test: i64,
        }
        #[derive(sqlx::FromRow)]
        struct CampRow {
            id: String,
            telegram_chat_id: i64,
            name: String,
            settings_json: String,
            members_json: String,
            turn: i64,
            updated_at: String,
            chat_title: Option<String>,
            is_test: i64,
        }
        #[derive(sqlx::FromRow)]
        struct OrganicCampAggRow {
            organic_campaigns: i64,
            organic_resolved_turns: i64,
        }

        let day_ms: u64 = 86_400_000;
        let cutoff_24h = to_i64(now_ms.saturating_sub(day_ms))?;
        let cutoff_7d = to_i64(now_ms.saturating_sub(7 * day_ms))?;

        let agg = sqlx::query_as::<_, ChatAggRow>(
            "SELECT COUNT(*) AS total_chats,
                    COALESCE(SUM(CASE WHEN status = 'active' THEN 1 ELSE 0 END), 0) AS active_chats,
                    COALESCE(SUM(CASE WHEN status != 'active' THEN 1 ELSE 0 END), 0) AS left_chats,
                    COALESCE(SUM(CASE WHEN status = 'active' AND is_test = 0 THEN 1 ELSE 0 END), 0) AS organic_active_chats,
                    COALESCE(SUM(CASE WHEN status = 'active' AND is_test != 0 THEN 1 ELSE 0 END), 0) AS test_active_chats,
                    COALESCE(SUM(CASE WHEN status = 'active' AND last_activity_ms >= ?1 THEN 1 ELSE 0 END), 0) AS chats_active_24h,
                    COALESCE(SUM(CASE WHEN status = 'active' AND last_activity_ms >= ?2 THEN 1 ELSE 0 END), 0) AS chats_active_7d,
                    COALESCE(SUM(CASE WHEN status = 'active' AND is_test = 0 AND last_activity_ms >= ?1 THEN 1 ELSE 0 END), 0) AS organic_chats_active_24h,
                    COALESCE(SUM(CASE WHEN status = 'active' AND is_test = 0 AND last_activity_ms >= ?2 THEN 1 ELSE 0 END), 0) AS organic_chats_active_7d,
                    COALESCE(SUM(CASE WHEN status = 'active' AND turns_count = 0 THEN 1 ELSE 0 END), 0) AS chats_zero_turns,
                    COALESCE(SUM(CASE WHEN status = 'active' AND is_test = 0 AND turns_count = 0 THEN 1 ELSE 0 END), 0) AS organic_chats_zero_turns,
                    COALESCE(SUM(turns_count), 0) AS total_turns,
                    COALESCE(SUM(rolls_count), 0) AS total_rolls
               FROM bot_chats",
        )
        .bind(cutoff_24h)
        .bind(cutoff_7d)
        .fetch_one(&self.reader)
        .await?;

        let mut stats = crate::BusinessStats {
            total_chats: agg.total_chats,
            active_chats: agg.active_chats,
            left_chats: agg.left_chats,
            organic_active_chats: agg.organic_active_chats,
            test_active_chats: agg.test_active_chats,
            chats_active_24h: agg.chats_active_24h,
            chats_active_7d: agg.chats_active_7d,
            organic_chats_active_24h: agg.organic_chats_active_24h,
            organic_chats_active_7d: agg.organic_chats_active_7d,
            chats_zero_turns: agg.chats_zero_turns,
            organic_chats_zero_turns: agg.organic_chats_zero_turns,
            total_turns: agg.total_turns,
            total_rolls: agg.total_rolls,
            chats_truncated: agg.total_chats > 200,
            ..Default::default()
        };

        let rows = sqlx::query_as::<_, ChatRow>(
            "SELECT chat_id, chat_type, title, status, added_at_ms, last_activity_ms,
                    left_at_ms, turns_count, rolls_count, commands_count, is_test
               FROM bot_chats
              ORDER BY last_activity_ms DESC
              LIMIT 200",
        )
        .fetch_all(&self.reader)
        .await?;

        for r in rows {
            stats.chats.push(crate::BotChatRecord {
                chat_id: r.chat_id,
                chat_type: r.chat_type,
                title: r.title,
                status: r.status,
                added_at_ms: u64::try_from(r.added_at_ms).unwrap_or(0),
                last_activity_ms: u64::try_from(r.last_activity_ms).unwrap_or(0),
                left_at_ms: r.left_at_ms.and_then(|v| u64::try_from(v).ok()),
                turns_count: r.turns_count,
                rolls_count: r.rolls_count,
                commands_count: r.commands_count,
                is_test: r.is_test != 0,
            });
        }

        stats.total_campaigns = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM campaigns")
            .fetch_one(&self.reader)
            .await?;
        stats.total_resolved_turns =
            sqlx::query_scalar::<_, i64>("SELECT COALESCE(SUM(turn), 0) FROM campaigns")
                .fetch_one(&self.reader)
                .await?;
        let organic_camp = sqlx::query_as::<_, OrganicCampAggRow>(
            "SELECT COUNT(*) AS organic_campaigns,
                    COALESCE(SUM(CASE WHEN c.turn > 1 THEN c.turn - 1 ELSE 0 END), 0) AS organic_resolved_turns
               FROM campaigns c
               LEFT JOIN bot_chats b ON b.chat_id = c.telegram_chat_id
              WHERE COALESCE(b.is_test, 0) = 0",
        )
        .fetch_one(&self.reader)
        .await?;
        stats.organic_campaigns = organic_camp.organic_campaigns;
        stats.organic_resolved_turns = organic_camp.organic_resolved_turns;
        stats.open_windows = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM action_windows WHERE status IN ('open', 'closing')",
        )
        .fetch_one(&self.reader)
        .await?;
        stats.outbox_pending = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM pending_deliveries WHERE status = 'pending'",
        )
        .fetch_one(&self.reader)
        .await?;
        stats.outbox_dead = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM pending_deliveries WHERE status = 'dead'",
        )
        .fetch_one(&self.reader)
        .await?;
        stats.total_characters = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM characters")
            .fetch_one(&self.reader)
            .await?;
        stats.total_events = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM game_events")
            .fetch_one(&self.reader)
            .await?;

        let camp_rows = sqlx::query_as::<_, CampRow>(
            "SELECT c.id, c.telegram_chat_id, c.name, c.settings_json, c.members_json,
                    c.turn, c.updated_at, b.title AS chat_title,
                    COALESCE(b.is_test, 0) AS is_test
               FROM campaigns c
               LEFT JOIN bot_chats b ON b.chat_id = c.telegram_chat_id
              ORDER BY c.updated_at DESC
              LIMIT 50",
        )
        .fetch_all(&self.reader)
        .await?;
        for cr in camp_rows {
            let members_count = serde_json::from_str::<
                std::collections::BTreeMap<String, serde_json::Value>,
            >(&cr.members_json)
            .map_or(0, |m| m.len());
            let ruleset =
                serde_json::from_str::<dnd_domain::model::CampaignSettings>(&cr.settings_json)
                    .map_or_else(|_| "Unknown".to_owned(), |s| format!("{:?}", s.ruleset));
            stats.recent_campaigns.push(crate::CampaignStatRow {
                id: cr.id,
                chat_id: cr.telegram_chat_id,
                chat_title: cr.chat_title,
                name: cr.name,
                turn: u32::try_from(cr.turn).unwrap_or(0),
                members_count,
                ruleset,
                updated_at: cr.updated_at,
                is_test: cr.is_test != 0,
            });
        }
        stats.llm_usage_7d = self.get_llm_usage_summary(7).await?;
        Ok(stats)
    }

    async fn get_chat_settings(&self, chat_id: i64) -> Result<crate::ChatSettings> {
        #[derive(sqlx::FromRow)]
        struct SettingsRow {
            auto_cleanup_secs: i64,
            changelog_enabled: i64,
            last_announced_version: Option<String>,
            tags_enabled: i64,
            short_delivery_enabled: i64,
            illustrations_enabled: Option<i64>,
        }
        let row = sqlx::query_as::<_, SettingsRow>(
            "SELECT auto_cleanup_secs, changelog_enabled, last_announced_version, tags_enabled, short_delivery_enabled, illustrations_enabled
               FROM bot_chats
              WHERE chat_id = ?1",
        )
        .bind(chat_id)
        .fetch_optional(&self.reader)
        .await?;
        Ok(match row {
            Some(r) => crate::ChatSettings {
                auto_cleanup_secs: u64::try_from(r.auto_cleanup_secs).unwrap_or(300),
                changelog_enabled: r.changelog_enabled != 0,
                last_announced_version: r.last_announced_version,
                tags_enabled: r.tags_enabled != 0,
                short_delivery_enabled: r.short_delivery_enabled != 0,
                illustrations_enabled: r.illustrations_enabled.map(|v| v != 0),
            },
            None => crate::ChatSettings::default(),
        })
    }

    async fn set_chat_cleanup_secs(&self, chat_id: i64, secs: u64) -> Result<()> {
        let secs_i64 = to_i64(secs)?;
        let now = to_i64(u64::try_from(Utc::now().timestamp_millis()).unwrap_or(0))?;
        sqlx::query(
            "INSERT INTO bot_chats (chat_id, chat_type, status, added_at_ms, last_activity_ms, auto_cleanup_secs, changelog_enabled)
             VALUES (?1, 'unknown', 'active', ?2, ?2, ?3, 0)
             ON CONFLICT(chat_id) DO UPDATE SET auto_cleanup_secs = excluded.auto_cleanup_secs",
        )
        .bind(chat_id)
        .bind(now)
        .bind(secs_i64)
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    async fn set_chat_changelog_enabled(&self, chat_id: i64, enabled: bool) -> Result<()> {
        let flag: i64 = i64::from(enabled);
        let now = to_i64(u64::try_from(Utc::now().timestamp_millis()).unwrap_or(0))?;
        sqlx::query(
            "INSERT INTO bot_chats (chat_id, chat_type, status, added_at_ms, last_activity_ms, changelog_enabled)
             VALUES (?1, 'unknown', 'active', ?2, ?2, ?3)
             ON CONFLICT(chat_id) DO UPDATE SET changelog_enabled = excluded.changelog_enabled",
        )
        .bind(chat_id)
        .bind(now)
        .bind(flag)
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    async fn set_campaign_thread_id(&self, id: &CampaignId, thread_id: Option<i32>) -> Result<()> {
        sqlx::query(
            "UPDATE campaigns
                SET telegram_thread_id = ?1,
                    version = version + 1,
                    updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
              WHERE id = ?2",
        )
        .bind(thread_id)
        .bind(&id.0)
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    async fn set_chat_changelog_thread(&self, chat_id: i64, thread_id: Option<i32>) -> Result<()> {
        sqlx::query("UPDATE bot_chats SET changelog_thread_id = ?1 WHERE chat_id = ?2")
            .bind(thread_id)
            .bind(chat_id)
            .execute(&self.writer)
            .await?;
        Ok(())
    }

    async fn list_chats_needing_changelog(
        &self,
        current_version: &str,
    ) -> Result<Vec<(i64, Option<i32>)>> {
        let rows: Vec<(i64, Option<i32>)> = sqlx::query_as(
            "SELECT b.chat_id,
                    COALESCE(
                        b.changelog_thread_id,
                        (SELECT c.telegram_thread_id
                           FROM campaigns c
                          WHERE c.telegram_chat_id = b.chat_id
                          ORDER BY c.updated_at DESC
                          LIMIT 1)
                    )
               FROM bot_chats b
              WHERE b.status = 'active'
                AND b.chat_type IN ('group', 'supergroup')
                AND b.changelog_enabled = 1
                AND (b.last_announced_version IS NULL OR b.last_announced_version != ?1)
              ORDER BY b.last_activity_ms DESC",
        )
        .bind(current_version)
        .fetch_all(&self.reader)
        .await?;
        Ok(rows)
    }

    async fn mark_chat_left(&self, chat_id: i64) -> Result<()> {
        let now = utc_now_iso();
        let now_ms = Utc::now().timestamp_millis();
        let mut tx = self.writer.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("UPDATE bot_chats SET status = 'left', left_at_ms = ?2 WHERE chat_id = ?1")
            .bind(chat_id)
            .bind(now_ms)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE action_windows
                SET status = 'closed',
                    window_json = CASE
                        WHEN json_valid(window_json) = 1
                            THEN json_set(window_json, '$.status', 'closed', '$.version', version + 1)
                        ELSE window_json
                    END,
                    version = version + 1,
                    updated_at = ?2
              WHERE status IN ('open', 'closing')
                AND campaign_id IN (SELECT id FROM campaigns WHERE telegram_chat_id = ?1)",
        )
        .bind(chat_id)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM pending_deliveries WHERE chat_id = ?1 AND status = 'pending'")
            .bind(chat_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn mark_chat_changelog_announced(&self, chat_id: i64, version: &str) -> Result<()> {
        sqlx::query(
            "UPDATE bot_chats
                SET last_announced_version = ?2
              WHERE chat_id = ?1",
        )
        .bind(chat_id)
        .bind(version)
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    async fn enqueue_pending_delivery(&self, delivery: &PendingDelivery) -> Result<()> {
        sqlx::query(
            "INSERT INTO pending_deliveries
                (id, campaign_id, chat_id, thread_id, payload_json, attempts, next_attempt_at_ms, created_at, status, sent_parts)
             VALUES (
                ?1,
                ?2,
                COALESCE((SELECT telegram_chat_id FROM campaigns WHERE id = ?2), ?3),
                COALESCE((SELECT telegram_thread_id FROM campaigns WHERE id = ?2), ?4),
                ?5, ?6, ?7, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), 'pending', ?8
             )
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(&delivery.id)
        .bind(&delivery.campaign_id.0)
        .bind(delivery.chat_id)
        .bind(delivery.thread_id)
        .bind(serde_json::to_string(&delivery.payload_json)?)
        .bind(i64::from(delivery.attempts))
        .bind(to_i64(delivery.next_attempt_at_ms)?)
        .bind(i64::from(delivery.sent_parts))
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    async fn list_due_deliveries(
        &self,
        now_ms: u64,
        max_attempts: u32,
        limit: i64,
    ) -> Result<Vec<PendingDelivery>> {
        let rows = sqlx::query_as::<_, PendingDeliveryRow>(
            "SELECT pd.id, pd.campaign_id, pd.chat_id, pd.thread_id, pd.payload_json, pd.attempts, pd.next_attempt_at_ms, pd.sent_parts
               FROM pending_deliveries pd
               LEFT JOIN bot_chats bc ON bc.chat_id = pd.chat_id
              WHERE pd.status = 'pending'
                AND pd.next_attempt_at_ms <= ?1
                AND pd.attempts < ?2
                AND COALESCE(bc.status, 'active') = 'active'
              ORDER BY pd.next_attempt_at_ms ASC
              LIMIT ?3",
        )
        .bind(to_i64(now_ms)?)
        .bind(i64::from(max_attempts))
        .bind(limit.clamp(0, 500))
        .fetch_all(&self.reader)
        .await?;
        rows.into_iter()
            .map(PendingDeliveryRow::into_domain)
            .collect()
    }

    async fn claim_due_deliveries(
        &self,
        now_ms: u64,
        lease_ms: u64,
        max_attempts: u32,
        limit: i64,
    ) -> Result<Vec<PendingDelivery>> {
        let lease_until = to_i64(now_ms.saturating_add(lease_ms))?;
        let mut tx = self.writer.begin_with("BEGIN IMMEDIATE").await?;
        let rows = sqlx::query_as::<_, PendingDeliveryRow>(
            "SELECT pd.id, pd.campaign_id, pd.chat_id, pd.thread_id, pd.payload_json, pd.attempts, pd.next_attempt_at_ms, pd.sent_parts
               FROM pending_deliveries pd
               LEFT JOIN bot_chats bc ON bc.chat_id = pd.chat_id
              WHERE pd.status = 'pending'
                AND pd.next_attempt_at_ms <= ?1
                AND pd.attempts < ?2
                AND COALESCE(bc.status, 'active') = 'active'
              ORDER BY pd.next_attempt_at_ms ASC
              LIMIT ?3",
        )
        .bind(to_i64(now_ms)?)
        .bind(i64::from(max_attempts))
        .bind(limit.clamp(0, 500))
        .fetch_all(&mut *tx)
        .await?;
        for row in &rows {
            sqlx::query(
                "UPDATE pending_deliveries
                    SET next_attempt_at_ms = ?2
                  WHERE id = ?1 AND status = 'pending'",
            )
            .bind(&row.id)
            .bind(lease_until)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        rows.into_iter()
            .map(PendingDeliveryRow::into_domain)
            .collect()
    }

    async fn mark_delivery_progress(&self, id: &str, sent_parts: u32) -> Result<()> {
        sqlx::query(
            "UPDATE pending_deliveries
                SET sent_parts = MAX(sent_parts, ?2)
              WHERE id = ?1 AND status = 'pending'",
        )
        .bind(id)
        .bind(i64::from(sent_parts))
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    async fn mark_delivery_succeeded(&self, id: &str, now_ms: u64) -> Result<bool> {
        let res = sqlx::query(
            "UPDATE pending_deliveries
                SET status = 'delivered',
                    delivered_at_ms = ?2
              WHERE id = ?1 AND status = 'pending'",
        )
        .bind(id)
        .bind(to_i64(now_ms)?)
        .execute(&self.writer)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    async fn mark_first_delivery_part(&self, id: &str) -> Result<bool> {
        let updated = sqlx::query(
            "UPDATE pending_deliveries SET sent_parts = 1
              WHERE id = ?1 AND status = 'pending' AND sent_parts = 0",
        )
        .bind(id)
        .execute(&self.writer)
        .await?;
        Ok(updated.rows_affected() == 1)
    }

    async fn mark_delivery_failed(&self, id: &str, next_attempt_at_ms: u64) -> Result<()> {
        sqlx::query(
            "UPDATE pending_deliveries
                SET attempts = attempts + 1, next_attempt_at_ms = ?2
              WHERE id = ?1 AND status = 'pending'",
        )
        .bind(id)
        .bind(to_i64(next_attempt_at_ms)?)
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    async fn mark_delivery_dead(&self, id: &str) -> Result<()> {
        sqlx::query(
            "UPDATE pending_deliveries SET status = 'dead' WHERE id = ?1 AND status = 'pending'",
        )
        .bind(id)
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    async fn prune_delivered_outbox(&self, older_than_ms: u64) -> Result<u64> {
        let res = sqlx::query(
            "DELETE FROM pending_deliveries
              WHERE status = 'delivered'
                AND delivered_at_ms IS NOT NULL
                AND delivered_at_ms <= ?1",
        )
        .bind(to_i64(older_than_ms)?)
        .execute(&self.writer)
        .await?;
        Ok(res.rows_affected())
    }

    async fn save_campaign_scenario(
        &self,
        campaign_id: &CampaignId,
        scenario: &dnd_domain::scenario::ScenarioGraph,
    ) -> Result<()> {
        let json = serde_json::to_string(scenario)?;
        sqlx::query(
            "INSERT INTO campaign_scenarios (campaign_id, scenario_id, version, scenario_json, created_at)
             VALUES (?1, ?2, ?3, ?4, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
             ON CONFLICT(campaign_id) DO UPDATE SET
                scenario_id = excluded.scenario_id,
                version = excluded.version,
                scenario_json = excluded.scenario_json",
        )
        .bind(&campaign_id.0)
        .bind(&scenario.id)
        .bind(i64::from(scenario.version))
        .bind(json)
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    async fn get_campaign_scenario(
        &self,
        campaign_id: &CampaignId,
    ) -> Result<Option<dnd_domain::scenario::ScenarioGraph>> {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT scenario_json FROM campaign_scenarios WHERE campaign_id = ?1")
                .bind(&campaign_id.0)
                .fetch_optional(&self.reader)
                .await?;
        match row {
            Some((json,)) => Ok(Some(serde_json::from_str(&json)?)),
            None => Ok(None),
        }
    }

    async fn list_recent_chat_scenarios(
        &self,
        chat_id: i64,
        limit: i64,
    ) -> Result<Vec<dnd_domain::scenario::ScenarioGraph>> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT c.id, cs.scenario_json
               FROM campaigns c
               JOIN campaign_scenarios cs ON cs.campaign_id = c.id
              WHERE c.telegram_chat_id = ?1
              ORDER BY c.created_at DESC, c.id DESC
              LIMIT ?2",
        )
        .bind(chat_id)
        .bind(limit.max(0))
        .fetch_all(&self.reader)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for (cid, json) in rows {
            match serde_json::from_str::<dnd_domain::scenario::ScenarioGraph>(&json) {
                Ok(s) => out.push(s),
                Err(err) => {
                    tracing::error!(
                        campaign_id = %cid,
                        error = %err,
                        "skipping corrupt campaign_scenario row"
                    );
                }
            }
        }
        Ok(out)
    }

    async fn record_llm_usage(&self, rec: &crate::LlmUsageRecord) -> Result<()> {
        sqlx::query(
            "INSERT INTO llm_usage_daily
                (chat_id, day_utc, model, stage, calls, errors, input_tokens, output_tokens,
                 cached_tokens, reasoning_tokens, est_cost_micros)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT (chat_id, day_utc, model, stage) DO UPDATE SET
                calls = llm_usage_daily.calls + excluded.calls,
                errors = llm_usage_daily.errors + excluded.errors,
                input_tokens = llm_usage_daily.input_tokens + excluded.input_tokens,
                output_tokens = llm_usage_daily.output_tokens + excluded.output_tokens,
                cached_tokens = llm_usage_daily.cached_tokens + excluded.cached_tokens,
                reasoning_tokens = llm_usage_daily.reasoning_tokens + excluded.reasoning_tokens,
                est_cost_micros = llm_usage_daily.est_cost_micros + excluded.est_cost_micros",
        )
        .bind(rec.chat_id)
        .bind(&rec.day_utc)
        .bind(&rec.model)
        .bind(&rec.stage)
        .bind(rec.calls)
        .bind(rec.errors)
        .bind(rec.input_tokens)
        .bind(rec.output_tokens)
        .bind(rec.cached_tokens)
        .bind(rec.reasoning_tokens)
        .bind(rec.est_cost_micros)
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    async fn get_llm_usage_summary(&self, days: i64) -> Result<Vec<LlmUsageRecord>> {
        let cutoff = (Utc::now() - chrono::Duration::days(days.max(1)))
            .format("%Y-%m-%d")
            .to_string();
        let rows = sqlx::query_as::<_, LlmUsageRow>(
            "SELECT u.chat_id, bc.title AS chat_title, u.day_utc, u.model, u.stage, u.calls, u.errors,
                    u.input_tokens, u.output_tokens, u.cached_tokens, u.reasoning_tokens, u.est_cost_micros,
                    COALESCE(bc.is_test, 0) AS is_test
               FROM llm_usage_daily u
               LEFT JOIN bot_chats bc ON bc.chat_id = u.chat_id
              WHERE u.day_utc >= ?1
              ORDER BY u.day_utc DESC, u.est_cost_micros DESC
              LIMIT 200",
        )
        .bind(&cutoff)
        .fetch_all(&self.reader)
        .await?;
        Ok(rows.into_iter().map(LlmUsageRow::into_domain).collect())
    }

    async fn get_campaign_projection(
        &self,
        campaign_id: &CampaignId,
    ) -> Result<Option<CampaignProjection>> {
        let raw: Option<String> = sqlx::query_scalar(
            "SELECT state_json FROM campaign_projections WHERE campaign_id = ?1",
        )
        .bind(&campaign_id.0)
        .fetch_optional(&self.reader)
        .await?;
        raw.map(|s| serde_json::from_str(&s).map_err(StorageError::from))
            .transpose()
    }

    async fn upsert_campaign_projection(
        &self,
        campaign_id: &CampaignId,
        projection: &CampaignProjection,
        updated_at_ms: u64,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO campaign_projections (campaign_id, state_json, updated_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(campaign_id) DO UPDATE SET
                state_json = excluded.state_json,
                updated_at_ms = excluded.updated_at_ms",
        )
        .bind(&campaign_id.0)
        .bind(serde_json::to_string(projection)?)
        .bind(to_i64(updated_at_ms)?)
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    async fn save_party_secret(&self, secret: &PartySecret) -> Result<()> {
        sqlx::query(
            "INSERT INTO party_secrets
                (id, campaign_id, recipient_user_id, title, body, revealed_to_party, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET
                title = excluded.title,
                body = excluded.body,
                revealed_to_party = excluded.revealed_to_party",
        )
        .bind(&secret.id)
        .bind(&secret.campaign_id.0)
        .bind(secret.recipient_user_id.0)
        .bind(&secret.title)
        .bind(&secret.body)
        .bind(i64::from(secret.revealed_to_party))
        .bind(to_i64(secret.created_at_ms)?)
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    async fn get_party_secret(&self, id: &str) -> Result<Option<PartySecret>> {
        #[derive(sqlx::FromRow)]
        struct SecretRow {
            id: String,
            campaign_id: String,
            recipient_user_id: i64,
            title: String,
            body: String,
            revealed_to_party: i64,
            created_at_ms: i64,
        }
        let row = sqlx::query_as::<_, SecretRow>(
            "SELECT id, campaign_id, recipient_user_id, title, body, revealed_to_party, created_at_ms
               FROM party_secrets
              WHERE id = ?1",
        )
        .bind(id)
        .fetch_optional(&self.reader)
        .await?;
        Ok(row.map(|r| PartySecret {
            id: r.id,
            campaign_id: CampaignId(r.campaign_id),
            recipient_user_id: UserId(r.recipient_user_id),
            title: r.title,
            body: r.body,
            revealed_to_party: r.revealed_to_party != 0,
            created_at_ms: to_u64(r.created_at_ms).unwrap_or(0),
        }))
    }

    async fn list_party_secrets(&self, campaign_id: &CampaignId) -> Result<Vec<PartySecret>> {
        #[derive(sqlx::FromRow)]
        struct SecretRow {
            id: String,
            campaign_id: String,
            recipient_user_id: i64,
            title: String,
            body: String,
            revealed_to_party: i64,
            created_at_ms: i64,
        }
        let rows = sqlx::query_as::<_, SecretRow>(
            "SELECT id, campaign_id, recipient_user_id, title, body, revealed_to_party, created_at_ms
               FROM party_secrets
              WHERE campaign_id = ?1
              ORDER BY created_at_ms ASC",
        )
        .bind(&campaign_id.0)
        .fetch_all(&self.reader)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| PartySecret {
                id: r.id,
                campaign_id: CampaignId(r.campaign_id),
                recipient_user_id: UserId(r.recipient_user_id),
                title: r.title,
                body: r.body,
                revealed_to_party: r.revealed_to_party != 0,
                created_at_ms: to_u64(r.created_at_ms).unwrap_or(0),
            })
            .collect())
    }

    async fn mark_party_secret_revealed(&self, id: &str) -> Result<()> {
        sqlx::query("UPDATE party_secrets SET revealed_to_party = 1 WHERE id = ?1")
            .bind(id)
            .execute(&self.writer)
            .await?;
        Ok(())
    }

    async fn set_chat_tags_enabled(&self, chat_id: i64, enabled: bool) -> Result<()> {
        let flag = i64::from(enabled);
        let now = to_i64(u64::try_from(Utc::now().timestamp_millis()).unwrap_or(0))?;
        sqlx::query(
            "INSERT INTO bot_chats (chat_id, chat_type, status, added_at_ms, last_activity_ms, tags_enabled, changelog_enabled)
             VALUES (?1, 'unknown', 'active', ?2, ?2, ?3, 0)
             ON CONFLICT(chat_id) DO UPDATE SET tags_enabled = excluded.tags_enabled",
        )
        .bind(chat_id)
        .bind(now)
        .bind(flag)
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    async fn set_chat_illustrations_enabled(
        &self,
        chat_id: i64,
        enabled: Option<bool>,
    ) -> Result<()> {
        let flag = enabled.map(i64::from);
        let now = to_i64(u64::try_from(Utc::now().timestamp_millis()).unwrap_or(0))?;
        sqlx::query(
            "INSERT INTO bot_chats (chat_id, chat_type, status, added_at_ms, last_activity_ms, illustrations_enabled, changelog_enabled)
             VALUES (?1, 'unknown', 'active', ?2, ?2, ?3, 0)
             ON CONFLICT(chat_id) DO UPDATE SET illustrations_enabled = excluded.illustrations_enabled",
        )
        .bind(chat_id)
        .bind(now)
        .bind(flag)
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    async fn set_chat_is_test(&self, chat_id: i64, is_test: bool) -> Result<()> {
        sqlx::query("UPDATE bot_chats SET is_test = ?2 WHERE chat_id = ?1")
            .bind(chat_id)
            .bind(i64::from(is_test))
            .execute(&self.writer)
            .await?;
        Ok(())
    }

    async fn clear_all_test_chats(&self) -> Result<()> {
        sqlx::query("UPDATE bot_chats SET is_test = 0 WHERE is_test != 0")
            .execute(&self.writer)
            .await?;
        Ok(())
    }

    async fn try_claim_campaign_illustration(
        &self,
        campaign_id: &CampaignId,
        slot_key: &str,
        cover_key: &str,
        max_per_campaign: u32,
        now_ms: u64,
    ) -> Result<crate::IllustrationClaim> {
        let now = to_i64(now_ms)?;
        let mut tx = self.writer.begin().await?;
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM campaign_illustrations WHERE campaign_id = ?1 AND slot_key = ?2)",
        )
        .bind(&campaign_id.0)
        .bind(slot_key)
        .fetch_one(&mut *tx)
        .await?;
        if exists {
            tx.commit().await?;
            return Ok(crate::IllustrationClaim::AlreadyClaimed);
        }
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM campaign_illustrations WHERE campaign_id = ?1",
        )
        .bind(&campaign_id.0)
        .fetch_one(&mut *tx)
        .await?;
        if count >= i64::from(max_per_campaign) {
            tx.commit().await?;
            return Ok(crate::IllustrationClaim::CapReached);
        }
        sqlx::query(
            "INSERT INTO campaign_illustrations (campaign_id, slot_key, cover_key, created_at_ms)
             VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(&campaign_id.0)
        .bind(slot_key)
        .bind(cover_key)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(crate::IllustrationClaim::Inserted)
    }

    async fn release_campaign_illustration(
        &self,
        campaign_id: &CampaignId,
        slot_key: &str,
    ) -> Result<()> {
        sqlx::query("DELETE FROM campaign_illustrations WHERE campaign_id = ?1 AND slot_key = ?2")
            .bind(&campaign_id.0)
            .bind(slot_key)
            .execute(&self.writer)
            .await?;
        Ok(())
    }

    async fn count_campaign_illustrations(&self, campaign_id: &CampaignId) -> Result<u32> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM campaign_illustrations WHERE campaign_id = ?1",
        )
        .bind(&campaign_id.0)
        .fetch_one(&self.reader)
        .await?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    async fn upsert_chat_member_tag(&self, rec: &ChatMemberTagRecord) -> Result<()> {
        sqlx::query(
            "INSERT INTO chat_member_tags (chat_id, user_id, original_tag, active_role_tag, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(chat_id, user_id) DO UPDATE SET
                active_role_tag = excluded.active_role_tag,
                updated_at_ms = excluded.updated_at_ms",
        )
        .bind(rec.chat_id)
        .bind(rec.user_id)
        .bind(&rec.original_tag)
        .bind(&rec.active_role_tag)
        .bind(to_i64(rec.updated_at_ms)?)
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    async fn list_chat_member_tags(&self, chat_id: i64) -> Result<Vec<ChatMemberTagRecord>> {
        #[derive(sqlx::FromRow)]
        struct TagRow {
            chat_id: i64,
            user_id: i64,
            original_tag: Option<String>,
            active_role_tag: Option<String>,
            updated_at_ms: i64,
        }
        let rows = sqlx::query_as::<_, TagRow>(
            "SELECT chat_id, user_id, original_tag, active_role_tag, updated_at_ms
               FROM chat_member_tags
              WHERE chat_id = ?1",
        )
        .bind(chat_id)
        .fetch_all(&self.reader)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| ChatMemberTagRecord {
                chat_id: r.chat_id,
                user_id: r.user_id,
                original_tag: r.original_tag,
                active_role_tag: r.active_role_tag,
                updated_at_ms: to_u64(r.updated_at_ms).unwrap_or(0),
            })
            .collect())
    }

    async fn delete_chat_member_tag(&self, chat_id: i64, user_id: i64) -> Result<()> {
        sqlx::query("DELETE FROM chat_member_tags WHERE chat_id = ?1 AND user_id = ?2")
            .bind(chat_id)
            .bind(user_id)
            .execute(&self.writer)
            .await?;
        Ok(())
    }

    async fn record_star_payment_idempotent(&self, payment: &StarPaymentRecord) -> Result<bool> {
        let mut tx = self.writer.begin_with("BEGIN IMMEDIATE").await?;
        let res = sqlx::query(
            "INSERT OR IGNORE INTO star_payments
                (telegram_payment_charge_id, user_id, chat_id, product_kind, amount_xtr, payload, refunded, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )
        .bind(&payment.telegram_payment_charge_id)
        .bind(payment.user_id)
        .bind(payment.chat_id)
        .bind(&payment.product_kind)
        .bind(payment.amount_xtr)
        .bind(&payment.payload)
        .bind(i64::from(payment.refunded))
        .bind(to_i64(payment.created_at_ms)?)
        .execute(&mut *tx)
        .await?;
        if res.rows_affected() == 0 {
            tx.commit().await?;
            return Ok(false);
        }
        let (evening_delta, saga_delta) = match payment.product_kind.as_str() {
            "evening_1" => (1_i32, 0_i32),
            "evening_5" => (5_i32, 0_i32),
            "saga_1" => (0_i32, 1_i32),
            _ => (0_i32, 0_i32),
        };
        if evening_delta > 0 || saga_delta > 0 {
            sqlx::query(
                "INSERT INTO chat_entitlements (chat_id, evening_credits, saga_credits, patron_until_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, NULL, ?4)
                 ON CONFLICT(chat_id) DO UPDATE SET
                    evening_credits = chat_entitlements.evening_credits + excluded.evening_credits,
                    saga_credits = chat_entitlements.saga_credits + excluded.saga_credits,
                    updated_at_ms = excluded.updated_at_ms",
            )
            .bind(payment.chat_id)
            .bind(evening_delta)
            .bind(saga_delta)
            .bind(to_i64(payment.created_at_ms)?)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    async fn mark_star_payment_refunded(&self, charge_id: &str) -> Result<()> {
        sqlx::query("UPDATE star_payments SET refunded = 1 WHERE telegram_payment_charge_id = ?1")
            .bind(charge_id)
            .execute(&self.writer)
            .await?;
        Ok(())
    }

    async fn get_chat_entitlements(&self, chat_id: i64) -> Result<ChatEntitlements> {
        #[derive(sqlx::FromRow)]
        struct EntRow {
            chat_id: i64,
            evening_credits: i32,
            saga_credits: i32,
            patron_until_ms: Option<i64>,
            updated_at_ms: i64,
        }
        let row = sqlx::query_as::<_, EntRow>(
            "SELECT chat_id, evening_credits, saga_credits, patron_until_ms, updated_at_ms
               FROM chat_entitlements
              WHERE chat_id = ?1",
        )
        .bind(chat_id)
        .fetch_optional(&self.reader)
        .await?;
        Ok(match row {
            Some(r) => ChatEntitlements {
                chat_id: r.chat_id,
                evening_credits: r.evening_credits,
                saga_credits: r.saga_credits,
                patron_until_ms: r.patron_until_ms.and_then(|v| to_u64(v).ok()),
                updated_at_ms: to_u64(r.updated_at_ms).unwrap_or(0),
            },
            None => ChatEntitlements {
                chat_id,
                ..ChatEntitlements::default()
            },
        })
    }

    async fn consume_chat_credit(&self, chat_id: i64, mode: CampaignMode) -> Result<bool> {
        let now = to_i64(u64::try_from(Utc::now().timestamp_millis()).unwrap_or(0))?;
        let query = match mode {
            CampaignMode::Oneshot => return Ok(true),
            CampaignMode::Evening => {
                "UPDATE chat_entitlements
                    SET evening_credits = evening_credits - 1, updated_at_ms = ?2
                  WHERE chat_id = ?1 AND evening_credits > 0"
            }
            CampaignMode::Saga => {
                "UPDATE chat_entitlements
                    SET saga_credits = saga_credits - 1, updated_at_ms = ?2
                  WHERE chat_id = ?1 AND saga_credits > 0"
            }
        };
        let res = sqlx::query(query)
            .bind(chat_id)
            .bind(now)
            .execute(&self.writer)
            .await?;
        Ok(res.rows_affected() == 1)
    }

    async fn count_chat_generated_oneshots_since(
        &self,
        chat_id: i64,
        since_ms: u64,
    ) -> Result<i64> {
        let cutoff = chrono::DateTime::<Utc>::from_timestamp_millis(to_i64(since_ms)?)
            .map_or_else(utc_now_iso, |dt| {
                dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
            });
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)
               FROM campaign_scenarios cs
               JOIN campaigns c ON c.id = cs.campaign_id
              WHERE c.telegram_chat_id = ?1
                AND cs.scenario_id LIKE 'gen-%'
                AND cs.created_at >= ?2",
        )
        .bind(chat_id)
        .bind(&cutoff)
        .fetch_one(&self.reader)
        .await?;
        Ok(count)
    }

    async fn upsert_chat_byok(&self, rec: &ChatByokRecord) -> Result<()> {
        sqlx::query(
            "INSERT INTO chat_byok_keys
                (chat_id, aad_chat_id, owner_user_id, base_url, model_dm, model_router, encrypted_api_key, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(chat_id) DO UPDATE SET
                aad_chat_id = excluded.aad_chat_id,
                owner_user_id = excluded.owner_user_id,
                base_url = excluded.base_url,
                model_dm = excluded.model_dm,
                model_router = excluded.model_router,
                encrypted_api_key = excluded.encrypted_api_key,
                updated_at_ms = excluded.updated_at_ms",
        )
        .bind(rec.chat_id)
        .bind(rec.aad_chat_id)
        .bind(rec.owner_user_id)
        .bind(&rec.base_url)
        .bind(&rec.model_dm)
        .bind(&rec.model_router)
        .bind(&rec.encrypted_api_key)
        .bind(to_i64(rec.updated_at_ms)?)
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    async fn get_chat_byok(&self, chat_id: i64) -> Result<Option<ChatByokRecord>> {
        #[derive(sqlx::FromRow)]
        struct ByokRow {
            chat_id: i64,
            aad_chat_id: i64,
            owner_user_id: i64,
            base_url: String,
            model_dm: String,
            model_router: Option<String>,
            encrypted_api_key: String,
            updated_at_ms: i64,
        }
        let row = sqlx::query_as::<_, ByokRow>(
            "SELECT chat_id, aad_chat_id, owner_user_id, base_url, model_dm, model_router, encrypted_api_key, updated_at_ms
               FROM chat_byok_keys
              WHERE chat_id = ?1",
        )
        .bind(chat_id)
        .fetch_optional(&self.reader)
        .await?;
        Ok(row.map(|r| ChatByokRecord {
            chat_id: r.chat_id,
            aad_chat_id: r.aad_chat_id,
            owner_user_id: r.owner_user_id,
            base_url: r.base_url,
            model_dm: r.model_dm,
            model_router: r.model_router,
            encrypted_api_key: r.encrypted_api_key,
            updated_at_ms: to_u64(r.updated_at_ms).unwrap_or(0),
        }))
    }

    async fn delete_chat_byok(&self, chat_id: i64) -> Result<()> {
        sqlx::query("DELETE FROM chat_byok_keys WHERE chat_id = ?1")
            .bind(chat_id)
            .execute(&self.writer)
            .await?;
        Ok(())
    }

    async fn set_chat_short_delivery(&self, chat_id: i64, enabled: bool) -> Result<()> {
        let flag = i64::from(enabled);
        let now = to_i64(u64::try_from(Utc::now().timestamp_millis()).unwrap_or(0))?;
        sqlx::query(
            "INSERT INTO bot_chats (chat_id, chat_type, status, added_at_ms, last_activity_ms, short_delivery_enabled, changelog_enabled)
             VALUES (?1, 'unknown', 'active', ?2, ?2, ?3, 0)
             ON CONFLICT(chat_id) DO UPDATE SET short_delivery_enabled = excluded.short_delivery_enabled",
        )
        .bind(chat_id)
        .bind(now)
        .bind(flag)
        .execute(&self.writer)
        .await?;
        Ok(())
    }

    async fn put_turn_record(&self, record: &crate::PublicTurnRecord) -> Result<()> {
        let res = sqlx::query(
            "INSERT INTO turn_records (id, campaign_id, turn_number, record_json, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET
                turn_number = excluded.turn_number,
                record_json = excluded.record_json,
                created_at_ms = excluded.created_at_ms
             WHERE turn_records.campaign_id = excluded.campaign_id",
        )
        .bind(&record.id)
        .bind(&record.campaign_id.0)
        .bind(to_i32(record.turn_number)?)
        .bind(serde_json::to_string(record)?)
        .bind(to_i64(record.created_at_ms)?)
        .execute(&self.writer)
        .await?;
        if res.rows_affected() == 0 {
            return Err(StorageError::TenantMismatch {
                entity_id: record.id.clone(),
            });
        }
        Ok(())
    }

    async fn get_turn_record(&self, id: &str) -> Result<Option<crate::PublicTurnRecord>> {
        let row: Option<(String, String)> =
            sqlx::query_as("SELECT campaign_id, record_json FROM turn_records WHERE id = ?1")
                .bind(id)
                .fetch_optional(&self.reader)
                .await?;
        match row {
            Some((col_campaign_id, json)) => {
                let rec: crate::PublicTurnRecord =
                    serde_json::from_str(&json).map_err(StorageError::Decode)?;
                if rec.campaign_id.0 != col_campaign_id {
                    return Err(StorageError::TenantMismatch { entity_id: rec.id });
                }
                Ok(Some(rec))
            }
            None => Ok(None),
        }
    }

    async fn list_pending_deferred_events(
        &self,
        campaign_id: &CampaignId,
    ) -> Result<Vec<crate::DeferredEventRecord>> {
        type Row = (
            String,
            String,
            String,
            String,
            String,
            String,
            String,
            i64,
            i64,
            String,
            String,
            i64,
            i64,
        );
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT dedupe_key, campaign_id, source_id, event_kind, effect_key, recipient, reason,
                    created_chapter, expire_on_chapter_change, status, payload_json, created_at_ms, updated_at_ms
               FROM deferred_events
              WHERE campaign_id = ?1 AND status = 'pending'
              ORDER BY created_at_ms ASC, dedupe_key ASC",
        )
        .bind(&campaign_id.0)
        .fetch_all(&self.reader)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for (
            dedupe_key,
            cid,
            source_id,
            event_kind,
            effect_key,
            recipient,
            reason,
            created_chapter,
            expire_on_chapter_change,
            status,
            payload_str,
            created_at_ms,
            updated_at_ms,
        ) in rows
        {
            let payload_json: serde_json::Value =
                serde_json::from_str(&payload_str).map_err(StorageError::Decode)?;
            out.push(crate::DeferredEventRecord {
                dedupe_key,
                campaign_id: CampaignId(cid),
                source_id,
                event_kind,
                effect_key,
                recipient,
                reason,
                created_chapter: u32::try_from(created_chapter)
                    .map_err(|_| StorageError::OutOfRange(i128::from(created_chapter)))?,
                expire_on_chapter_change: expire_on_chapter_change != 0,
                status,
                payload_json,
                created_at_ms: to_u64(created_at_ms)?,
                updated_at_ms: to_u64(updated_at_ms)?,
            });
        }
        Ok(out)
    }

    async fn mark_deferred_event_delivered(
        &self,
        campaign_id: &CampaignId,
        dedupe_key: &str,
        now_ms: u64,
    ) -> Result<bool> {
        let res = sqlx::query(
            "UPDATE deferred_events
                SET status = 'delivered', updated_at_ms = ?3
              WHERE campaign_id = ?1 AND dedupe_key = ?2 AND status = 'pending'",
        )
        .bind(&campaign_id.0)
        .bind(dedupe_key)
        .bind(to_i64(now_ms)?)
        .execute(&self.writer)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    async fn close(&self) -> Result<()> {
        self.close_pools().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use dnd_domain::model::{
        CampaignRole, CampaignSettings, CombatMode, Locale, RulesetKind, TurnTriggerMode,
    };

    fn campaign_fixture(id: &str, chat_id: i64) -> Campaign {
        Campaign {
            id: CampaignId(id.to_owned()),
            telegram_chat_id: chat_id,
            telegram_thread_id: None,
            name: "Пещера драконов".to_owned(),
            settings: CampaignSettings {
                ruleset: RulesetKind::Srd2014,
                combat_mode: CombatMode::TheaterOfTheMind,
                turn_trigger: TurnTriggerMode::Explicit,
                locale: Locale::Ru,
                show_en_terms_hint: true,
                window_preset: dnd_domain::window::WindowPreset::Standard12h,
                campaign_mode: dnd_domain::model::CampaignMode::Oneshot,
                tone: dnd_domain::model::CampaignTone::Classic,
            },
            owner: UserId(42),
            members: BTreeMap::from([
                (UserId(42), CampaignRole::Owner),
                (UserId(7), CampaignRole::Player),
            ]),
            turn: TurnNumber(1),
            version: 1,
            initiative_order: vec![CharacterId("char-hero".to_owned())],
            active_character: Some(CharacterId("char-hero".to_owned())),
        }
    }

    fn character_fixture(campaign: &CampaignId, id: &str, owner: i64) -> CharacterSheet {
        CharacterSheet::new(
            CharacterId(id.to_owned()),
            campaign.clone(),
            UserId(owner),
            "Торин",
            22,
            16,
        )
    }

    async fn memory_storage() -> SqliteStorage {
        let storage = SqliteStorage::new("sqlite::memory:")
            .await
            .expect("connect");
        storage.migrate().await.expect("migrate");
        storage
    }

    #[tokio::test]
    async fn campaign_crud_optimistic_lock_and_chat_migration() {
        let storage = memory_storage().await;
        let campaign = campaign_fixture("camp-1", -1001);

        let saved = storage.upsert_campaign(&campaign).await.unwrap();
        assert_eq!(saved.version, 1);

        let read = storage
            .get_campaign(&campaign.id)
            .await
            .unwrap()
            .expect("campaign");
        assert_eq!(read.name, campaign.name);
        assert_eq!(read.telegram_chat_id, -1001);

        let mut update = read.clone();
        update.name = "Новая пещера".to_owned();
        update.turn = update.turn.increment();
        let saved = storage.upsert_campaign(&update).await.unwrap();
        assert_eq!(saved.version, 2);

        let stale = read.clone();
        let err = storage.upsert_campaign(&stale).await.unwrap_err();
        assert!(matches!(
            err,
            StorageError::VersionConflict {
                stored: 2,
                attempted: 1,
                ..
            }
        ));

        storage.migrate_chat_id(&campaign.id, -2002).await.unwrap();
        assert!(storage.get_campaign_by_chat(-2002).await.unwrap().is_some());
        assert!(
            storage
                .get_campaign_by_chat(campaign.telegram_chat_id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn multiple_campaigns_per_chat_newest_wins_history_preserved() {
        let storage = memory_storage().await;
        let chat_id = -5005_i64;

        let first = campaign_fixture("camp-chat-1", chat_id);
        storage.upsert_campaign(&first).await.unwrap();

        let hero = character_fixture(&first.id, "char-old-hero", 42);
        storage.upsert_character(&hero).await.unwrap();
        storage
            .append_event(
                &GameEvent::SceneChanged {
                    campaign_id: first.id.clone(),
                    scene: "Пещера".to_owned(),
                },
                1_000,
            )
            .await
            .unwrap();

        let second = Campaign {
            id: CampaignId("camp-chat-2".to_owned()),
            name: "Второй ваншот".to_owned(),
            ..campaign_fixture("camp-chat-2", chat_id)
        };
        storage.upsert_campaign(&second).await.unwrap();

        let latest = storage
            .get_campaign_by_chat(chat_id)
            .await
            .unwrap()
            .expect("campaign for chat");
        assert_eq!(latest.id, second.id);
        assert!(storage.get_campaign(&first.id).await.unwrap().is_some());

        assert_eq!(storage.list_characters(&first.id).await.unwrap().len(), 1);
        assert_eq!(
            storage.list_events(&first.id, 0, 10).await.unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn characters_events_and_turn_snapshots() {
        let storage = memory_storage().await;
        let campaign = campaign_fixture("camp-2", 2002);
        storage.upsert_campaign(&campaign).await.unwrap();

        let hero = character_fixture(&campaign.id, "char-hero", 42);
        let rogue = character_fixture(&campaign.id, "char-rogue", 7);

        storage.upsert_character(&hero).await.unwrap();
        storage.upsert_character(&rogue).await.unwrap();

        let mut hero_upd = hero.clone();
        hero_upd.hp_current = 5;
        storage.upsert_character(&hero_upd).await.unwrap();

        // Cross-tenant character hijack must be rejected.
        let other_camp = campaign_fixture("camp-other", 9999);
        storage.upsert_campaign(&other_camp).await.unwrap();
        let mut hijack = hero_upd.clone();
        hijack.campaign_id = other_camp.id.clone();
        assert!(matches!(
            storage.upsert_character(&hijack).await.unwrap_err(),
            StorageError::TenantMismatch { .. }
        ));

        let characters = storage.list_characters(&campaign.id).await.unwrap();
        assert_eq!(characters.len(), 2);

        let scene = GameEvent::SceneChanged {
            campaign_id: campaign.id.clone(),
            scene: "Пещера".to_owned(),
        };
        let seq1 = storage.append_event(&scene, 1_000).await.unwrap();
        assert_eq!(seq1, 1);

        let snap1 = TurnSnapshot {
            campaign_id: campaign.id.clone(),
            turn: TurnNumber(1),
            taken_at_ms: 1_500,
            characters: BTreeMap::from([(CharacterId("char-hero".to_owned()), hero_upd)]),
        };
        storage.save_snapshot(&snap1).await.unwrap();
        let popped = storage
            .pop_latest_snapshot(&campaign.id)
            .await
            .unwrap()
            .expect("snap1");
        assert_eq!(popped.turn, TurnNumber(1));
        assert!(
            storage
                .pop_latest_snapshot(&campaign.id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn lore_fts_search_respects_secret_flag() {
        let storage = memory_storage().await;
        let campaign = campaign_fixture("camp-lore", 3003);
        storage.upsert_campaign(&campaign).await.unwrap();
        let cid = campaign.id.clone();

        storage
            .add_lore(
                &cid,
                "Драконы пещер",
                "Древний красный дракон охраняет золотую пещеру.",
                false,
            )
            .await
            .unwrap();
        storage
            .add_lore(
                &cid,
                "Тропический дракон",
                "Зеленый дракон живет в джунглях и дышит ядом.",
                false,
            )
            .await
            .unwrap();
        storage
            .add_lore(
                &cid,
                "Дракон-тезка",
                "Секретный дракон: это засада мастера.",
                true,
            )
            .await
            .unwrap();

        let public_hits = storage.search_lore(&cid, "дракон", false).await.unwrap();
        assert_eq!(public_hits.len(), 2);
        assert!(public_hits.iter().all(|hit| !hit.is_secret));

        let all_hits = storage.search_lore(&cid, "дракон", true).await.unwrap();
        assert_eq!(all_hits.len(), 3);
        assert!(all_hits.iter().any(|hit| hit.is_secret));

        let body_only = storage.search_lore(&cid, "джунглях", true).await.unwrap();
        assert_eq!(body_only.len(), 1);
        assert_eq!(body_only[0].title, "Тропический дракон");
    }

    #[tokio::test]
    async fn restart_confirmation_requires_the_issuer_and_is_single_use() {
        let storage = memory_storage().await;
        let campaign = campaign_fixture("camp-restart", 4005);
        storage.upsert_campaign(&campaign).await.unwrap();
        let callback = UiCallback {
            token: "restart-test".into(),
            campaign_id: campaign.id,
            user_id: UserId(42),
            action_kind: "replace_oneshot".into(),
            payload: serde_json::json!({}),
            expires_at_ms: 2_000,
        };
        storage.put_ui_callback(&callback).await.unwrap();
        assert!(
            !storage
                .consume_oneshot_confirmation(&callback.token, UserId(7), 1_000)
                .await
                .unwrap()
        );
        assert!(
            !storage
                .consume_oneshot_confirmation(&callback.token, callback.user_id, 2_000)
                .await
                .unwrap()
        );
        assert!(
            storage
                .consume_oneshot_confirmation(&callback.token, callback.user_id, 1_000)
                .await
                .unwrap()
        );
        assert!(
            !storage
                .consume_oneshot_confirmation(&callback.token, callback.user_id, 1_001)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn current_scene_survives_reopening_the_database() {
        use dnd_domain::window::{WindowId, WindowKind, WindowStatus};

        let path = std::env::temp_dir().join(format!("ironscribe-{}.db", uuid::Uuid::new_v4()));
        let path = path.to_str().unwrap();
        let mut storage = SqliteStorage::new(path).await.unwrap();
        storage.migrate().await.unwrap();

        let campaign = campaign_fixture("camp-map", 4100);
        storage.upsert_campaign(&campaign).await.unwrap();
        assert_eq!(
            storage.get_current_scene_id(&campaign.id).await.unwrap(),
            None,
        );

        for (index, scene_id) in ["tavern", "west-arch", "ambush", "negotiation", "finale"]
            .into_iter()
            .enumerate()
        {
            let opens_at_ms = index as u64 * 1_000;
            let mut window = storage
                .upsert_window(&ActionWindow {
                    id: WindowId(format!("map-{index}")),
                    campaign_id: campaign.id.clone(),
                    scene_id: scene_id.to_owned(),
                    kind: WindowKind::Action,
                    status: WindowStatus::Open,
                    opens_at_ms,
                    deadline_ms: opens_at_ms + 1_000,
                    version: 1,
                    scoreboard_message_id: None,
                    slots: BTreeMap::new(),
                    vote: None,
                    closing_started_at_ms: None,
                    resolve_attempts: 0,
                    next_retry_at_ms: None,
                    reminded_before_deadline: false,
                })
                .await
                .unwrap();

            storage.close().await.unwrap();
            storage = SqliteStorage::new(path).await.unwrap();
            assert_eq!(
                storage
                    .get_current_scene_id(&campaign.id)
                    .await
                    .unwrap()
                    .as_deref(),
                Some(scene_id),
            );
            window.status = WindowStatus::Closed;
            storage.upsert_window(&window).await.unwrap();
        }

        storage.close().await.unwrap();
        storage = SqliteStorage::new(path).await.unwrap();
        assert_eq!(
            storage
                .get_current_scene_id(&campaign.id)
                .await
                .unwrap()
                .as_deref(),
            Some("finale"),
        );
        assert!(
            storage
                .get_open_window(&campaign.id)
                .await
                .unwrap()
                .is_none()
        );
        storage.close().await.unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn windows_episode_summaries_and_ui_callbacks() {
        use dnd_domain::memory::{EpistemicEntry, EpistemicStatus};
        use dnd_domain::window::{PlayerSlotState, WindowId, WindowKind, WindowStatus};

        let storage = memory_storage().await;
        let campaign = campaign_fixture("camp-win", 4004);
        storage.upsert_campaign(&campaign).await.unwrap();

        let w1 = ActionWindow {
            id: WindowId("w-1".into()),
            campaign_id: campaign.id.clone(),
            scene_id: "tavern".into(),
            kind: WindowKind::Action,
            status: WindowStatus::Open,
            opens_at_ms: 1_000,
            deadline_ms: 5_000,
            version: 1,
            scoreboard_message_id: None,
            slots: BTreeMap::from([(UserId(42), PlayerSlotState::Pending)]),
            vote: None,
            closing_started_at_ms: None,
            resolve_attempts: 0,
            next_retry_at_ms: None,
            reminded_before_deadline: false,
        };
        let saved = storage.upsert_window(&w1).await.unwrap();
        assert_eq!(saved.version, 1);

        // Second open window for same campaign must fail with WindowAlreadyOpen.
        let mut w2 = w1.clone();
        w2.id = WindowId("w-2".into());
        assert!(matches!(
            storage.upsert_window(&w2).await.unwrap_err(),
            StorageError::WindowAlreadyOpen(_)
        ));

        // Sweeper finds expired open window.
        assert_eq!(
            storage
                .list_expired_open_windows(4_999)
                .await
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            storage
                .list_expired_open_windows(5_000)
                .await
                .unwrap()
                .len(),
            1
        );

        // Close w1 with optimistic lock bump, then open w2 succeeds.
        let mut closing = storage
            .get_open_window(&campaign.id)
            .await
            .unwrap()
            .unwrap();
        closing.status = WindowStatus::Closed;
        let closed = storage.upsert_window(&closing).await.unwrap();
        assert_eq!(closed.version, 2);
        assert!(
            storage
                .get_open_window(&campaign.id)
                .await
                .unwrap()
                .is_none()
        );
        storage.upsert_window(&w2).await.unwrap();

        // Episode summary upsert & fetch.
        let mut summary = EpisodeSummary::new("ep-1", campaign.id.clone(), 1);
        summary.entries.push(EpistemicEntry::new(
            "f-1",
            campaign.id.clone(),
            EpistemicStatus::ObservedFact,
            "Герои вошли в таверну",
            TurnNumber(1),
        ));
        storage.save_episode_summary(&summary).await.unwrap();
        let loaded = storage
            .get_latest_episode_summary(&campaign.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.entries.len(), 1);

        // UI callback TTL & prune.
        let cb = UiCallback {
            token: "tok-abc".into(),
            campaign_id: campaign.id.clone(),
            user_id: UserId(42),
            action_kind: "roll_now".into(),
            payload: serde_json::json!({"window_id": "w-2"}),
            expires_at_ms: 10_000,
        };
        storage.put_ui_callback(&cb).await.unwrap();
        assert!(
            storage
                .get_ui_callback("tok-abc", 9_999)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            storage
                .get_ui_callback("tok-abc", 10_000)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(storage.prune_expired_callbacks(10_000).await.unwrap(), 1);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn bot_chats_registry_and_business_stats() {
        let storage = memory_storage().await;
        storage.ping().await.unwrap();

        let now_ms = 10_000_000_000_u64;
        storage
            .upsert_bot_chat(-1001, "supergroup", Some("Tavern Crew"), "active", now_ms)
            .await
            .unwrap();
        storage
            .upsert_bot_chat(
                -1002,
                "group",
                Some("Old Party"),
                "left",
                now_ms - 10 * 86_400_000,
            )
            .await
            .unwrap();
        storage
            .increment_chat_activity(-1001, 2, 5, 3, now_ms)
            .await
            .unwrap();

        let campaign = campaign_fixture("camp-stats", -1001);
        let saved = storage.upsert_campaign(&campaign).await.unwrap();
        storage
            .set_campaign_thread_id(&saved.id, Some(42))
            .await
            .unwrap();
        // `set_campaign_thread_id` bumps campaign version so stale writers must reload,
        // and even a fresh writer with `telegram_thread_id = None` preserves stored `Some(42)`.
        let mut stale = saved.clone();
        stale.name = "Stale Tavern".to_owned();
        assert!(matches!(
            storage.upsert_campaign(&stale).await.unwrap_err(),
            StorageError::VersionConflict { .. }
        ));
        let mut fresh = storage.get_campaign(&saved.id).await.unwrap().unwrap();
        assert_eq!(fresh.telegram_thread_id, Some(42));
        fresh.name = "Updated Tavern".to_owned();
        fresh.telegram_thread_id = None;
        storage.upsert_campaign(&fresh).await.unwrap();
        assert_eq!(
            storage
                .get_campaign(&saved.id)
                .await
                .unwrap()
                .unwrap()
                .telegram_thread_id,
            Some(42)
        );

        let today_utc = Utc::now().format("%Y-%m-%d").to_string();
        storage
            .record_llm_usage(&LlmUsageRecord {
                chat_id: -1001,
                chat_title: None,
                day_utc: today_utc,
                model: "gemini-flash".into(),
                stage: "dm_resolve".into(),
                calls: 2,
                errors: 0,
                input_tokens: 1000,
                output_tokens: 200,
                cached_tokens: 500,
                reasoning_tokens: 0,
                est_cost_micros: 420,
                is_test: false,
            })
            .await
            .unwrap();
        let stats = storage.get_business_stats(now_ms).await.unwrap();
        assert_eq!(stats.total_chats, 2);
        assert_eq!(stats.active_chats, 1);
        assert_eq!(stats.left_chats, 1);
        assert_eq!(stats.chats_active_24h, 1);
        assert_eq!(stats.chats_active_7d, 1);
        assert_eq!(stats.total_campaigns, 1);
        assert_eq!(stats.total_turns, 2);
        assert_eq!(stats.total_rolls, 5);
        assert_eq!(stats.recent_campaigns.len(), 1);
        assert_eq!(
            stats.recent_campaigns[0].chat_title.as_deref(),
            Some("Tavern Crew")
        );
        assert_eq!(stats.llm_usage_7d.len(), 1);
        assert_eq!(
            stats.llm_usage_7d[0].chat_title.as_deref(),
            Some("Tavern Crew")
        );

        let def_settings = storage.get_chat_settings(-1001).await.unwrap();
        assert_eq!(def_settings.auto_cleanup_secs, 300);
        assert!(!def_settings.changelog_enabled);
        assert_eq!(def_settings.last_announced_version, None);

        // Opt-in only: chats do not receive changelogs until explicitly enabled.
        assert_eq!(
            storage.list_chats_needing_changelog("0.3.0").await.unwrap(),
            Vec::<(i64, Option<i32>)>::new()
        );

        storage
            .set_chat_changelog_enabled(-1001, true)
            .await
            .unwrap();
        let needing = storage.list_chats_needing_changelog("0.3.0").await.unwrap();
        assert_eq!(needing, vec![(-1001, Some(42))]);

        storage
            .mark_chat_changelog_announced(-1001, "0.3.0")
            .await
            .unwrap();
        assert_eq!(
            storage.list_chats_needing_changelog("0.3.0").await.unwrap(),
            Vec::<(i64, Option<i32>)>::new()
        );

        storage.set_chat_cleanup_secs(-1001, 120).await.unwrap();
        storage
            .set_chat_changelog_enabled(-1001, false)
            .await
            .unwrap();
        let updated = storage.get_chat_settings(-1001).await.unwrap();
        assert_eq!(updated.auto_cleanup_secs, 120);
        assert!(!updated.changelog_enabled);
        assert_eq!(updated.last_announced_version.as_deref(), Some("0.3.0"));
        assert_eq!(
            storage.list_chats_needing_changelog("0.4.0").await.unwrap(),
            Vec::<(i64, Option<i32>)>::new()
        );
    }

    #[tokio::test]
    async fn first_card_can_only_be_marked_once_even_on_retry() {
        let storage = memory_storage().await;
        let campaign = campaign_fixture("camp-photo-outbox", 6007);
        storage.upsert_campaign(&campaign).await.unwrap();
        crate::assert_initial_delivery_part_survives_retry(
            &storage,
            &PendingDelivery {
                id: "scene-photo-cas".into(),
                campaign_id: campaign.id.clone(),
                chat_id: 6007,
                thread_id: None,
                payload_json: serde_json::json!({}),
                attempts: 0,
                next_attempt_at_ms: 100,
                sent_parts: 0,
            },
        )
        .await;
    }

    #[tokio::test]
    async fn pending_deliveries_enqueue_retry_and_ack() {
        let storage = memory_storage().await;
        let campaign = campaign_fixture("camp-outbox", 6006);
        storage.upsert_campaign(&campaign).await.unwrap();

        let first = PendingDelivery {
            id: "win-42:msg-1".to_owned(),
            campaign_id: campaign.id.clone(),
            chat_id: 6006,
            thread_id: Some(77),
            payload_json: serde_json::json!({"text": "первое сообщение"}),
            attempts: 0,
            next_attempt_at_ms: 1_000,
            sent_parts: 0,
        };
        let second = PendingDelivery {
            id: "win-42:msg-2".to_owned(),
            campaign_id: campaign.id.clone(),
            chat_id: 6006,
            thread_id: None,
            payload_json: serde_json::json!({"text": "второе сообщение"}),
            attempts: 0,
            next_attempt_at_ms: 500,
            sent_parts: 0,
        };

        // Idempotent enqueue: repeating the same id keeps exactly one row.
        storage.enqueue_pending_delivery(&first).await.unwrap();
        storage.enqueue_pending_delivery(&first).await.unwrap();
        storage.enqueue_pending_delivery(&second).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pending_deliveries")
            .fetch_one(&storage.reader)
            .await
            .unwrap();
        assert_eq!(count, 2);

        // Nothing is due before the earliest deadline.
        assert_eq!(
            storage.list_due_deliveries(499, 5, 10).await.unwrap().len(),
            0
        );

        // Due rows come back ordered by next_attempt_at_ms; limit is honored.
        let due = storage.list_due_deliveries(1_000, 5, 10).await.unwrap();
        assert_eq!(due, vec![second.clone(), first.clone()]);
        assert_eq!(
            storage.list_due_deliveries(1_000, 5, 1).await.unwrap(),
            vec![second.clone()]
        );

        // Failure bumps attempts and reschedules the delivery.
        storage
            .mark_delivery_failed("win-42:msg-1", 2_500)
            .await
            .unwrap();
        assert_eq!(
            storage.list_due_deliveries(2_499, 5, 10).await.unwrap(),
            vec![second]
        );
        let due = storage.list_due_deliveries(2_500, 5, 10).await.unwrap();
        assert_eq!(due.len(), 2);
        assert_eq!(due[1].id, "win-42:msg-1");
        assert_eq!(due[1].attempts, 1);
        assert_eq!(due[1].next_attempt_at_ms, 2_500);

        // max_attempts cutoff filters the exhausted row out.
        let due = storage.list_due_deliveries(2_500, 1, 10).await.unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, "win-42:msg-2");

        // Success ack writes tombstone (re-enqueueing same id is a no-op!).
        assert!(
            storage
                .mark_delivery_succeeded("win-42:msg-1", 3_000)
                .await
                .unwrap()
        );
        assert!(
            !storage
                .mark_delivery_succeeded("win-42:msg-1", 3_001)
                .await
                .unwrap()
        );
        storage.enqueue_pending_delivery(&first).await.unwrap();
        let remaining = storage.list_due_deliveries(5_000, 5, 10).await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, "win-42:msg-2");

        // Atomic claim leases row so a concurrent worker sees nothing due.
        let claimed = storage
            .claim_due_deliveries(5_000, 30_000, 5, 10)
            .await
            .unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(
            storage
                .list_due_deliveries(10_000, 5, 10)
                .await
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            storage
                .list_due_deliveries(35_000, 5, 10)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn corrupted_window_row_does_not_halt_sweeper_and_closing_is_unique() {
        use dnd_domain::window::{WindowId, WindowKind, WindowStatus};

        let storage = memory_storage().await;
        let c1 = campaign_fixture("camp-ok", 7001);
        let c2 = campaign_fixture("camp-bad", 7002);
        storage.upsert_campaign(&c1).await.unwrap();
        storage.upsert_campaign(&c2).await.unwrap();

        let w1 = ActionWindow {
            id: WindowId("w-ok".into()),
            campaign_id: c1.id.clone(),
            scene_id: "tavern".into(),
            kind: WindowKind::Action,
            status: WindowStatus::Closing,
            opens_at_ms: 100,
            deadline_ms: 500,
            version: 1,
            scoreboard_message_id: None,
            slots: BTreeMap::new(),
            vote: None,
            closing_started_at_ms: Some(200),
            resolve_attempts: 0,
            next_retry_at_ms: None,
            reminded_before_deadline: false,
        };
        storage.upsert_window(&w1).await.unwrap();

        // Inserting a second open window while one is `closing` must fail with WindowAlreadyOpen.
        let mut w_dup = w1.clone();
        w_dup.id = WindowId("w-dup".into());
        w_dup.status = WindowStatus::Open;
        assert!(matches!(
            storage.upsert_window(&w_dup).await.unwrap_err(),
            StorageError::WindowAlreadyOpen(_)
        ));

        // Cross-tenant upsert_window on same window id must fail with TenantMismatch.
        let mut hijack = w1.clone();
        hijack.campaign_id = c2.id.clone();
        assert!(matches!(
            storage.upsert_window(&hijack).await.unwrap_err(),
            StorageError::TenantMismatch { .. }
        ));

        // Inject a corrupt window_json row into c2; sweeper must still return c1's window.
        sqlx::query(
            "INSERT INTO action_windows
                (id, campaign_id, scene_id, kind, status, opens_at_ms, deadline_ms, version, window_json, updated_at)
             VALUES ('w-poison', 'camp-bad', 'tavern', 'action', 'open', 100, 400, 1, '{not-json', '2026-01-01T00:00:00.000Z')",
        )
        .execute(&storage.writer)
        .await
        .unwrap();

        let expired = storage.list_expired_open_windows(1_000).await.unwrap();
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].id, w1.id);
    }

    #[tokio::test]
    async fn atomic_commit_turn_resolution_rolls_back_on_campaign_version_conflict() {
        use dnd_domain::window::{WindowId, WindowKind, WindowStatus};

        let storage = memory_storage().await;
        let camp = storage
            .upsert_campaign(&campaign_fixture("camp-atomic", 8001))
            .await
            .unwrap();
        let w1 = storage
            .upsert_window(&ActionWindow {
                id: WindowId("w-a1".into()),
                campaign_id: camp.id.clone(),
                scene_id: "tavern".into(),
                kind: WindowKind::Action,
                status: WindowStatus::Closing,
                opens_at_ms: 100,
                deadline_ms: 500,
                version: 1,
                scoreboard_message_id: None,
                slots: BTreeMap::new(),
                vote: None,
                closing_started_at_ms: Some(400),
                resolve_attempts: 0,
                next_retry_at_ms: None,
                reminded_before_deadline: false,
            })
            .await
            .unwrap();

        // Simulate concurrent /join bumping campaign.version from 1 -> 2.
        let mut joined = camp.clone();
        joined.members.insert(UserId(99), CampaignRole::Player);
        let camp_v2 = storage.upsert_campaign(&joined).await.unwrap();
        assert_eq!(camp_v2.version, 2);

        let w2 = ActionWindow {
            id: WindowId("w-a2".into()),
            campaign_id: camp.id.clone(),
            scene_id: "west-arch".into(),
            kind: WindowKind::Action,
            status: WindowStatus::Open,
            opens_at_ms: 600,
            deadline_ms: 1_600,
            version: 1,
            scoreboard_message_id: None,
            slots: BTreeMap::new(),
            vote: None,
            closing_started_at_ms: None,
            resolve_attempts: 0,
            next_retry_at_ms: None,
            reminded_before_deadline: false,
        };

        // Attempt commit with stale expected_campaign_version = 1 -> must roll back completely!
        let stale_commit = TurnCommit {
            campaign_id: camp.id.clone(),
            expected_campaign_version: 1,
            closed_window: w1.clone(),
            next_window: Some(w2.clone()),
            updated_characters: Vec::new(),
            events: Vec::new(),
            snapshot: None,
            episode_summary: None,
            updated_scenario: None,
            updated_projection: None,
            turn_record: None,
            outbox_delivery: None,
            deferred_events: Vec::new(),
            prune_stale_rest_before_chapter: None,
            advance_turn: true,
        };
        assert!(matches!(
            storage
                .commit_turn_resolution(&stale_commit)
                .await
                .unwrap_err(),
            StorageError::VersionConflict { .. }
        ));
        // w1 must STILL be Closing (NOT bricked to Closed!).
        let still_closing = storage.get_open_window(&camp.id).await.unwrap().unwrap();
        assert_eq!(still_closing.id, w1.id);
        assert_eq!(still_closing.status, WindowStatus::Closing);

        // Retry with fresh campaign version = 2 -> succeeds atomically!
        let fresh_commit = TurnCommit {
            expected_campaign_version: camp_v2.version,
            ..stale_commit
        };
        let res = storage.commit_turn_resolution(&fresh_commit).await.unwrap();
        assert_eq!(res.campaign.turn, TurnNumber(2));
        assert_eq!(res.campaign.version, 3);
        assert_eq!(res.closed_window.status, WindowStatus::Closed);
        assert_eq!(
            storage.get_open_window(&camp.id).await.unwrap().unwrap().id,
            w2.id
        );
    }

    #[tokio::test]
    async fn expired_sweep_picks_up_early_close_retry_before_deadline() {
        use dnd_domain::window::WindowKind;
        let storage = memory_storage().await;
        let camp = storage
            .upsert_campaign(&campaign_fixture("c-retry", -901))
            .await
            .unwrap();
        let w = ActionWindow {
            id: WindowId("w-retry".into()),
            campaign_id: camp.id.clone(),
            scene_id: "s1".into(),
            kind: WindowKind::Action,
            status: WindowStatus::Open,
            opens_at_ms: 1_000,
            deadline_ms: 43_200_000, // 12h away
            version: 1,
            scoreboard_message_id: None,
            slots: BTreeMap::new(),
            vote: None,
            closing_started_at_ms: None,
            resolve_attempts: 1,
            next_retry_at_ms: Some(120_000),
            reminded_before_deadline: false,
        };
        storage.upsert_window(&w).await.unwrap();

        // Not due yet at 60_000ms.
        assert_eq!(
            storage
                .list_expired_open_windows(60_000)
                .await
                .unwrap()
                .len(),
            0
        );
        // Due at 120_000ms even though deadline is 12h away!
        let due = storage.list_expired_open_windows(120_000).await.unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, w.id);
    }

    #[tokio::test]
    async fn extend_window_callbacks_updates_gameplay_tokens() {
        let storage = memory_storage().await;
        let camp = storage
            .upsert_campaign(&campaign_fixture("c-ext", -902))
            .await
            .unwrap();
        for (tok, kind) in [
            ("t-vote", "vote"),
            ("t-join", "join_fighter"),
            ("t-roll", "roll_now"),
            ("t-scene", "scene_menu"),
            ("t-scene-stakes", "scene_stakes"),
            ("t-repl", "replace_oneshot"),
        ] {
            storage
                .put_ui_callback(&UiCallback {
                    token: tok.into(),
                    campaign_id: camp.id.clone(),
                    user_id: UserId(1),
                    action_kind: kind.into(),
                    payload: serde_json::json!({}),
                    expires_at_ms: 1_000,
                })
                .await
                .unwrap();
        }
        let updated = storage
            .extend_window_callbacks(&camp.id, 9_000)
            .await
            .unwrap();
        assert_eq!(updated, 5);
        for token in ["t-scene", "t-scene-stakes"] {
            assert_eq!(
                storage
                    .get_ui_callback(token, 5_000)
                    .await
                    .unwrap()
                    .unwrap()
                    .expires_at_ms,
                9_000
            );
        }
        assert_eq!(
            storage
                .get_ui_callback("t-vote", 5_000)
                .await
                .unwrap()
                .unwrap()
                .expires_at_ms,
            9_000
        );
        assert_eq!(
            storage
                .get_ui_callback("t-join", 5_000)
                .await
                .unwrap()
                .unwrap()
                .expires_at_ms,
            9_000
        );
        // replace_oneshot is intentionally not extended.
        assert!(
            storage
                .get_ui_callback("t-repl", 5_000)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn mark_window_reminded_is_atomic_and_idempotent() {
        use dnd_domain::window::WindowKind;
        let storage = memory_storage().await;
        let camp = storage
            .upsert_campaign(&campaign_fixture("c-rem", -903))
            .await
            .unwrap();
        let w = ActionWindow {
            id: WindowId("w-rem".into()),
            campaign_id: camp.id.clone(),
            scene_id: "s1".into(),
            kind: WindowKind::Action,
            status: WindowStatus::Open,
            opens_at_ms: 0,
            deadline_ms: 43_200_000,
            version: 1,
            scoreboard_message_id: None,
            slots: BTreeMap::new(),
            vote: None,
            closing_started_at_ms: None,
            resolve_attempts: 0,
            next_retry_at_ms: None,
            reminded_before_deadline: false,
        };
        storage.upsert_window(&w).await.unwrap();
        assert!(storage.mark_window_reminded(&camp.id, &w.id).await.unwrap());
        assert!(!storage.mark_window_reminded(&camp.id, &w.id).await.unwrap());
        let fetched = storage.get_open_window(&camp.id).await.unwrap().unwrap();
        assert!(fetched.reminded_before_deadline);
        assert_eq!(fetched.version, 2);
    }

    #[tokio::test]
    async fn commit_turn_resolution_rejects_cross_tenant_character() {
        use dnd_domain::window::WindowKind;
        let storage = memory_storage().await;
        let camp_a = storage
            .upsert_campaign(&campaign_fixture("c-ten-a", -904))
            .await
            .unwrap();
        let camp_b = storage
            .upsert_campaign(&campaign_fixture("c-ten-b", -905))
            .await
            .unwrap();
        let w = storage
            .upsert_window(&ActionWindow {
                id: WindowId("w-ten".into()),
                campaign_id: camp_a.id.clone(),
                scene_id: "s1".into(),
                kind: WindowKind::Action,
                status: WindowStatus::Closing,
                opens_at_ms: 0,
                deadline_ms: 1000,
                version: 1,
                scoreboard_message_id: None,
                slots: BTreeMap::new(),
                vote: None,
                closing_started_at_ms: Some(500),
                resolve_attempts: 1,
                next_retry_at_ms: None,
                reminded_before_deadline: false,
            })
            .await
            .unwrap();
        let foreign_sheet = CharacterSheet::new(
            CharacterId("ch-foreign".into()),
            camp_b.id.clone(),
            UserId(7),
            "Чужак",
            10,
            12,
        );
        let commit = TurnCommit {
            campaign_id: camp_a.id.clone(),
            expected_campaign_version: camp_a.version,
            closed_window: w,
            next_window: None,
            updated_characters: vec![foreign_sheet],
            events: Vec::new(),
            snapshot: None,
            episode_summary: None,
            updated_scenario: None,
            updated_projection: None,
            turn_record: None,
            outbox_delivery: None,
            deferred_events: Vec::new(),
            prune_stale_rest_before_chapter: None,
            advance_turn: true,
        };
        assert!(matches!(
            storage.commit_turn_resolution(&commit).await.unwrap_err(),
            StorageError::TenantMismatch { .. }
        ));
    }

    #[tokio::test]
    async fn migration_0010_deduplicates_legacy_open_plus_closing_and_tolerates_corrupt_json() {
        let storage = SqliteStorage::new("sqlite::memory:").await.unwrap();
        // Run migrations 0001..=0009 manually, then inject legacy dirty rows before running 0010.
        for m in MIGRATOR.iter().filter(|m| m.version < 10) {
            sqlx::raw_sql(m.sql.clone())
                .execute(&storage.writer)
                .await
                .unwrap();
        }
        sqlx::query(
            "INSERT INTO campaigns
                (id, telegram_chat_id, name, settings_json, owner_id, members_json, turn, version, initiative_json, created_at, updated_at)
             VALUES ('c-mig', -999, 'Mig', '{}', 1, '{}', 1, 1, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .execute(&storage.writer)
        .await
        .unwrap();
        // Legacy v0.10.0 permitted one 'open' + one 'closing' row (and malformed JSON in a closed row).
        sqlx::query(
            "INSERT INTO action_windows (id, campaign_id, scene_id, kind, status, deadline_ms, version, window_json, updated_at)
             VALUES
               ('w-open', 'c-mig', 's1', 'action', 'open', 1000, 1, '{\"status\":\"open\",\"version\":1,\"opens_at_ms\":500}', '2026-01-01T00:00:02Z'),
               ('w-closing', 'c-mig', 's1', 'action', 'closing', 900, 1, '{\"status\":\"closing\",\"version\":1,\"opens_at_ms\":400}', '2026-01-01T00:00:01Z'),
               ('w-bad', 'c-mig', 's1', 'action', 'closed', 800, 1, '{corrupt-json', '2026-01-01T00:00:00Z')",
        )
        .execute(&storage.writer)
        .await
        .unwrap();

        let m10 = MIGRATOR.iter().find(|m| m.version == 10).unwrap();
        sqlx::raw_sql(m10.sql.clone())
            .execute(&storage.writer)
            .await
            .expect("migration 0010 must succeed on dirty legacy v0.10.0 DB");

        let open_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM action_windows WHERE campaign_id = 'c-mig' AND status IN ('open', 'closing')",
        )
        .fetch_one(&storage.writer)
        .await
        .unwrap();
        assert_eq!(open_count, 1);
        let kept_id: String = sqlx::query_scalar(
            "SELECT id FROM action_windows WHERE campaign_id = 'c-mig' AND status IN ('open', 'closing')",
        )
        .fetch_one(&storage.writer)
        .await
        .unwrap();
        assert_eq!(kept_id, "w-open");
    }

    #[test]
    fn golden_v010_v011_json_deserializes_cleanly() {
        let old_settings = r#"{
            "ruleset": "srd2024",
            "combat_mode": "theater_of_the_mind",
            "turn_trigger": "explicit",
            "locale": "ru"
        }"#;
        let settings: CampaignSettings = serde_json::from_str(old_settings).unwrap();
        assert_eq!(settings.campaign_mode, CampaignMode::Oneshot);

        let old_sheet = r#"{
            "id": "hero-1",
            "campaign_id": "camp-1",
            "owner": 100,
            "name": "Торин",
            "hp_current": 12,
            "hp_max": 12,
            "temp_hp": 0,
            "ac": 16,
            "level": 1,
            "xp": 0,
            "proficiency_bonus": 2,
            "abilities": {"strength":16,"dexterity":12,"constitution":14,"intelligence":10,"wisdom":12,"charisma":8},
            "skill_proficiencies": ["athletics"],
            "saving_throw_proficiencies": ["str","con"],
            "spell_slots": [],
            "inventory": [{"name":"Меч","quantity":1,"notes":null}],
            "conditions": [],
            "auto_roll": false
        }"#;
        let sheet: CharacterSheet = serde_json::from_str(old_sheet).unwrap();
        assert!(!sheet.inspiration);
        assert_eq!(sheet.perks, Vec::<String>::new());
        assert!(sheet.class_ability_uses.is_empty());

        let old_scenario = r#"{
            "id": "ashen-dawn",
            "title": "Старый ваншот",
            "max_windows": 12,
            "front": {"name":"Часы","current":0,"max":4,"escalation_steps":["a","b","c","d"]},
            "scenes": {
                "s1": {
                    "id": "s1",
                    "title": "Начало",
                    "is_start": true,
                    "is_finale": true,
                    "required": true,
                    "prompt_seed": "seed",
                    "clues": [],
                    "edges": [],
                    "no_vote_world_event": null
                }
            }
        }"#;
        let scenario: dnd_domain::scenario::ScenarioGraph =
            serde_json::from_str(old_scenario).unwrap();
        assert_eq!(scenario.mode, CampaignMode::Oneshot);
        assert_eq!(scenario.total_acts, 1);
        assert_eq!(scenario.current_act, 1);
        assert_eq!(
            scenario.scenes.values().next().unwrap().kind,
            dnd_domain::scenario::SceneKind::Explore
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn v012_projection_secrets_payments_tags_byok_and_migrate_chat() {
        let storage = SqliteStorage::new("sqlite::memory:").await.unwrap();
        storage.migrate().await.unwrap();
        let camp = storage
            .upsert_campaign(&campaign_fixture("c-v12", -1001))
            .await
            .unwrap();

        let proj = CampaignProjection {
            current_scene_id: "ambush".into(),
            current_act: 1,
            short_rests_taken: 1,
            ..CampaignProjection::default()
        };
        storage
            .upsert_campaign_projection(&camp.id, &proj, 1_000)
            .await
            .unwrap();
        let loaded_proj = storage.get_campaign_projection(&camp.id).await.unwrap();
        assert_eq!(loaded_proj, Some(proj));

        let secret = PartySecret {
            id: "sec-1".into(),
            campaign_id: camp.id.clone(),
            recipient_user_id: UserId(7),
            title: "Записка".into(),
            body: "Код 42".into(),
            revealed_to_party: false,
            created_at_ms: 1_000,
        };
        storage.save_party_secret(&secret).await.unwrap();
        assert_eq!(
            storage.get_party_secret("sec-1").await.unwrap(),
            Some(secret)
        );
        storage.mark_party_secret_revealed("sec-1").await.unwrap();
        assert!(
            storage
                .get_party_secret("sec-1")
                .await
                .unwrap()
                .unwrap()
                .revealed_to_party
        );

        let pay = StarPaymentRecord {
            telegram_payment_charge_id: "chg-1".into(),
            user_id: 7,
            chat_id: -1001,
            product_kind: "evening_1".into(),
            amount_xtr: 25,
            payload: "v1:evening_1:-1001:7".into(),
            refunded: false,
            created_at_ms: 2_000,
        };
        assert!(storage.record_star_payment_idempotent(&pay).await.unwrap());
        assert!(!storage.record_star_payment_idempotent(&pay).await.unwrap());
        let ent = storage.get_chat_entitlements(-1001).await.unwrap();
        assert_eq!(ent.evening_credits, 1);

        storage.set_chat_tags_enabled(-1001, true).await.unwrap();
        storage.set_chat_short_delivery(-1001, false).await.unwrap();
        storage
            .upsert_chat_member_tag(&ChatMemberTagRecord {
                chat_id: -1001,
                user_id: 7,
                original_tag: Some("Старый".into()),
                active_role_tag: Some("Воин Торин".into()),
                updated_at_ms: 2_000,
            })
            .await
            .unwrap();
        storage
            .upsert_chat_byok(&ChatByokRecord {
                chat_id: -1001,
                aad_chat_id: -1001,
                owner_user_id: 42,
                base_url: "https://api.openai.com/v1".into(),
                model_dm: "gpt-4o-mini".into(),
                model_router: None,
                encrypted_api_key: "v1:k1:abc".into(),
                updated_at_ms: 2_000,
            })
            .await
            .unwrap();

        storage.migrate_chat(-1001, -100_200).await.unwrap();
        let migrated_settings = storage.get_chat_settings(-100_200).await.unwrap();
        assert!(migrated_settings.tags_enabled);
        assert!(!migrated_settings.short_delivery_enabled);
        assert_eq!(
            storage
                .get_chat_entitlements(-100_200)
                .await
                .unwrap()
                .evening_credits,
            1
        );
        assert!(
            storage
                .consume_chat_credit(-100_200, CampaignMode::Evening)
                .await
                .unwrap()
        );
        assert!(
            !storage
                .consume_chat_credit(-100_200, CampaignMode::Evening)
                .await
                .unwrap()
        );
        assert_eq!(
            storage.list_chat_member_tags(-100_200).await.unwrap().len(),
            1
        );
        assert!(storage.get_chat_byok(-100_200).await.unwrap().is_some());
        assert_eq!(
            storage
                .get_chat_byok(-100_200)
                .await
                .unwrap()
                .unwrap()
                .aad_chat_id,
            -1001
        );
        assert!(
            storage
                .get_chat_entitlements(-100_200)
                .await
                .unwrap()
                .patron_until_ms
                .is_none()
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn v013_short_delivery_and_turn_records_round_trip() {
        let storage = memory_storage().await;
        let camp = storage
            .upsert_campaign(&campaign_fixture("c-v013", -1300))
            .await
            .unwrap();
        let other = storage
            .upsert_campaign(&campaign_fixture("c-v013-other", -1301))
            .await
            .unwrap();
        assert!(
            storage
                .get_chat_settings(-1300)
                .await
                .unwrap()
                .short_delivery_enabled
        );
        storage.set_chat_short_delivery(-1300, false).await.unwrap();
        assert!(
            !storage
                .get_chat_settings(-1300)
                .await
                .unwrap()
                .short_delivery_enabled
        );
        storage.set_chat_short_delivery(-1300, true).await.unwrap();
        assert!(
            storage
                .get_chat_settings(-1300)
                .await
                .unwrap()
                .short_delivery_enabled
        );

        let id = crate::turn_record_id(&WindowId("w-v013-turn-1".into()));
        assert!(id.len() <= 40);
        let long_id = crate::turn_record_id(&WindowId("x".repeat(80)));
        assert_eq!(long_id.len(), 32);

        let rec = crate::PublicTurnRecord {
            id: id.clone(),
            campaign_id: camp.id.clone(),
            turn_number: 1,
            public_narration: "Торин перехватил цепь.".into(),
            next_scene_intro: Some("Впереди мост.".into()),
            roll_summaries: vec!["Торин: 1d20+3 [11] = 14 vs DC 15 (Успех с ценой)".into()],
            state_changes: vec!["Торин -2 HP".into()],
            is_campaign_finished: false,
            created_at_ms: 5_000,
        };
        let w = storage
            .upsert_window(&ActionWindow {
                id: WindowId("w-v013-turn-1".into()),
                campaign_id: camp.id.clone(),
                scene_id: "s1".into(),
                kind: dnd_domain::window::WindowKind::Action,
                status: WindowStatus::Closing,
                opens_at_ms: 1_000,
                deadline_ms: 2_000,
                version: 1,
                scoreboard_message_id: None,
                slots: BTreeMap::new(),
                vote: None,
                closing_started_at_ms: Some(1_500),
                resolve_attempts: 0,
                next_retry_at_ms: None,
                reminded_before_deadline: false,
            })
            .await
            .unwrap();

        // Cross-tenant turn_record must be rejected.
        let bad_commit = TurnCommit {
            campaign_id: other.id.clone(),
            expected_campaign_version: other.version,
            closed_window: ActionWindow {
                campaign_id: other.id.clone(),
                ..w.clone()
            },
            next_window: None,
            updated_characters: Vec::new(),
            events: Vec::new(),
            snapshot: None,
            episode_summary: None,
            updated_scenario: None,
            updated_projection: None,
            turn_record: Some(rec.clone()),
            outbox_delivery: None,
            deferred_events: Vec::new(),
            prune_stale_rest_before_chapter: None,
            advance_turn: true,
        };
        assert!(matches!(
            storage
                .commit_turn_resolution(&bad_commit)
                .await
                .unwrap_err(),
            StorageError::TenantMismatch { .. }
        ));

        let good_commit = TurnCommit {
            campaign_id: camp.id.clone(),
            expected_campaign_version: camp.version,
            closed_window: w,
            next_window: None,
            updated_characters: Vec::new(),
            events: Vec::new(),
            snapshot: None,
            episode_summary: None,
            updated_scenario: None,
            updated_projection: None,
            turn_record: Some(rec.clone()),
            outbox_delivery: None,
            deferred_events: Vec::new(),
            prune_stale_rest_before_chapter: None,
            advance_turn: true,
        };
        storage.commit_turn_resolution(&good_commit).await.unwrap();
        assert_eq!(storage.get_turn_record(&id).await.unwrap(), Some(rec));
        assert!(storage.get_turn_record("missing").await.unwrap().is_none());
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn deferred_events_dedupe_chapter_expiry_and_delivery() {
        use dnd_domain::window::WindowKind;
        let storage = memory_storage().await;
        let camp = storage
            .upsert_campaign(&campaign_fixture("c-def", -955))
            .await
            .unwrap();
        let w1 = storage
            .upsert_window(&ActionWindow {
                id: WindowId("w-def-1".into()),
                campaign_id: camp.id.clone(),
                scene_id: "s1".into(),
                kind: WindowKind::Action,
                status: WindowStatus::Open,
                opens_at_ms: 100,
                deadline_ms: 500,
                version: 1,
                scoreboard_message_id: None,
                slots: std::collections::BTreeMap::new(),
                vote: None,
                closing_started_at_ms: None,
                resolve_attempts: 0,
                next_retry_at_ms: None,
                reminded_before_deadline: false,
            })
            .await
            .unwrap();
        let key_rest =
            crate::deferred_event_dedupe_key(&camp.id, "rest-1", "chapter_rest", "group");
        let key_reward = crate::deferred_event_dedupe_key(&camp.id, "rew-1", "grant_loot", "group");
        let ev_rest = crate::DeferredEventRecord {
            dedupe_key: key_rest.clone(),
            campaign_id: camp.id.clone(),
            source_id: "rest-1".into(),
            event_kind: "rest".into(),
            effect_key: "chapter_rest".into(),
            recipient: "group".into(),
            reason: "deferred_behind_threat".into(),
            created_chapter: 1,
            expire_on_chapter_change: true,
            status: "pending".into(),
            payload_json: serde_json::json!({"fact": "Привал в башне"}),
            created_at_ms: 200,
            updated_at_ms: 200,
        };
        let ev_reward = crate::DeferredEventRecord {
            dedupe_key: key_reward.clone(),
            campaign_id: camp.id.clone(),
            source_id: "rew-1".into(),
            event_kind: "reward".into(),
            effect_key: "grant_loot".into(),
            recipient: "group".into(),
            reason: "deferred_behind_threat".into(),
            created_chapter: 1,
            expire_on_chapter_change: false,
            status: "pending".into(),
            payload_json: serde_json::json!({"fact": "Склад за аркой"}),
            created_at_ms: 201,
            updated_at_ms: 201,
        };
        // Duplicate key inside the same commit must be inserted once (idempotent).
        let commit1 = TurnCommit {
            campaign_id: camp.id.clone(),
            expected_campaign_version: camp.version,
            closed_window: w1,
            next_window: None,
            updated_characters: Vec::new(),
            events: Vec::new(),
            snapshot: None,
            episode_summary: None,
            updated_scenario: None,
            updated_projection: None,
            turn_record: None,
            outbox_delivery: None,
            deferred_events: vec![ev_rest, ev_reward.clone(), ev_reward],
            prune_stale_rest_before_chapter: None,
            advance_turn: true,
        };
        let res1 = storage.commit_turn_resolution(&commit1).await.unwrap();
        let pending = storage
            .list_pending_deferred_events(&camp.id)
            .await
            .unwrap();
        assert_eq!(pending.len(), 2);

        // Advancing to chapter 2 expires stale rest but preserves durable reward.
        let w2 = storage
            .upsert_window(&ActionWindow {
                id: WindowId("w-def-2".into()),
                campaign_id: camp.id.clone(),
                scene_id: "s2".into(),
                kind: WindowKind::Action,
                status: WindowStatus::Open,
                opens_at_ms: 600,
                deadline_ms: 900,
                version: 1,
                scoreboard_message_id: None,
                slots: std::collections::BTreeMap::new(),
                vote: None,
                closing_started_at_ms: None,
                resolve_attempts: 0,
                next_retry_at_ms: None,
                reminded_before_deadline: false,
            })
            .await
            .unwrap();
        let commit2 = TurnCommit {
            campaign_id: camp.id.clone(),
            expected_campaign_version: res1.campaign.version,
            closed_window: w2,
            next_window: None,
            updated_characters: Vec::new(),
            events: Vec::new(),
            snapshot: None,
            episode_summary: None,
            updated_scenario: None,
            updated_projection: None,
            turn_record: None,
            outbox_delivery: None,
            deferred_events: Vec::new(),
            prune_stale_rest_before_chapter: Some(2),
            advance_turn: true,
        };
        storage.commit_turn_resolution(&commit2).await.unwrap();
        let pending_after = storage
            .list_pending_deferred_events(&camp.id)
            .await
            .unwrap();
        assert_eq!(pending_after.len(), 1);
        assert_eq!(pending_after[0].dedupe_key, key_reward);

        assert!(
            storage
                .mark_deferred_event_delivered(&camp.id, &key_reward, 700)
                .await
                .unwrap()
        );
        assert!(
            !storage
                .mark_deferred_event_delivered(&camp.id, &key_reward, 701)
                .await
                .unwrap()
        );
        assert_eq!(
            storage
                .list_pending_deferred_events(&camp.id)
                .await
                .unwrap(),
            Vec::new()
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn illustrations_opt_in_migration_and_durable_cap() {
        use crate::IllustrationClaim;
        let storage = SqliteStorage::new("sqlite::memory:").await.unwrap();
        storage.migrate().await.unwrap();

        let camp = campaign_fixture("camp-art", -10042);
        storage.upsert_campaign(&camp).await.unwrap();

        assert_eq!(
            storage
                .get_chat_settings(-10042)
                .await
                .unwrap()
                .illustrations_enabled,
            None
        );
        storage
            .set_chat_illustrations_enabled(-10042, Some(true))
            .await
            .unwrap();
        assert_eq!(
            storage
                .get_chat_settings(-10042)
                .await
                .unwrap()
                .illustrations_enabled,
            Some(true)
        );
        storage.migrate_chat(-10042, -10043).await.unwrap();
        assert_eq!(
            storage
                .get_chat_settings(-10043)
                .await
                .unwrap()
                .illustrations_enabled,
            Some(true)
        );
        storage
            .set_chat_illustrations_enabled(-10043, Some(false))
            .await
            .unwrap();
        assert_eq!(
            storage
                .get_chat_settings(-10043)
                .await
                .unwrap()
                .illustrations_enabled,
            Some(false)
        );
        storage
            .set_chat_illustrations_enabled(-10043, None)
            .await
            .unwrap();
        assert_eq!(
            storage
                .get_chat_settings(-10043)
                .await
                .unwrap()
                .illustrations_enabled,
            None
        );

        for i in 1..=4u32 {
            let slot = format!("slot-{i}");
            assert_eq!(
                storage
                    .try_claim_campaign_illustration(
                        &camp.id,
                        &slot,
                        "cover-v1",
                        4,
                        1_000 + u64::from(i)
                    )
                    .await
                    .unwrap(),
                IllustrationClaim::Inserted
            );
        }
        assert_eq!(
            storage
                .count_campaign_illustrations(&camp.id)
                .await
                .unwrap(),
            4
        );
        // Redelivery of an already-claimed slot stays idempotent at the cap.
        assert_eq!(
            storage
                .try_claim_campaign_illustration(&camp.id, "slot-2", "cover-v1", 4, 2_000)
                .await
                .unwrap(),
            IllustrationClaim::AlreadyClaimed
        );
        // A 5th distinct slot is rejected.
        assert_eq!(
            storage
                .try_claim_campaign_illustration(&camp.id, "slot-5", "cover-v1", 4, 2_001)
                .await
                .unwrap(),
            IllustrationClaim::CapReached
        );
        // Releasing a failed slot frees budget for the next milestone.
        storage
            .release_campaign_illustration(&camp.id, "slot-4")
            .await
            .unwrap();
        assert_eq!(
            storage
                .count_campaign_illustrations(&camp.id)
                .await
                .unwrap(),
            3
        );
        assert_eq!(
            storage
                .try_claim_campaign_illustration(&camp.id, "slot-5", "cover-v1", 4, 2_002)
                .await
                .unwrap(),
            IllustrationClaim::Inserted
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn v018_is_test_cohort_split_and_migration_0016_hygiene() {
        use dnd_domain::window::{WindowId, WindowKind, WindowStatus};
        let storage = SqliteStorage::new("sqlite::memory:").await.unwrap();
        storage.migrate().await.unwrap();

        let now_ms: u64 = 1_750_000_000_000;
        storage
            .upsert_bot_chat(-100, "supergroup", Some("Organic Active"), "active", now_ms)
            .await
            .unwrap();
        storage
            .upsert_bot_chat(-200, "supergroup", Some("Test Chat"), "active", now_ms)
            .await
            .unwrap();
        storage
            .upsert_bot_chat(-300, "supergroup", Some("Zero Organic"), "active", now_ms)
            .await
            .unwrap();
        storage
            .upsert_bot_chat(-400, "supergroup", Some("Left Chat"), "left", now_ms)
            .await
            .unwrap();

        // Non-existent chat ID must not create a phantom row.
        storage.set_chat_is_test(-99999, true).await.unwrap();
        // Mark test chat and confirm upsert preserves is_test.
        storage.set_chat_is_test(-200, true).await.unwrap();
        storage
            .upsert_bot_chat(-200, "supergroup", Some("Test Chat"), "active", now_ms + 10)
            .await
            .unwrap();

        // Migrating a test chat into an existing non-test chat must keep is_test = true.
        storage
            .upsert_bot_chat(-201, "supergroup", Some("Merged Target"), "active", now_ms)
            .await
            .unwrap();
        storage.migrate_chat(-200, -201).await.unwrap();

        // Create campaigns for organic (-100, turn 5 -> 4 resolved), zero-turn organic (-300, turn 1 -> 0 resolved),
        // test (-201), and left (-400).
        let mut org_camp = campaign_fixture("camp-org", -100);
        org_camp.turn = dnd_domain::model::TurnNumber(5);
        storage.upsert_campaign(&org_camp).await.unwrap();
        let mut fresh_org_camp = campaign_fixture("camp-fresh", -300);
        fresh_org_camp.turn = dnd_domain::model::TurnNumber(1);
        storage.upsert_campaign(&fresh_org_camp).await.unwrap();
        let mut test_camp = campaign_fixture("camp-test", -201);
        test_camp.turn = dnd_domain::model::TurnNumber(7);
        storage.upsert_campaign(&test_camp).await.unwrap();
        let mut left_camp = campaign_fixture("camp-left", -400);
        left_camp.turn = dnd_domain::model::TurnNumber(2);
        storage.upsert_campaign(&left_camp).await.unwrap();

        // Seed an open window on the left chat and undercounted turns_count on -100.
        let left_win = ActionWindow {
            id: WindowId("win-left-zombie".into()),
            campaign_id: left_camp.id.clone(),
            scene_id: "s1".into(),
            kind: WindowKind::Action,
            status: WindowStatus::Open,
            opens_at_ms: now_ms,
            deadline_ms: now_ms + 60_000,
            slots: std::collections::BTreeMap::new(),
            vote: None,
            reminded_before_deadline: false,
            resolve_attempts: 0,
            closing_started_at_ms: None,
            next_retry_at_ms: None,
            scoreboard_message_id: None,
            version: 1,
        };
        storage.upsert_window(&left_win).await.unwrap();
        sqlx::query("UPDATE bot_chats SET turns_count = 0 WHERE chat_id = -100")
            .execute(&storage.writer)
            .await
            .unwrap();

        // Re-run only the idempotent data-repair statements from migration 0016.
        let mig_sql = include_str!("../migrations/sqlite/0016_v018_telemetry_and_hygiene.sql");
        for stmt in mig_sql.split(';').skip(1) {
            let trimmed = stmt.trim();
            if !trimmed.is_empty() {
                sqlx::query(trimmed).execute(&storage.writer).await.unwrap();
            }
        }

        let zombie_status: String =
            sqlx::query_scalar("SELECT status FROM action_windows WHERE id = 'win-left-zombie'")
                .fetch_one(&storage.reader)
                .await
                .unwrap();
        assert_eq!(zombie_status, "closed");
        let zombie_json: String = sqlx::query_scalar(
            "SELECT window_json FROM action_windows WHERE id = 'win-left-zombie'",
        )
        .fetch_one(&storage.reader)
        .await
        .unwrap();
        assert!(zombie_json.contains("\"status\":\"closed\""));

        let stats = storage.get_business_stats(now_ms + 100).await.unwrap();
        assert_eq!(stats.total_chats, 4);
        assert_eq!(stats.active_chats, 3);
        assert_eq!(stats.organic_active_chats, 2);
        assert_eq!(stats.test_active_chats, 1);
        assert_eq!(stats.organic_chats_active_24h, 2);
        assert_eq!(stats.organic_chats_active_7d, 2);
        assert_eq!(stats.organic_chats_zero_turns, 1);
        assert_eq!(stats.total_campaigns, 4);
        assert_eq!(stats.organic_campaigns, 3);
        assert_eq!(stats.total_resolved_turns, 15);
        assert_eq!(stats.organic_resolved_turns, 5);
        assert_eq!(stats.open_windows, 0);
        assert_eq!(
            stats
                .chats
                .iter()
                .find(|c| c.chat_id == -100)
                .unwrap()
                .turns_count,
            4
        );
        assert_eq!(
            stats
                .chats
                .iter()
                .find(|c| c.chat_id == -300)
                .unwrap()
                .turns_count,
            0
        );
        assert!(
            stats
                .chats
                .iter()
                .find(|c| c.chat_id == -201)
                .unwrap()
                .is_test
        );
        assert!(
            stats
                .recent_campaigns
                .iter()
                .find(|c| c.id == "camp-test")
                .unwrap()
                .is_test
        );
    }
}
