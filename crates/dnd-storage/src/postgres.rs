//! PostgreSQL backend: JSONB columns, TIMESTAMPTZ, BIGSERIAL keys,
//! tsvector + GIN full-text search over lore.

use std::collections::BTreeMap;

use async_trait::async_trait;
use dnd_domain::event::{GameEvent, RecordedEvent, TurnSnapshot};
use dnd_domain::memory::EpisodeSummary;
use dnd_domain::model::{
    Campaign, CampaignId, CampaignMode, CampaignProjection, CampaignRole, CampaignSettings,
    CharacterId, CharacterSheet, PartySecret, TurnNumber, UserId,
};
use dnd_domain::window::{ActionWindow, PlayerSlotState, WindowId, WindowStatus};
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::types::Json;

use crate::{
    ChatByokRecord, ChatEntitlements, ChatMemberTagRecord, LlmUsageRecord, LoreHit,
    PendingDelivery, Result, StarPaymentRecord, Storage, StorageError, TurnCommit,
    TurnCommitResult, UiCallback, parse_window_status, strip_nul_json, to_i32, to_i64, to_u64,
    validate_create_oneshot, validate_turn_commit, window_kind_str, window_status_str,
    window_write_error,
};

fn safe_json<T: serde::Serialize>(val: &T) -> Result<Json<serde_json::Value>> {
    let mut v = serde_json::to_value(val)?;
    strip_nul_json(&mut v);
    Ok(Json(v))
}

fn sync_window_columns(mut w: ActionWindow, col_version: i64, col_status: &str) -> ActionWindow {
    w.version = col_version;
    if let Some(st) = parse_window_status(col_status) {
        w.status = st;
    }
    w
}

static MIGRATOR: Migrator = sqlx::migrate!("./migrations/postgres");

pub struct PostgresStorage {
    pool: PgPool,
}

impl PostgresStorage {
    pub async fn new(database_url: &str) -> Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .connect(database_url)
            .await?;
        Ok(Self { pool })
    }
}

#[derive(sqlx::FromRow)]
struct CampaignRow {
    id: String,
    telegram_chat_id: i64,
    telegram_thread_id: Option<i32>,
    name: String,
    settings_json: Json<CampaignSettings>,
    owner_id: i64,
    members_json: Json<BTreeMap<UserId, CampaignRole>>,
    turn: i32,
    version: i64,
    initiative_json: Json<Vec<CharacterId>>,
    active_character: Option<String>,
}

impl CampaignRow {
    fn into_model(self) -> Result<Campaign> {
        Ok(Campaign {
            id: CampaignId(self.id),
            telegram_chat_id: self.telegram_chat_id,
            telegram_thread_id: self.telegram_thread_id,
            name: self.name,
            settings: self.settings_json.0,
            owner: UserId(self.owner_id),
            members: self.members_json.0,
            turn: TurnNumber(
                u32::try_from(self.turn)
                    .map_err(|_| StorageError::OutOfRange(i128::from(self.turn)))?,
            ),
            version: self.version,
            initiative_order: self.initiative_json.0,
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
    sheet_json: Json<CharacterSheet>,
}

#[derive(sqlx::FromRow)]
struct SeqRow {
    seq: i64,
}

#[derive(sqlx::FromRow)]
struct EventRow {
    seq: i64,
    at_ms: i64,
    event_json: Json<GameEvent>,
}

#[derive(sqlx::FromRow)]
struct SnapshotRow {
    snapshot_json: Json<TurnSnapshot>,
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
    payload_json: Json<serde_json::Value>,
    expires_at_ms: i64,
}

impl UiCallbackRow {
    fn into_domain(self) -> Result<UiCallback> {
        Ok(UiCallback {
            token: self.token,
            campaign_id: CampaignId(self.campaign_id),
            user_id: UserId(self.user_id),
            action_kind: self.action_kind,
            payload: self.payload_json.0,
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
    payload_json: Json<serde_json::Value>,
    attempts: i32,
    next_attempt_at_ms: i64,
    sent_parts: i32,
}

impl PendingDeliveryRow {
    fn into_domain(self) -> Result<PendingDelivery> {
        Ok(PendingDelivery {
            id: self.id,
            campaign_id: CampaignId(self.campaign_id),
            chat_id: self.chat_id,
            thread_id: self.thread_id,
            payload_json: self.payload_json.0,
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
    is_test: bool,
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
            is_test: self.is_test,
        }
    }
}

#[async_trait]
impl Storage for PostgresStorage {
    async fn migrate(&self) -> Result<()> {
        MIGRATOR.run(&self.pool).await?;
        Ok(())
    }

    async fn upsert_campaign(&self, campaign: &Campaign) -> Result<Campaign> {
        let id = campaign.id.0.clone();
        let settings = Json(serde_json::to_value(&campaign.settings)?);
        let members = Json(serde_json::to_value(&campaign.members)?);
        let initiative = Json(serde_json::to_value(&campaign.initiative_order)?);
        let active = campaign.active_character.as_ref().map(|c| c.0.clone());
        let turn_i32 = to_i32(campaign.turn.0)?;

        let stored_version: Option<i64> =
            sqlx::query_as::<_, VersionRow>("SELECT version FROM campaigns WHERE id = $1")
                .bind(&id)
                .fetch_optional(&self.pool)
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
            let result = sqlx::query(
                "UPDATE campaigns
                    SET name = $2,
                        settings_json = $3,
                        owner_id = $4,
                        members_json = $5,
                        turn = $6,
                        version = $7,
                        initiative_json = $8,
                        active_character = $9,
                        updated_at = now()
                  WHERE id = $1 AND version = $10",
            )
            .bind(&id)
            .bind(&campaign.name)
            .bind(settings)
            .bind(campaign.owner.0)
            .bind(members)
            .bind(turn_i32)
            .bind(new_version)
            .bind(initiative)
            .bind(active)
            .bind(campaign.version)
            .execute(&self.pool)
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
                     turn, version, initiative_json, active_character)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(&id)
            .bind(campaign.telegram_chat_id)
            .bind(campaign.telegram_thread_id)
            .bind(&campaign.name)
            .bind(settings)
            .bind(campaign.owner.0)
            .bind(members)
            .bind(turn_i32)
            .bind(campaign.version)
            .bind(initiative)
            .bind(active)
            .execute(&self.pool)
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

        let mut tx = self.pool.begin().await?;
        // Serialize starts for this chat, even before its first campaign exists.
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(campaign.telegram_chat_id)
            .execute(&mut *tx)
            .await?;
        let current: Option<(String, i64)> = sqlx::query_as(
            "SELECT id, version FROM campaigns WHERE telegram_chat_id = $1
             ORDER BY created_at DESC, id DESC LIMIT 1 FOR UPDATE",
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
                "UPDATE action_windows SET status = 'closed', window_json = $1,
                     version = $2, updated_at = clock_timestamp()
                 WHERE id = $3 AND campaign_id = $4
                   AND status IN ('open', 'closing') AND version = $5",
            )
            .bind(safe_json(&closed)?)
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
                "SELECT id FROM action_windows WHERE campaign_id = $1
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
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, clock_timestamp(), clock_timestamp())",
        )
        .bind(&campaign.id.0)
        .bind(campaign.telegram_chat_id)
        .bind(campaign.telegram_thread_id)
        .bind(campaign.name.replace('\0', ""))
        .bind(safe_json(&campaign.settings)?)
        .bind(campaign.owner.0)
        .bind(safe_json(&campaign.members)?)
        .bind(to_i32(campaign.turn.0)?)
        .bind(campaign.version)
        .bind(safe_json(&campaign.initiative_order)?)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO characters (id, campaign_id, owner_id, sheet_json, created_at, updated_at)
             VALUES ($1, $2, $3, $4, clock_timestamp(), clock_timestamp())",
        )
        .bind(&hero.id.0)
        .bind(&hero.campaign_id.0)
        .bind(hero.owner.0)
        .bind(safe_json(hero)?)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO action_windows (id, campaign_id, scene_id, kind, status, opens_at_ms, deadline_ms, version, window_json)
             VALUES ($1, $2, $3, $4, 'open', $5, $6, $7, $8)",
        )
        .bind(&window_open.id.0)
        .bind(&window_open.campaign_id.0)
        .bind(&window_open.scene_id)
        .bind(window_kind_str(window_open.kind))
        .bind(to_i64(window_open.opens_at_ms)?)
        .bind(to_i64(window_open.deadline_ms)?)
        .bind(window_open.version)
        .bind(safe_json(&window_open)?)
        .execute(&mut *tx)
        .await?;
        let event = GameEvent::TurnStarted {
            campaign_id: campaign.id.clone(),
            turn: campaign.turn,
            actor: hero.id.clone(),
        };
        sqlx::query("INSERT INTO game_events (campaign_id, at_ms, event_json) VALUES ($1, $2, $3)")
            .bind(&campaign.id.0)
            .bind(to_i64(window_open.opens_at_ms)?)
            .bind(safe_json(&event)?)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO campaign_scenarios (campaign_id, scenario_id, version, scenario_json, created_at)
             VALUES ($1, $2, $3, $4, clock_timestamp())
             ON CONFLICT(campaign_id) DO UPDATE SET
                scenario_id = EXCLUDED.scenario_id,
                version = EXCLUDED.version,
                scenario_json = EXCLUDED.scenario_json",
        )
        .bind(&campaign.id.0)
        .bind(&scenario.id)
        .bind(i64::from(scenario.version))
        .bind(safe_json(scenario)?)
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
              WHERE id = $1",
        )
        .bind(id.0.clone())
        .fetch_optional(&self.pool)
        .await?;
        row.map(CampaignRow::into_model).transpose()
    }

    async fn get_campaign_by_chat(&self, chat_id: i64) -> Result<Option<Campaign>> {
        let row = sqlx::query_as::<_, CampaignRow>(
            "SELECT id, telegram_chat_id, telegram_thread_id, name, settings_json, owner_id, members_json,
                    turn, version, initiative_json, active_character
               FROM campaigns
              WHERE telegram_chat_id = $1
              ORDER BY created_at DESC, id DESC
              LIMIT 1",
        )
        .bind(chat_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(CampaignRow::into_model).transpose()
    }

    async fn migrate_chat_id(&self, id: &CampaignId, new_chat_id: i64) -> Result<()> {
        let result = sqlx::query(
            "UPDATE campaigns
                SET telegram_chat_id = $2,
                    version = version + 1,
                    updated_at = now()
              WHERE id = $1",
        )
        .bind(id.0.clone())
        .bind(new_chat_id)
        .execute(&self.pool)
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
        let mut tx = self.pool.begin().await?;
        // Lock both chat IDs in sorted order so concurrent migrate_to / migrate_from
        // updates never double-count bot_chats or llm_usage_daily under READ COMMITTED.
        let (first_lock, second_lock) = if old_chat_id < new_chat_id {
            (old_chat_id, new_chat_id)
        } else {
            (new_chat_id, old_chat_id)
        };
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(first_lock)
            .execute(&mut *tx)
            .await?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(second_lock)
            .execute(&mut *tx)
            .await?;

        let camps = sqlx::query(
            "UPDATE campaigns
                SET telegram_chat_id = $2,
                    version = version + 1,
                    updated_at = now()
              WHERE telegram_chat_id = $1",
        )
        .bind(old_chat_id)
        .bind(new_chat_id)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO bot_chats
                (chat_id, chat_type, title, status, added_at_ms, last_activity_ms, left_at_ms,
                 turns_count, rolls_count, commands_count, auto_cleanup_secs, changelog_enabled,
                 last_announced_version, changelog_thread_id, tags_enabled, short_delivery_enabled,
                 illustrations_enabled, is_test)
             SELECT $2, 'supergroup', title, 'active', added_at_ms, last_activity_ms, NULL,
                    turns_count, rolls_count, commands_count, auto_cleanup_secs, changelog_enabled,
                    last_announced_version, changelog_thread_id, tags_enabled, short_delivery_enabled,
                    illustrations_enabled, is_test
               FROM bot_chats
              WHERE chat_id = $1
             ON CONFLICT (chat_id) DO UPDATE SET
                chat_type = 'supergroup',
                title = COALESCE(bot_chats.title, EXCLUDED.title),
                status = 'active',
                left_at_ms = NULL,
                turns_count = bot_chats.turns_count + EXCLUDED.turns_count,
                rolls_count = bot_chats.rolls_count + EXCLUDED.rolls_count,
                commands_count = bot_chats.commands_count + EXCLUDED.commands_count,
                auto_cleanup_secs = EXCLUDED.auto_cleanup_secs,
                changelog_enabled = EXCLUDED.changelog_enabled,
                last_announced_version = COALESCE(bot_chats.last_announced_version, EXCLUDED.last_announced_version),
                changelog_thread_id = COALESCE(bot_chats.changelog_thread_id, EXCLUDED.changelog_thread_id),
                tags_enabled = bot_chats.tags_enabled OR EXCLUDED.tags_enabled,
                short_delivery_enabled = EXCLUDED.short_delivery_enabled,
                illustrations_enabled = COALESCE(bot_chats.illustrations_enabled, EXCLUDED.illustrations_enabled),
                is_test = bot_chats.is_test OR EXCLUDED.is_test",
        )
        .bind(old_chat_id)
        .bind(new_chat_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM bot_chats WHERE chat_id = $1")
            .bind(old_chat_id)
            .execute(&mut *tx)
            .await?;

        sqlx::query("UPDATE pending_deliveries SET chat_id = $2 WHERE chat_id = $1")
            .bind(old_chat_id)
            .bind(new_chat_id)
            .execute(&mut *tx)
            .await?;

        sqlx::query("UPDATE star_payments SET chat_id = $2 WHERE chat_id = $1")
            .bind(old_chat_id)
            .bind(new_chat_id)
            .execute(&mut *tx)
            .await?;

        sqlx::query(
            "INSERT INTO chat_member_tags
                (chat_id, user_id, original_tag, active_role_tag, updated_at_ms)
             SELECT $2, user_id, original_tag, active_role_tag, updated_at_ms
               FROM chat_member_tags
              WHERE chat_id = $1
             ON CONFLICT (chat_id, user_id) DO NOTHING",
        )
        .bind(old_chat_id)
        .bind(new_chat_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM chat_member_tags WHERE chat_id = $1")
            .bind(old_chat_id)
            .execute(&mut *tx)
            .await?;

        sqlx::query(
            "INSERT INTO chat_entitlements
                (chat_id, evening_credits, saga_credits, patron_until_ms, updated_at_ms)
             SELECT $2, evening_credits, saga_credits, patron_until_ms, updated_at_ms
               FROM chat_entitlements
              WHERE chat_id = $1
             ON CONFLICT (chat_id) DO UPDATE SET
                evening_credits = chat_entitlements.evening_credits + EXCLUDED.evening_credits,
                saga_credits = chat_entitlements.saga_credits + EXCLUDED.saga_credits,
                patron_until_ms = NULLIF(GREATEST(COALESCE(chat_entitlements.patron_until_ms, 0), COALESCE(EXCLUDED.patron_until_ms, 0)), 0),
                updated_at_ms = GREATEST(chat_entitlements.updated_at_ms, EXCLUDED.updated_at_ms)",
        )
        .bind(old_chat_id)
        .bind(new_chat_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM chat_entitlements WHERE chat_id = $1")
            .bind(old_chat_id)
            .execute(&mut *tx)
            .await?;

        sqlx::query(
            "INSERT INTO chat_byok_keys
                (chat_id, aad_chat_id, owner_user_id, base_url, model_dm, model_router, encrypted_api_key, updated_at_ms)
             SELECT $2, aad_chat_id, owner_user_id, base_url, model_dm, model_router, encrypted_api_key, updated_at_ms
               FROM chat_byok_keys
              WHERE chat_id = $1
             ON CONFLICT (chat_id) DO NOTHING",
        )
        .bind(old_chat_id)
        .bind(new_chat_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM chat_byok_keys WHERE chat_id = $1")
            .bind(old_chat_id)
            .execute(&mut *tx)
            .await?;

        sqlx::query(
            "INSERT INTO llm_usage_daily
                (chat_id, day_utc, model, stage, calls, errors, input_tokens, output_tokens,
                 cached_tokens, reasoning_tokens, est_cost_micros)
             SELECT $2, day_utc, model, stage, calls, errors, input_tokens, output_tokens,
                    cached_tokens, reasoning_tokens, est_cost_micros
               FROM llm_usage_daily
              WHERE chat_id = $1
             ON CONFLICT (chat_id, day_utc, model, stage) DO UPDATE SET
                calls = llm_usage_daily.calls + EXCLUDED.calls,
                errors = llm_usage_daily.errors + EXCLUDED.errors,
                input_tokens = llm_usage_daily.input_tokens + EXCLUDED.input_tokens,
                output_tokens = llm_usage_daily.output_tokens + EXCLUDED.output_tokens,
                cached_tokens = llm_usage_daily.cached_tokens + EXCLUDED.cached_tokens,
                reasoning_tokens = llm_usage_daily.reasoning_tokens + EXCLUDED.reasoning_tokens,
                est_cost_micros = llm_usage_daily.est_cost_micros + EXCLUDED.est_cost_micros",
        )
        .bind(old_chat_id)
        .bind(new_chat_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM llm_usage_daily WHERE chat_id = $1")
            .bind(old_chat_id)
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;
        Ok(camps.rows_affected())
    }

    #[allow(clippy::too_many_lines)]
    async fn commit_turn_resolution(&self, commit: &TurnCommit) -> Result<TurnCommitResult> {
        validate_turn_commit(commit)?;
        let mut tx = self.pool.begin().await?;
        let camp_row = sqlx::query_as::<_, CampaignRow>(
            "SELECT id, telegram_chat_id, telegram_thread_id, name, settings_json, owner_id, members_json,
                    turn, version, initiative_json, active_character
               FROM campaigns
              WHERE id = $1
              FOR UPDATE",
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
        let win_res = sqlx::query(
            "UPDATE action_windows
                SET scene_id = $3, kind = $4, status = 'closed', deadline_ms = $5,
                    window_json = $6, updated_at = clock_timestamp(), version = $7
              WHERE id = $1 AND campaign_id = $2 AND version = $8",
        )
        .bind(&closed_window.id.0)
        .bind(&commit.campaign_id.0)
        .bind(&closed_window.scene_id)
        .bind(window_kind_str(closed_window.kind))
        .bind(to_i64(closed_window.deadline_ms)?)
        .bind(safe_json(&closed_window)?)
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
                 VALUES ($1, $2, $3, $4, clock_timestamp(), clock_timestamp())
                 ON CONFLICT (id) DO UPDATE SET
                    owner_id = EXCLUDED.owner_id,
                    sheet_json = EXCLUDED.sheet_json,
                    updated_at = clock_timestamp()
                 WHERE characters.campaign_id = EXCLUDED.campaign_id",
            )
            .bind(&sheet.id.0)
            .bind(&sheet.campaign_id.0)
            .bind(sheet.owner.0)
            .bind(safe_json(sheet)?)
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
                "INSERT INTO game_events (campaign_id, at_ms, event_json) VALUES ($1, $2, $3)",
            )
            .bind(&event.campaign_id().0)
            .bind(to_i64(*at_ms)?)
            .bind(safe_json(event)?)
            .execute(&mut *tx)
            .await?;
        }

        if let Some(snapshot) = &commit.snapshot {
            sqlx::query(
                "INSERT INTO turn_snapshots (campaign_id, turn, taken_at_ms, snapshot_json)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT (campaign_id, turn) DO UPDATE SET
                    taken_at_ms = EXCLUDED.taken_at_ms,
                    snapshot_json = EXCLUDED.snapshot_json",
            )
            .bind(&snapshot.campaign_id.0)
            .bind(to_i32(snapshot.turn.0)?)
            .bind(to_i64(snapshot.taken_at_ms)?)
            .bind(safe_json(snapshot)?)
            .execute(&mut *tx)
            .await?;
        }

        if let Some(summary) = &commit.episode_summary {
            sqlx::query(
                "INSERT INTO episode_summaries (id, campaign_id, episode_number, summary_json, approved)
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (campaign_id, episode_number) DO UPDATE SET
                    id = EXCLUDED.id,
                    summary_json = EXCLUDED.summary_json,
                    approved = EXCLUDED.approved,
                    updated_at = clock_timestamp()",
            )
            .bind(&summary.id)
            .bind(&summary.campaign_id.0)
            .bind(to_i32(summary.episode_number)?)
            .bind(safe_json(summary)?)
            .bind(summary.approved)
            .execute(&mut *tx)
            .await?;
        }

        if let Some(scenario) = &commit.updated_scenario {
            sqlx::query(
                "INSERT INTO campaign_scenarios (campaign_id, scenario_id, version, scenario_json, created_at)
                 VALUES ($1, $2, $3, $4, clock_timestamp())
                 ON CONFLICT(campaign_id) DO UPDATE SET
                    scenario_id = EXCLUDED.scenario_id,
                    version = EXCLUDED.version,
                    scenario_json = EXCLUDED.scenario_json",
            )
            .bind(&commit.campaign_id.0)
            .bind(&scenario.id)
            .bind(i64::from(scenario.version))
            .bind(safe_json(scenario)?)
            .execute(&mut *tx)
            .await?;
        }

        if let Some(projection) = &commit.updated_projection {
            let now_ms = chrono::Utc::now().timestamp_millis();
            sqlx::query(
                "INSERT INTO campaign_projections (campaign_id, state_json, updated_at_ms)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (campaign_id) DO UPDATE SET
                    state_json = EXCLUDED.state_json,
                    updated_at_ms = EXCLUDED.updated_at_ms",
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
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (id) DO UPDATE SET
                    turn_number = EXCLUDED.turn_number,
                    record_json = EXCLUDED.record_json,
                    created_at_ms = EXCLUDED.created_at_ms
                 WHERE turn_records.campaign_id = EXCLUDED.campaign_id",
            )
            .bind(&record.id)
            .bind(&record.campaign_id.0)
            .bind(to_i32(record.turn_number)?)
            .bind(safe_json(record)?)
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
            let now_ms = chrono::Utc::now().timestamp_millis();
            sqlx::query(
                "UPDATE deferred_events
                    SET status = 'expired',
                        updated_at_ms = $3
                  WHERE campaign_id = $1
                    AND status = 'pending'
                    AND expire_on_chapter_change = TRUE
                    AND created_chapter < $2",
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
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
                 ON CONFLICT (dedupe_key) DO NOTHING",
            )
            .bind(&deferred.dedupe_key)
            .bind(&deferred.campaign_id.0)
            .bind(&deferred.source_id)
            .bind(&deferred.event_kind)
            .bind(&deferred.effect_key)
            .bind(&deferred.recipient)
            .bind(&deferred.reason)
            .bind(to_i32(deferred.created_chapter)?)
            .bind(deferred.expire_on_chapter_change)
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
                SET turn = $2,
                    version = $3,
                    updated_at = clock_timestamp()
              WHERE id = $1 AND version = $4",
        )
        .bind(&campaign.id.0)
        .bind(to_i32(campaign.turn.0)?)
        .bind(campaign.version)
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
                    (id, campaign_id, scene_id, kind, status, opens_at_ms, deadline_ms, version, window_json)
                 VALUES ($1, $2, $3, $4, 'open', $5, $6, $7, $8)",
            )
            .bind(&next_open.id.0)
            .bind(&next_open.campaign_id.0)
            .bind(&next_open.scene_id)
            .bind(window_kind_str(next_open.kind))
            .bind(to_i64(next_open.opens_at_ms)?)
            .bind(to_i64(next_open.deadline_ms)?)
            .bind(next_open.version)
            .bind(safe_json(&next_open)?)
            .execute(&mut *tx)
            .await
            .map_err(|e| window_write_error(e, &commit.campaign_id))?;
            Some(next_open)
        } else {
            None
        };

        if let Some(delivery) = &commit.outbox_delivery {
            let target_chat_id = campaign.telegram_chat_id;
            let target_thread_id = campaign.telegram_thread_id.or(delivery.thread_id);
            sqlx::query(
                "INSERT INTO pending_deliveries
                    (id, campaign_id, chat_id, thread_id, payload_json, attempts, next_attempt_at_ms, status, sent_parts)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, 'pending', $8)
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(&delivery.id)
            .bind(&delivery.campaign_id.0)
            .bind(target_chat_id)
            .bind(target_thread_id)
            .bind(safe_json(&delivery.payload_json)?)
            .bind(to_i32(delivery.attempts)?)
            .bind(to_i64(delivery.next_attempt_at_ms)?)
            .bind(to_i32(delivery.sent_parts)?)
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
        let result = sqlx::query(
            "INSERT INTO characters (id, campaign_id, owner_id, sheet_json, created_at, updated_at)
             VALUES ($1, $2, $3, $4, now(), now())
             ON CONFLICT (id) DO UPDATE SET
                owner_id = EXCLUDED.owner_id,
                sheet_json = EXCLUDED.sheet_json,
                updated_at = now()
             WHERE characters.campaign_id = EXCLUDED.campaign_id",
        )
        .bind(sheet.id.0.clone())
        .bind(sheet.campaign_id.0.clone())
        .bind(sheet.owner.0)
        .bind(Json(serde_json::to_value(sheet)?))
        .execute(&self.pool)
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
            "SELECT sheet_json FROM characters WHERE campaign_id = $1 ORDER BY created_at, id",
        )
        .bind(campaign_id.0.clone())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|row| row.sheet_json.0).collect())
    }

    async fn append_event(&self, event: &GameEvent, at_ms: u64) -> Result<u64> {
        let row = sqlx::query_as::<_, SeqRow>(
            "INSERT INTO game_events (campaign_id, at_ms, event_json)
             VALUES ($1, $2, $3)
             RETURNING seq",
        )
        .bind(event.campaign_id().0.clone())
        .bind(to_i64(at_ms)?)
        .bind(Json(serde_json::to_value(event)?))
        .fetch_one(&self.pool)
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
              WHERE campaign_id = $1 AND seq > $2
              ORDER BY seq
              LIMIT $3",
        )
        .bind(campaign_id.0.clone())
        .bind(to_i64(after_seq)?)
        .bind(limit.clamp(0, 5_000))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| {
                Ok(RecordedEvent {
                    seq: to_u64(row.seq)?,
                    at_ms: to_u64(row.at_ms)?,
                    event: row.event_json.0,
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
              WHERE campaign_id = $1
              ORDER BY seq DESC
              LIMIT $2",
        )
        .bind(campaign_id.0.clone())
        .bind(limit.max(0))
        .fetch_all(&self.pool)
        .await?;
        let mut out: Vec<RecordedEvent> = rows
            .into_iter()
            .map(|row| {
                Ok(RecordedEvent {
                    seq: to_u64(row.seq)?,
                    at_ms: to_u64(row.at_ms)?,
                    event: row.event_json.0,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        out.reverse();
        Ok(out)
    }

    async fn save_snapshot(&self, snapshot: &TurnSnapshot) -> Result<()> {
        sqlx::query(
            "INSERT INTO turn_snapshots (campaign_id, turn, taken_at_ms, snapshot_json)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (campaign_id, turn) DO UPDATE SET
                taken_at_ms = EXCLUDED.taken_at_ms,
                snapshot_json = EXCLUDED.snapshot_json",
        )
        .bind(snapshot.campaign_id.0.clone())
        .bind(to_i32(snapshot.turn.0)?)
        .bind(to_i64(snapshot.taken_at_ms)?)
        .bind(Json(serde_json::to_value(snapshot)?))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn pop_latest_snapshot(&self, campaign_id: &CampaignId) -> Result<Option<TurnSnapshot>> {
        let row = sqlx::query_as::<_, SnapshotRow>(
            "DELETE FROM turn_snapshots
              WHERE campaign_id = $1
                AND turn = (SELECT MAX(turn) FROM turn_snapshots WHERE campaign_id = $1)
              RETURNING snapshot_json",
        )
        .bind(campaign_id.0.clone())
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| row.snapshot_json.0))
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
             VALUES ($1, $2, $3, $4)
             RETURNING id",
        )
        .bind(campaign_id.0.clone())
        .bind(title)
        .bind(body)
        .bind(is_secret)
        .fetch_one(&self.pool)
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

        if trimmed.is_empty() {
            let pattern = format!("%{trimmed}%");
            let rows = sqlx::query_as::<_, LoreRow>(
                "SELECT l.id, l.campaign_id, l.title, l.body, l.is_secret
                   FROM lore_entries l
                  WHERE l.campaign_id = $1
                    AND (l.title ILIKE $2 OR l.body ILIKE $2)
                    AND ($3 OR NOT l.is_secret)
                  ORDER BY l.id
                  LIMIT 50",
            )
            .bind(&cid)
            .bind(pattern)
            .bind(include_secret)
            .fetch_all(&self.pool)
            .await?;
            return Ok(rows.into_iter().map(LoreRow::into_hit).collect());
        }

        let rows = sqlx::query_as::<_, LoreRow>(
            "SELECT l.id, l.campaign_id, l.title, l.body, l.is_secret
               FROM lore_entries l
              WHERE l.campaign_id = $1
                AND l.tsv @@ plainto_tsquery('simple', $2)
                AND ($3 OR NOT l.is_secret)
              ORDER BY ts_rank(l.tsv, plainto_tsquery('simple', $2)) DESC
              LIMIT 50",
        )
        .bind(&cid)
        .bind(trimmed)
        .bind(include_secret)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(LoreRow::into_hit).collect())
    }

    async fn upsert_window(&self, window: &ActionWindow) -> Result<ActionWindow> {
        let opens_at_ms = to_i64(window.opens_at_ms)?;
        let deadline_ms = to_i64(window.deadline_ms)?;
        let kind = window_kind_str(window.kind);
        let status = window_status_str(window.status);
        let campaign_id = window.campaign_id.clone();

        let mut tx = self.pool.begin().await?;

        let stored: Option<(String, i64)> = sqlx::query_as(
            "SELECT campaign_id, version FROM action_windows WHERE id = $1 FOR UPDATE",
        )
        .bind(&window.id.0)
        .fetch_optional(&mut *tx)
        .await?;

        let mut out = window.clone();
        match stored {
            None => {
                // Share-lock parent campaign row so insert serializes against create_oneshot FOR UPDATE.
                sqlx::query("SELECT 1 FROM campaigns WHERE id = $1 FOR SHARE")
                    .bind(&campaign_id.0)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query(
                    "INSERT INTO action_windows
                        (id, campaign_id, scene_id, kind, status, opens_at_ms, deadline_ms, version, window_json)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
                )
                .bind(&out.id.0)
                .bind(&campaign_id.0)
                .bind(&out.scene_id)
                .bind(kind)
                .bind(status)
                .bind(opens_at_ms)
                .bind(deadline_ms)
                .bind(out.version)
                .bind(safe_json(&out)?)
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
                let res = sqlx::query(
                    "UPDATE action_windows
                        SET scene_id = $3, kind = $4, status = $5, opens_at_ms = $6,
                            deadline_ms = $7, window_json = $8, version = $9, updated_at = now()
                      WHERE id = $1 AND campaign_id = $2 AND version = $10 AND status <> 'closed'",
                )
                .bind(&out.id.0)
                .bind(&campaign_id.0)
                .bind(&out.scene_id)
                .bind(kind)
                .bind(status)
                .bind(opens_at_ms)
                .bind(deadline_ms)
                .bind(safe_json(&out)?)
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
        let row: Option<(i64, String, Json<ActionWindow>)> = sqlx::query_as(
            "SELECT version, status, window_json FROM action_windows
              WHERE campaign_id = $1 AND status IN ('open', 'closing')
              ORDER BY updated_at DESC LIMIT 1",
        )
        .bind(&campaign_id.0)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(ver, status, Json(w))| sync_window_columns(w, ver, &status)))
    }

    async fn get_last_closed_window(
        &self,
        campaign_id: &CampaignId,
    ) -> Result<Option<ActionWindow>> {
        let row: Option<(i64, String, Json<ActionWindow>)> = sqlx::query_as(
            "SELECT version, status, window_json FROM action_windows WHERE campaign_id = $1 AND status = 'closed'
             ORDER BY opens_at_ms DESC, updated_at DESC, id DESC
             LIMIT 1",
        )
        .bind(&campaign_id.0)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(ver, status, Json(w))| sync_window_columns(w, ver, &status)))
    }

    async fn get_current_scene_id(&self, campaign_id: &CampaignId) -> Result<Option<String>> {
        let scene_id = sqlx::query_scalar(
            "SELECT scene_id FROM action_windows WHERE campaign_id = $1
              ORDER BY CASE WHEN status IN ('open', 'closing') THEN 0 ELSE 1 END,
                       opens_at_ms DESC, updated_at DESC, id DESC
              LIMIT 1",
        )
        .bind(&campaign_id.0)
        .fetch_optional(&self.pool)
        .await?;
        Ok(scene_id)
    }

    async fn list_expired_open_windows(&self, now_ms: u64) -> Result<Vec<ActionWindow>> {
        let rows: Vec<(String, i64, String, String)> = sqlx::query_as(
            "SELECT w.id, w.version, w.status, w.window_json::text
               FROM action_windows w
               JOIN campaigns c ON c.id = w.campaign_id
               LEFT JOIN bot_chats bc ON bc.chat_id = c.telegram_chat_id
              WHERE w.status IN ('open', 'closing')
                AND (
                    w.status = 'closing'
                    OR w.deadline_ms <= $1
                    OR (
                        (w.window_json->>'next_retry_at_ms') ~ '^[0-9]+$'
                        AND (w.window_json->>'next_retry_at_ms')::bigint <= $1
                    )
                )
                AND COALESCE(bc.status, 'active') = 'active'
              ORDER BY w.deadline_ms
              LIMIT 100",
        )
        .bind(to_i64(now_ms)?)
        .fetch_all(&self.pool)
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
            "SELECT w.id, w.version, w.status, w.window_json::text
               FROM action_windows w
               JOIN campaigns c ON c.id = w.campaign_id
               LEFT JOIN bot_chats bc ON bc.chat_id = c.telegram_chat_id
              WHERE w.status = 'open'
                AND w.deadline_ms > $1
                AND (
                    ((w.deadline_ms - w.opens_at_ms) > $3 AND w.opens_at_ms <= $4)
                    OR ((w.deadline_ms - w.opens_at_ms) >= $3 AND w.deadline_ms <= $2)
                )
                AND COALESCE((w.window_json->>'reminded_before_deadline')::boolean, FALSE) = FALSE
                AND COALESCE(bc.status, 'active') = 'active'
              ORDER BY w.deadline_ms
              LIMIT 50",
        )
        .bind(to_i64(now_ms)?)
        .bind(to_i64(upper)?)
        .bind(to_i64(min_duration)?)
        .bind(to_i64(live_open_before)?)
        .fetch_all(&self.pool)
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
        let res = sqlx::query(
            "UPDATE action_windows
                SET status = 'closed',
                    window_json = jsonb_set(
                        jsonb_set(window_json, '{status}', '\"closed\"'::jsonb),
                        '{version}',
                        to_jsonb(version + 1)
                    ),
                    version = version + 1,
                    updated_at = now()
              WHERE campaign_id = $1
                AND status IN ('open', 'closing')",
        )
        .bind(&campaign_id.0)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected())
    }

    async fn mark_window_reminded(
        &self,
        campaign_id: &CampaignId,
        window_id: &WindowId,
    ) -> Result<bool> {
        let res = sqlx::query(
            "UPDATE action_windows
                SET window_json = jsonb_set(
                        jsonb_set(window_json, '{reminded_before_deadline}', 'true'::jsonb, true),
                        '{version}',
                        to_jsonb(version + 1),
                        true
                    ),
                    version = version + 1,
                    updated_at = now()
              WHERE id = $1
                AND campaign_id = $2
                AND status = 'open'
                AND COALESCE((window_json->>'reminded_before_deadline')::boolean, FALSE) = FALSE",
        )
        .bind(&window_id.0)
        .bind(&campaign_id.0)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    async fn set_window_scoreboard_message(
        &self,
        campaign_id: &CampaignId,
        window_id: &WindowId,
        message_id: i32,
    ) -> Result<bool> {
        let res = sqlx::query(
            "UPDATE action_windows
                SET window_json = jsonb_set(
                        jsonb_set(window_json, '{scoreboard_message_id}', to_jsonb($3::integer), true),
                        '{version}',
                        to_jsonb(version + 1),
                        true
                    ),
                    version = version + 1,
                    updated_at = now()
              WHERE id = $1
                AND campaign_id = $2
                AND status IN ('open', 'closing')",
        )
        .bind(&window_id.0)
        .bind(&campaign_id.0)
        .bind(message_id)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    async fn clear_window_stakes_messages(&self, campaign_id: &CampaignId) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let row: Option<(String, i64, String, Json<ActionWindow>)> = sqlx::query_as(
            "SELECT id, version, status, window_json
               FROM action_windows
              WHERE campaign_id = $1 AND status IN ('open', 'closing')
              ORDER BY updated_at DESC LIMIT 1 FOR UPDATE",
        )
        .bind(&campaign_id.0)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((wid, ver, status, Json(parsed))) = row {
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
                sqlx::query(
                    "UPDATE action_windows
                        SET window_json = $3, version = $4, updated_at = now()
                      WHERE id = $1 AND version = $2",
                )
                .bind(&wid)
                .bind(ver)
                .bind(safe_json(&w)?)
                .bind(w.version)
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    async fn save_episode_summary(&self, summary: &EpisodeSummary) -> Result<()> {
        sqlx::query(
            "INSERT INTO episode_summaries (id, campaign_id, episode_number, summary_json, approved)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (campaign_id, episode_number) DO UPDATE SET
                id = excluded.id,
                summary_json = excluded.summary_json,
                approved = excluded.approved,
                updated_at = now()",
        )
        .bind(&summary.id)
        .bind(&summary.campaign_id.0)
        .bind(to_i32(summary.episode_number)?)
        .bind(Json(summary))
        .bind(summary.approved)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn get_latest_episode_summary(
        &self,
        campaign_id: &CampaignId,
    ) -> Result<Option<EpisodeSummary>> {
        let row: Option<Json<EpisodeSummary>> = sqlx::query_scalar::<_, Json<EpisodeSummary>>(
            "SELECT summary_json FROM episode_summaries
              WHERE campaign_id = $1
              ORDER BY episode_number DESC LIMIT 1",
        )
        .bind(&campaign_id.0)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|Json(s)| s))
    }

    async fn put_ui_callback(&self, cb: &UiCallback) -> Result<()> {
        sqlx::query(
            "INSERT INTO ui_callbacks (token, campaign_id, user_id, action_kind, payload_json, expires_at_ms)
             VALUES ($1, $2, $3, $4, $5, $6)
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
        .bind(Json(&cb.payload))
        .bind(to_i64(cb.expires_at_ms)?)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn insert_ui_callback_if_absent(&self, cb: &UiCallback) -> Result<bool> {
        let res = sqlx::query(
            "INSERT INTO ui_callbacks (token, campaign_id, user_id, action_kind, payload_json, expires_at_ms)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (token) DO NOTHING",
        )
        .bind(&cb.token)
        .bind(&cb.campaign_id.0)
        .bind(cb.user_id.0)
        .bind(&cb.action_kind)
        .bind(Json(&cb.payload))
        .bind(to_i64(cb.expires_at_ms)?)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    async fn get_ui_callback(&self, token: &str, now_ms: u64) -> Result<Option<UiCallback>> {
        sqlx::query_as::<_, UiCallbackRow>(
            "SELECT token, campaign_id, user_id, action_kind, payload_json, expires_at_ms
               FROM ui_callbacks
              WHERE token = $1 AND expires_at_ms > $2",
        )
        .bind(token)
        .bind(to_i64(now_ms)?)
        .fetch_optional(&self.pool)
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
              WHERE token = $1
                AND user_id = $2
                AND action_kind = $3
                AND expires_at_ms > $4
              RETURNING token, campaign_id, user_id, action_kind, payload_json, expires_at_ms",
        )
        .bind(token)
        .bind(user.0)
        .bind(expected_action_kind)
        .bind(to_i64(now_ms)?)
        .fetch_optional(&self.pool)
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
                SET expires_at_ms = GREATEST(expires_at_ms, $2)
              WHERE campaign_id = $1
                AND action_kind IN (
                    'roll_now', 'safe_fallback', 'confirm_action',
                    'scene_menu', 'scene_stakes',
                    'vote', 'vote_option',
                    'join_fighter', 'join_rogue', 'join_cleric', 'join_wizard', 'join_pregen'
                )",
        )
        .bind(&campaign_id.0)
        .bind(to_i64(new_expires_at_ms)?)
        .execute(&self.pool)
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
            "DELETE FROM ui_callbacks WHERE token = $1 AND user_id = $2
             AND expires_at_ms > $3 AND action_kind = 'replace_oneshot'",
        )
        .bind(token)
        .bind(user.0)
        .bind(to_i64(now_ms)?)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    async fn prune_expired_callbacks(&self, now_ms: u64) -> Result<u64> {
        let res = sqlx::query("DELETE FROM ui_callbacks WHERE expires_at_ms <= $1")
            .bind(to_i64(now_ms)?)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected())
    }

    async fn ping(&self) -> Result<()> {
        let _: (i32,) = sqlx::query_as("SELECT 1").fetch_one(&self.pool).await?;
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
             VALUES ($1, $2, $3, $4, $5, $5, $6, FALSE)
             ON CONFLICT(chat_id) DO UPDATE SET
               chat_type = CASE WHEN EXCLUDED.chat_type = 'unknown' THEN bot_chats.chat_type ELSE EXCLUDED.chat_type END,
               title = COALESCE(EXCLUDED.title, bot_chats.title),
               status = EXCLUDED.status,
               last_activity_ms = CASE WHEN EXCLUDED.status = 'active' THEN EXCLUDED.last_activity_ms ELSE bot_chats.last_activity_ms END,
               left_at_ms = CASE WHEN EXCLUDED.status = 'active' THEN NULL ELSE COALESCE(EXCLUDED.left_at_ms, bot_chats.left_at_ms) END",
        )
        .bind(chat_id)
        .bind(chat_type)
        .bind(title)
        .bind(status)
        .bind(now)
        .bind(left_at)
        .execute(&self.pool)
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
                SET turns_count = turns_count + $2,
                    rolls_count = rolls_count + $3,
                    commands_count = commands_count + $4,
                    last_activity_ms = $5
              WHERE chat_id = $1",
        )
        .bind(chat_id)
        .bind(turns_delta)
        .bind(rolls_delta)
        .bind(commands_delta)
        .bind(now)
        .execute(&self.pool)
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
            is_test: bool,
        }
        #[derive(sqlx::FromRow)]
        struct CampRow {
            id: String,
            telegram_chat_id: i64,
            name: String,
            settings_json: String,
            members_json: String,
            turn: i32,
            updated_at: String,
            chat_title: Option<String>,
            is_test: bool,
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
            "SELECT COUNT(*)::bigint AS total_chats,
                    COALESCE(SUM(CASE WHEN status = 'active' THEN 1 ELSE 0 END), 0)::bigint AS active_chats,
                    COALESCE(SUM(CASE WHEN status != 'active' THEN 1 ELSE 0 END), 0)::bigint AS left_chats,
                    COALESCE(SUM(CASE WHEN status = 'active' AND NOT is_test THEN 1 ELSE 0 END), 0)::bigint AS organic_active_chats,
                    COALESCE(SUM(CASE WHEN status = 'active' AND is_test THEN 1 ELSE 0 END), 0)::bigint AS test_active_chats,
                    COALESCE(SUM(CASE WHEN status = 'active' AND last_activity_ms >= $1 THEN 1 ELSE 0 END), 0)::bigint AS chats_active_24h,
                    COALESCE(SUM(CASE WHEN status = 'active' AND last_activity_ms >= $2 THEN 1 ELSE 0 END), 0)::bigint AS chats_active_7d,
                    COALESCE(SUM(CASE WHEN status = 'active' AND NOT is_test AND last_activity_ms >= $1 THEN 1 ELSE 0 END), 0)::bigint AS organic_chats_active_24h,
                    COALESCE(SUM(CASE WHEN status = 'active' AND NOT is_test AND last_activity_ms >= $2 THEN 1 ELSE 0 END), 0)::bigint AS organic_chats_active_7d,
                    COALESCE(SUM(CASE WHEN status = 'active' AND turns_count = 0 THEN 1 ELSE 0 END), 0)::bigint AS chats_zero_turns,
                    COALESCE(SUM(CASE WHEN status = 'active' AND NOT is_test AND turns_count = 0 THEN 1 ELSE 0 END), 0)::bigint AS organic_chats_zero_turns,
                    COALESCE(SUM(turns_count), 0)::bigint AS total_turns,
                    COALESCE(SUM(rolls_count), 0)::bigint AS total_rolls
               FROM bot_chats",
        )
        .bind(cutoff_24h)
        .bind(cutoff_7d)
        .fetch_one(&self.pool)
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
        .fetch_all(&self.pool)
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
                is_test: r.is_test,
            });
        }

        stats.total_campaigns = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM campaigns")
            .fetch_one(&self.pool)
            .await?;
        stats.total_resolved_turns =
            sqlx::query_scalar::<_, i64>("SELECT COALESCE(SUM(turn), 0)::bigint FROM campaigns")
                .fetch_one(&self.pool)
                .await?;
        let organic_camp = sqlx::query_as::<_, OrganicCampAggRow>(
            "SELECT COUNT(*)::bigint AS organic_campaigns,
                    COALESCE(SUM(CASE WHEN c.turn > 1 THEN c.turn - 1 ELSE 0 END), 0)::bigint AS organic_resolved_turns
               FROM campaigns c
               LEFT JOIN bot_chats b ON b.chat_id = c.telegram_chat_id
              WHERE COALESCE(b.is_test, FALSE) = FALSE",
        )
        .fetch_one(&self.pool)
        .await?;
        stats.organic_campaigns = organic_camp.organic_campaigns;
        stats.organic_resolved_turns = organic_camp.organic_resolved_turns;
        stats.open_windows = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM action_windows WHERE status IN ('open', 'closing')",
        )
        .fetch_one(&self.pool)
        .await?;
        stats.outbox_pending = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM pending_deliveries WHERE status = 'pending'",
        )
        .fetch_one(&self.pool)
        .await?;
        stats.outbox_dead = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM pending_deliveries WHERE status = 'dead'",
        )
        .fetch_one(&self.pool)
        .await?;
        stats.total_characters = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM characters")
            .fetch_one(&self.pool)
            .await?;
        stats.total_events = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM game_events")
            .fetch_one(&self.pool)
            .await?;

        let camp_rows = sqlx::query_as::<_, CampRow>(
            "SELECT c.id, c.telegram_chat_id, c.name, c.settings_json::text AS settings_json,
                    c.members_json::text AS members_json, c.turn,
                    to_char(c.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS updated_at,
                    b.title AS chat_title,
                    COALESCE(b.is_test, FALSE) AS is_test
               FROM campaigns c
               LEFT JOIN bot_chats b ON b.chat_id = c.telegram_chat_id
              ORDER BY c.updated_at DESC
              LIMIT 50",
        )
        .fetch_all(&self.pool)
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
                is_test: cr.is_test,
            });
        }
        stats.llm_usage_7d = self.get_llm_usage_summary(7).await?;
        Ok(stats)
    }

    async fn get_chat_settings(&self, chat_id: i64) -> Result<crate::ChatSettings> {
        #[derive(sqlx::FromRow)]
        struct SettingsRow {
            auto_cleanup_secs: i32,
            changelog_enabled: bool,
            last_announced_version: Option<String>,
            tags_enabled: bool,
            short_delivery_enabled: bool,
            illustrations_enabled: Option<bool>,
        }
        let row = sqlx::query_as::<_, SettingsRow>(
            "SELECT auto_cleanup_secs, changelog_enabled, last_announced_version, tags_enabled, short_delivery_enabled, illustrations_enabled
               FROM bot_chats
              WHERE chat_id = $1",
        )
        .bind(chat_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(match row {
            Some(r) => crate::ChatSettings {
                auto_cleanup_secs: u64::try_from(r.auto_cleanup_secs).unwrap_or(300),
                changelog_enabled: r.changelog_enabled,
                last_announced_version: r.last_announced_version,
                tags_enabled: r.tags_enabled,
                short_delivery_enabled: r.short_delivery_enabled,
                illustrations_enabled: r.illustrations_enabled,
            },
            None => crate::ChatSettings::default(),
        })
    }

    async fn set_chat_cleanup_secs(&self, chat_id: i64, secs: u64) -> Result<()> {
        let secs_i32 =
            i32::try_from(secs).map_err(|_| StorageError::OutOfRange(i128::from(secs)))?;
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query(
            "INSERT INTO bot_chats (chat_id, chat_type, status, added_at_ms, last_activity_ms, auto_cleanup_secs, changelog_enabled)
             VALUES ($1, 'unknown', 'active', $2, $2, $3, FALSE)
             ON CONFLICT (chat_id) DO UPDATE SET auto_cleanup_secs = EXCLUDED.auto_cleanup_secs",
        )
        .bind(chat_id)
        .bind(now)
        .bind(secs_i32)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn set_chat_changelog_enabled(&self, chat_id: i64, enabled: bool) -> Result<()> {
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query(
            "INSERT INTO bot_chats (chat_id, chat_type, status, added_at_ms, last_activity_ms, changelog_enabled)
             VALUES ($1, 'unknown', 'active', $2, $2, $3)
             ON CONFLICT (chat_id) DO UPDATE SET changelog_enabled = EXCLUDED.changelog_enabled",
        )
        .bind(chat_id)
        .bind(now)
        .bind(enabled)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn set_campaign_thread_id(&self, id: &CampaignId, thread_id: Option<i32>) -> Result<()> {
        sqlx::query(
            "UPDATE campaigns
                SET telegram_thread_id = $1,
                    version = version + 1,
                    updated_at = now()
              WHERE id = $2",
        )
        .bind(thread_id)
        .bind(&id.0)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn set_chat_changelog_thread(&self, chat_id: i64, thread_id: Option<i32>) -> Result<()> {
        sqlx::query("UPDATE bot_chats SET changelog_thread_id = $1 WHERE chat_id = $2")
            .bind(thread_id)
            .bind(chat_id)
            .execute(&self.pool)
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
                AND b.changelog_enabled = TRUE
                AND (b.last_announced_version IS NULL OR b.last_announced_version != $1)
              ORDER BY b.last_activity_ms DESC",
        )
        .bind(current_version)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    async fn mark_chat_left(&self, chat_id: i64) -> Result<()> {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE bot_chats SET status = 'left', left_at_ms = $2 WHERE chat_id = $1")
            .bind(chat_id)
            .bind(now_ms)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE action_windows
                SET status = 'closed',
                    window_json = jsonb_set(
                        jsonb_set(window_json, '{status}', '\"closed\"'::jsonb),
                        '{version}',
                        to_jsonb(version + 1)
                    ),
                    version = version + 1,
                    updated_at = now()
              WHERE status IN ('open', 'closing')
                AND campaign_id IN (SELECT id FROM campaigns WHERE telegram_chat_id = $1)",
        )
        .bind(chat_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM pending_deliveries WHERE chat_id = $1 AND status = 'pending'")
            .bind(chat_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn mark_chat_changelog_announced(&self, chat_id: i64, version: &str) -> Result<()> {
        sqlx::query(
            "UPDATE bot_chats
                SET last_announced_version = $2
              WHERE chat_id = $1",
        )
        .bind(chat_id)
        .bind(version)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn enqueue_pending_delivery(&self, delivery: &PendingDelivery) -> Result<()> {
        sqlx::query(
            "INSERT INTO pending_deliveries
                (id, campaign_id, chat_id, thread_id, payload_json, attempts, next_attempt_at_ms, status, sent_parts)
             VALUES (
                $1,
                $2,
                COALESCE((SELECT telegram_chat_id FROM campaigns WHERE id = $2), $3),
                COALESCE((SELECT telegram_thread_id FROM campaigns WHERE id = $2), $4),
                $5, $6, $7, 'pending', $8
             )
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(&delivery.id)
        .bind(&delivery.campaign_id.0)
        .bind(delivery.chat_id)
        .bind(delivery.thread_id)
        .bind(safe_json(&delivery.payload_json)?)
        .bind(to_i32(delivery.attempts)?)
        .bind(to_i64(delivery.next_attempt_at_ms)?)
        .bind(to_i32(delivery.sent_parts)?)
        .execute(&self.pool)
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
                AND pd.next_attempt_at_ms <= $1
                AND pd.attempts < $2
                AND COALESCE(bc.status, 'active') = 'active'
              ORDER BY pd.next_attempt_at_ms ASC
              LIMIT $3",
        )
        .bind(to_i64(now_ms)?)
        .bind(to_i32(max_attempts)?)
        .bind(limit.clamp(0, 500))
        .fetch_all(&self.pool)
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
        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query_as::<_, PendingDeliveryRow>(
            "SELECT pd.id, pd.campaign_id, pd.chat_id, pd.thread_id, pd.payload_json, pd.attempts, pd.next_attempt_at_ms, pd.sent_parts
               FROM pending_deliveries pd
               LEFT JOIN bot_chats bc ON bc.chat_id = pd.chat_id
              WHERE pd.status = 'pending'
                AND pd.next_attempt_at_ms <= $1
                AND pd.attempts < $2
                AND COALESCE(bc.status, 'active') = 'active'
              ORDER BY pd.next_attempt_at_ms ASC
              LIMIT $3
              FOR UPDATE OF pd SKIP LOCKED",
        )
        .bind(to_i64(now_ms)?)
        .bind(to_i32(max_attempts)?)
        .bind(limit.clamp(0, 500))
        .fetch_all(&mut *tx)
        .await?;
        for row in &rows {
            sqlx::query(
                "UPDATE pending_deliveries
                    SET next_attempt_at_ms = $2
                  WHERE id = $1 AND status = 'pending'",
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
                SET sent_parts = GREATEST(sent_parts, $2)
              WHERE id = $1 AND status = 'pending'",
        )
        .bind(id)
        .bind(to_i32(sent_parts)?)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn mark_delivery_succeeded(&self, id: &str, now_ms: u64) -> Result<bool> {
        let res = sqlx::query(
            "UPDATE pending_deliveries
                SET status = 'delivered',
                    delivered_at_ms = $2
              WHERE id = $1 AND status = 'pending'",
        )
        .bind(id)
        .bind(to_i64(now_ms)?)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    async fn mark_first_delivery_part(&self, id: &str) -> Result<bool> {
        let updated = sqlx::query(
            "UPDATE pending_deliveries SET sent_parts = 1
              WHERE id = $1 AND status = 'pending' AND sent_parts = 0",
        )
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(updated.rows_affected() == 1)
    }

    async fn mark_delivery_failed(&self, id: &str, next_attempt_at_ms: u64) -> Result<()> {
        sqlx::query(
            "UPDATE pending_deliveries
                SET attempts = attempts + 1, next_attempt_at_ms = $2
              WHERE id = $1 AND status = 'pending'",
        )
        .bind(id)
        .bind(to_i64(next_attempt_at_ms)?)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn mark_delivery_dead(&self, id: &str) -> Result<()> {
        sqlx::query(
            "UPDATE pending_deliveries SET status = 'dead' WHERE id = $1 AND status = 'pending'",
        )
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn prune_delivered_outbox(&self, older_than_ms: u64) -> Result<u64> {
        let res = sqlx::query(
            "DELETE FROM pending_deliveries
              WHERE status = 'delivered'
                AND delivered_at_ms IS NOT NULL
                AND delivered_at_ms <= $1",
        )
        .bind(to_i64(older_than_ms)?)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected())
    }

    async fn save_campaign_scenario(
        &self,
        campaign_id: &CampaignId,
        scenario: &dnd_domain::scenario::ScenarioGraph,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO campaign_scenarios (campaign_id, scenario_id, version, scenario_json, created_at)
             VALUES ($1, $2, $3, $4, now())
             ON CONFLICT(campaign_id) DO UPDATE SET
                scenario_id = EXCLUDED.scenario_id,
                version = EXCLUDED.version,
                scenario_json = EXCLUDED.scenario_json",
        )
        .bind(&campaign_id.0)
        .bind(&scenario.id)
        .bind(i64::from(scenario.version))
        .bind(Json(serde_json::to_value(scenario)?))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn get_campaign_scenario(
        &self,
        campaign_id: &CampaignId,
    ) -> Result<Option<dnd_domain::scenario::ScenarioGraph>> {
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT scenario_json::text FROM campaign_scenarios WHERE campaign_id = $1",
        )
        .bind(&campaign_id.0)
        .fetch_optional(&self.pool)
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
            "SELECT c.id, cs.scenario_json::text
               FROM campaigns c
               JOIN campaign_scenarios cs ON cs.campaign_id = c.id
              WHERE c.telegram_chat_id = $1
              ORDER BY c.created_at DESC, c.id DESC
              LIMIT $2",
        )
        .bind(chat_id)
        .bind(limit.max(0))
        .fetch_all(&self.pool)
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
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
             ON CONFLICT (chat_id, day_utc, model, stage) DO UPDATE SET
                calls = llm_usage_daily.calls + EXCLUDED.calls,
                errors = llm_usage_daily.errors + EXCLUDED.errors,
                input_tokens = llm_usage_daily.input_tokens + EXCLUDED.input_tokens,
                output_tokens = llm_usage_daily.output_tokens + EXCLUDED.output_tokens,
                cached_tokens = llm_usage_daily.cached_tokens + EXCLUDED.cached_tokens,
                reasoning_tokens = llm_usage_daily.reasoning_tokens + EXCLUDED.reasoning_tokens,
                est_cost_micros = llm_usage_daily.est_cost_micros + EXCLUDED.est_cost_micros",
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
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn get_llm_usage_summary(&self, days: i64) -> Result<Vec<LlmUsageRecord>> {
        let cutoff = (chrono::Utc::now() - chrono::Duration::days(days.max(1)))
            .format("%Y-%m-%d")
            .to_string();
        let rows = sqlx::query_as::<_, LlmUsageRow>(
            "SELECT u.chat_id, bc.title AS chat_title, u.day_utc, u.model, u.stage, u.calls, u.errors,
                    u.input_tokens, u.output_tokens, u.cached_tokens, u.reasoning_tokens, u.est_cost_micros,
                    COALESCE(bc.is_test, FALSE) AS is_test
               FROM llm_usage_daily u
               LEFT JOIN bot_chats bc ON bc.chat_id = u.chat_id
              WHERE u.day_utc >= $1
              ORDER BY u.day_utc DESC, u.est_cost_micros DESC
              LIMIT 200",
        )
        .bind(&cutoff)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(LlmUsageRow::into_domain).collect())
    }

    async fn get_campaign_projection(
        &self,
        campaign_id: &CampaignId,
    ) -> Result<Option<CampaignProjection>> {
        let raw: Option<String> = sqlx::query_scalar(
            "SELECT state_json FROM campaign_projections WHERE campaign_id = $1",
        )
        .bind(&campaign_id.0)
        .fetch_optional(&self.pool)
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
             VALUES ($1, $2, $3)
             ON CONFLICT (campaign_id) DO UPDATE SET
                state_json = EXCLUDED.state_json,
                updated_at_ms = EXCLUDED.updated_at_ms",
        )
        .bind(&campaign_id.0)
        .bind(serde_json::to_string(projection)?)
        .bind(to_i64(updated_at_ms)?)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn save_party_secret(&self, secret: &PartySecret) -> Result<()> {
        sqlx::query(
            "INSERT INTO party_secrets
                (id, campaign_id, recipient_user_id, title, body, revealed_to_party, created_at_ms)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (id) DO UPDATE SET
                title = EXCLUDED.title,
                body = EXCLUDED.body,
                revealed_to_party = EXCLUDED.revealed_to_party",
        )
        .bind(&secret.id)
        .bind(&secret.campaign_id.0)
        .bind(secret.recipient_user_id.0)
        .bind(&secret.title)
        .bind(&secret.body)
        .bind(secret.revealed_to_party)
        .bind(to_i64(secret.created_at_ms)?)
        .execute(&self.pool)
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
            revealed_to_party: bool,
            created_at_ms: i64,
        }
        let row = sqlx::query_as::<_, SecretRow>(
            "SELECT id, campaign_id, recipient_user_id, title, body, revealed_to_party, created_at_ms
               FROM party_secrets
              WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| PartySecret {
            id: r.id,
            campaign_id: CampaignId(r.campaign_id),
            recipient_user_id: UserId(r.recipient_user_id),
            title: r.title,
            body: r.body,
            revealed_to_party: r.revealed_to_party,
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
            revealed_to_party: bool,
            created_at_ms: i64,
        }
        let rows = sqlx::query_as::<_, SecretRow>(
            "SELECT id, campaign_id, recipient_user_id, title, body, revealed_to_party, created_at_ms
               FROM party_secrets
              WHERE campaign_id = $1
              ORDER BY created_at_ms ASC",
        )
        .bind(&campaign_id.0)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| PartySecret {
                id: r.id,
                campaign_id: CampaignId(r.campaign_id),
                recipient_user_id: UserId(r.recipient_user_id),
                title: r.title,
                body: r.body,
                revealed_to_party: r.revealed_to_party,
                created_at_ms: to_u64(r.created_at_ms).unwrap_or(0),
            })
            .collect())
    }

    async fn mark_party_secret_revealed(&self, id: &str) -> Result<()> {
        sqlx::query("UPDATE party_secrets SET revealed_to_party = TRUE WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn set_chat_tags_enabled(&self, chat_id: i64, enabled: bool) -> Result<()> {
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query(
            "INSERT INTO bot_chats (chat_id, chat_type, status, added_at_ms, last_activity_ms, tags_enabled, changelog_enabled)
             VALUES ($1, 'unknown', 'active', $2, $2, $3, FALSE)
             ON CONFLICT (chat_id) DO UPDATE SET tags_enabled = EXCLUDED.tags_enabled",
        )
        .bind(chat_id)
        .bind(now)
        .bind(enabled)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn set_chat_illustrations_enabled(
        &self,
        chat_id: i64,
        enabled: Option<bool>,
    ) -> Result<()> {
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query(
            "INSERT INTO bot_chats (chat_id, chat_type, status, added_at_ms, last_activity_ms, illustrations_enabled, changelog_enabled)
             VALUES ($1, 'unknown', 'active', $2, $2, $3, FALSE)
             ON CONFLICT (chat_id) DO UPDATE SET illustrations_enabled = EXCLUDED.illustrations_enabled",
        )
        .bind(chat_id)
        .bind(now)
        .bind(enabled)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn set_chat_is_test(&self, chat_id: i64, is_test: bool) -> Result<()> {
        sqlx::query("UPDATE bot_chats SET is_test = $2 WHERE chat_id = $1")
            .bind(chat_id)
            .bind(is_test)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn clear_all_test_chats(&self) -> Result<()> {
        sqlx::query("UPDATE bot_chats SET is_test = FALSE WHERE is_test = TRUE")
            .execute(&self.pool)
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
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(&campaign_id.0)
            .execute(&mut *tx)
            .await?;
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM campaign_illustrations WHERE campaign_id = $1 AND slot_key = $2)",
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
            "SELECT COUNT(*) FROM campaign_illustrations WHERE campaign_id = $1",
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
             VALUES ($1, $2, $3, $4)",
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
        sqlx::query("DELETE FROM campaign_illustrations WHERE campaign_id = $1 AND slot_key = $2")
            .bind(&campaign_id.0)
            .bind(slot_key)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn count_campaign_illustrations(&self, campaign_id: &CampaignId) -> Result<u32> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM campaign_illustrations WHERE campaign_id = $1",
        )
        .bind(&campaign_id.0)
        .fetch_one(&self.pool)
        .await?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    async fn upsert_chat_member_tag(&self, rec: &ChatMemberTagRecord) -> Result<()> {
        sqlx::query(
            "INSERT INTO chat_member_tags (chat_id, user_id, original_tag, active_role_tag, updated_at_ms)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (chat_id, user_id) DO UPDATE SET
                active_role_tag = EXCLUDED.active_role_tag,
                updated_at_ms = EXCLUDED.updated_at_ms",
        )
        .bind(rec.chat_id)
        .bind(rec.user_id)
        .bind(&rec.original_tag)
        .bind(&rec.active_role_tag)
        .bind(to_i64(rec.updated_at_ms)?)
        .execute(&self.pool)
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
              WHERE chat_id = $1",
        )
        .bind(chat_id)
        .fetch_all(&self.pool)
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
        sqlx::query("DELETE FROM chat_member_tags WHERE chat_id = $1 AND user_id = $2")
            .bind(chat_id)
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn record_star_payment_idempotent(&self, payment: &StarPaymentRecord) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let res = sqlx::query(
            "INSERT INTO star_payments
                (telegram_payment_charge_id, user_id, chat_id, product_kind, amount_xtr, payload, refunded, created_at_ms)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (telegram_payment_charge_id) DO NOTHING",
        )
        .bind(&payment.telegram_payment_charge_id)
        .bind(payment.user_id)
        .bind(payment.chat_id)
        .bind(&payment.product_kind)
        .bind(payment.amount_xtr)
        .bind(&payment.payload)
        .bind(payment.refunded)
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
                 VALUES ($1, $2, $3, NULL, $4)
                 ON CONFLICT (chat_id) DO UPDATE SET
                    evening_credits = chat_entitlements.evening_credits + EXCLUDED.evening_credits,
                    saga_credits = chat_entitlements.saga_credits + EXCLUDED.saga_credits,
                    updated_at_ms = EXCLUDED.updated_at_ms",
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
        sqlx::query(
            "UPDATE star_payments SET refunded = TRUE WHERE telegram_payment_charge_id = $1",
        )
        .bind(charge_id)
        .execute(&self.pool)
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
              WHERE chat_id = $1",
        )
        .bind(chat_id)
        .fetch_optional(&self.pool)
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
        let now = chrono::Utc::now().timestamp_millis();
        let query = match mode {
            CampaignMode::Oneshot => return Ok(true),
            CampaignMode::Evening => {
                "UPDATE chat_entitlements
                    SET evening_credits = evening_credits - 1, updated_at_ms = $2
                  WHERE chat_id = $1 AND evening_credits > 0"
            }
            CampaignMode::Saga => {
                "UPDATE chat_entitlements
                    SET saga_credits = saga_credits - 1, updated_at_ms = $2
                  WHERE chat_id = $1 AND saga_credits > 0"
            }
        };
        let res = sqlx::query(query)
            .bind(chat_id)
            .bind(now)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected() == 1)
    }

    async fn count_chat_generated_oneshots_since(
        &self,
        chat_id: i64,
        since_ms: u64,
    ) -> Result<i64> {
        let cutoff = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(to_i64(since_ms)?)
            .unwrap_or_else(chrono::Utc::now);
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)
               FROM campaign_scenarios cs
               JOIN campaigns c ON c.id = cs.campaign_id
              WHERE c.telegram_chat_id = $1
                AND cs.scenario_id LIKE 'gen-%'
                AND cs.created_at >= $2",
        )
        .bind(chat_id)
        .bind(cutoff)
        .fetch_one(&self.pool)
        .await?;
        Ok(count)
    }

    async fn upsert_chat_byok(&self, rec: &ChatByokRecord) -> Result<()> {
        sqlx::query(
            "INSERT INTO chat_byok_keys
                (chat_id, aad_chat_id, owner_user_id, base_url, model_dm, model_router, encrypted_api_key, updated_at_ms)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (chat_id) DO UPDATE SET
                aad_chat_id = EXCLUDED.aad_chat_id,
                owner_user_id = EXCLUDED.owner_user_id,
                base_url = EXCLUDED.base_url,
                model_dm = EXCLUDED.model_dm,
                model_router = EXCLUDED.model_router,
                encrypted_api_key = EXCLUDED.encrypted_api_key,
                updated_at_ms = EXCLUDED.updated_at_ms",
        )
        .bind(rec.chat_id)
        .bind(rec.aad_chat_id)
        .bind(rec.owner_user_id)
        .bind(&rec.base_url)
        .bind(&rec.model_dm)
        .bind(&rec.model_router)
        .bind(&rec.encrypted_api_key)
        .bind(to_i64(rec.updated_at_ms)?)
        .execute(&self.pool)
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
              WHERE chat_id = $1",
        )
        .bind(chat_id)
        .fetch_optional(&self.pool)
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
        sqlx::query("DELETE FROM chat_byok_keys WHERE chat_id = $1")
            .bind(chat_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn set_chat_short_delivery(&self, chat_id: i64, enabled: bool) -> Result<()> {
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query(
            "INSERT INTO bot_chats (chat_id, chat_type, status, added_at_ms, last_activity_ms, short_delivery_enabled, changelog_enabled)
             VALUES ($1, 'unknown', 'active', $2, $2, $3, FALSE)
             ON CONFLICT (chat_id) DO UPDATE SET short_delivery_enabled = EXCLUDED.short_delivery_enabled",
        )
        .bind(chat_id)
        .bind(now)
        .bind(enabled)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn put_turn_record(&self, record: &crate::PublicTurnRecord) -> Result<()> {
        let res = sqlx::query(
            "INSERT INTO turn_records (id, campaign_id, turn_number, record_json, created_at_ms)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (id) DO UPDATE SET
                turn_number = EXCLUDED.turn_number,
                record_json = EXCLUDED.record_json,
                created_at_ms = EXCLUDED.created_at_ms
             WHERE turn_records.campaign_id = EXCLUDED.campaign_id",
        )
        .bind(&record.id)
        .bind(&record.campaign_id.0)
        .bind(to_i32(record.turn_number)?)
        .bind(safe_json(record)?)
        .bind(to_i64(record.created_at_ms)?)
        .execute(&self.pool)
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
            sqlx::query_as("SELECT campaign_id, record_json FROM turn_records WHERE id = $1")
                .bind(id)
                .fetch_optional(&self.pool)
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
            i32,
            bool,
            String,
            String,
            i64,
            i64,
        );
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT dedupe_key, campaign_id, source_id, event_kind, effect_key, recipient, reason,
                    created_chapter, expire_on_chapter_change, status, payload_json, created_at_ms, updated_at_ms
               FROM deferred_events
              WHERE campaign_id = $1 AND status = 'pending'
              ORDER BY created_at_ms ASC, dedupe_key ASC",
        )
        .bind(&campaign_id.0)
        .fetch_all(&self.pool)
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
                expire_on_chapter_change,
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
                SET status = 'delivered', updated_at_ms = $3
              WHERE campaign_id = $1 AND dedupe_key = $2 AND status = 'pending'",
        )
        .bind(&campaign_id.0)
        .bind(dedupe_key)
        .bind(to_i64(now_ms)?)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    async fn close(&self) -> Result<()> {
        self.pool.close().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use dnd_domain::memory::{EpistemicEntry, EpistemicStatus};
    use dnd_domain::model::{CombatMode, Locale, RulesetKind, TurnTriggerMode};
    use dnd_domain::window::{PlayerSlotState, WindowId, WindowKind, WindowStatus};

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn postgres_end_to_end_when_configured() {
        let Ok(url) = std::env::var("TEST_POSTGRES_URL") else {
            return;
        };
        let storage = PostgresStorage::new(&url).await.expect("connect postgres");
        storage.migrate().await.expect("migrate postgres");

        let cid = CampaignId(format!("pg-camp-{}", uuid::Uuid::new_v4()));
        let chat_id = i64::from(rand_chat_id());
        let campaign = Campaign {
            id: cid.clone(),
            telegram_chat_id: chat_id,
            telegram_thread_id: None,
            name: "PG Тестовая кампания".into(),
            settings: CampaignSettings {
                ruleset: RulesetKind::Srd2024,
                combat_mode: CombatMode::TheaterOfTheMind,
                turn_trigger: TurnTriggerMode::Explicit,
                locale: Locale::Ru,
                show_en_terms_hint: false,
                window_preset: dnd_domain::window::WindowPreset::Standard12h,
                campaign_mode: dnd_domain::model::CampaignMode::Oneshot,
                tone: dnd_domain::model::CampaignTone::Classic,
            },
            owner: UserId(10),
            members: BTreeMap::from([(UserId(10), CampaignRole::Owner)]),
            turn: TurnNumber(1),
            version: 1,
            initiative_order: Vec::new(),
            active_character: None,
        };

        let saved = storage.upsert_campaign(&campaign).await.expect("insert");
        assert_eq!(saved.version, 1);
        crate::assert_initial_delivery_part_survives_retry(
            &storage,
            &PendingDelivery {
                id: format!("scene-photo-{}", cid.0),
                campaign_id: cid.clone(),
                chat_id,
                thread_id: None,
                payload_json: serde_json::json!({}),
                attempts: 0,
                next_attempt_at_ms: 100,
                sent_parts: 0,
            },
        )
        .await;

        let tokens =
            ["scene_menu", "scene_stakes"].map(|kind| (uuid::Uuid::new_v4().to_string(), kind));
        for (token, kind) in &tokens {
            storage
                .put_ui_callback(&UiCallback {
                    token: token.clone(),
                    campaign_id: cid.clone(),
                    user_id: UserId(10),
                    action_kind: (*kind).into(),
                    payload: serde_json::json!({}),
                    expires_at_ms: 1_000,
                })
                .await
                .unwrap();
        }
        assert_eq!(
            storage.extend_window_callbacks(&cid, 9_000).await.unwrap(),
            2
        );
        for (token, _) in &tokens {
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

        let w1 = ActionWindow {
            id: WindowId(format!("pg-w-{}", uuid::Uuid::new_v4())),
            campaign_id: cid.clone(),
            scene_id: "tavern".into(),
            kind: WindowKind::Action,
            status: WindowStatus::Open,
            opens_at_ms: 1_000,
            deadline_ms: 5_000,
            version: 1,
            scoreboard_message_id: None,
            slots: BTreeMap::from([(UserId(10), PlayerSlotState::Pending)]),
            vote: None,
            closing_started_at_ms: None,
            resolve_attempts: 0,
            next_retry_at_ms: None,
            reminded_before_deadline: false,
        };
        storage.upsert_window(&w1).await.expect("open window");

        let mut w2 = w1.clone();
        w2.id = WindowId(format!("pg-w-{}", uuid::Uuid::new_v4()));
        assert!(matches!(
            storage.upsert_window(&w2).await.unwrap_err(),
            StorageError::WindowAlreadyOpen(_)
        ));

        let mut summary =
            EpisodeSummary::new(format!("pg-ep-{}", uuid::Uuid::new_v4()), cid.clone(), 1);
        summary.entries.push(EpistemicEntry::new(
            "e1",
            cid.clone(),
            EpistemicStatus::ObservedFact,
            "Герои вошли в таверну",
            TurnNumber(1),
        ));
        storage
            .save_episode_summary(&summary)
            .await
            .expect("save summary");
        let loaded = storage
            .get_latest_episode_summary(&cid)
            .await
            .expect("load summary")
            .expect("exists");
        assert_eq!(loaded.entries.len(), 1);

        storage
            .add_lore(&cid, "Таверна", "Красный дракон спит под холмом", false)
            .await
            .expect("add lore");
        let hits = storage
            .search_lore(&cid, "дракон", false)
            .await
            .expect("search lore");
        assert_eq!(hits.len(), 1);

        storage.ping().await.expect("pg ping");
        storage
            .upsert_bot_chat(
                campaign.telegram_chat_id,
                "supergroup",
                Some("PG Tavern"),
                "active",
                10_000,
            )
            .await
            .expect("upsert bot chat");
        storage
            .increment_chat_activity(campaign.telegram_chat_id, 1, 2, 3, 11_000)
            .await
            .expect("increment chat activity");
        let stats = storage
            .get_business_stats(12_000)
            .await
            .expect("business stats");
        assert!(stats.active_chats >= 1);
        assert!(stats.total_campaigns >= 1);

        let s = storage
            .get_chat_settings(campaign.telegram_chat_id)
            .await
            .expect("chat settings");
        assert_eq!(s.auto_cleanup_secs, 300);
        assert!(!s.changelog_enabled);
        storage
            .set_chat_changelog_enabled(campaign.telegram_chat_id, true)
            .await
            .expect("enable changelog");
        storage
            .set_chat_cleanup_secs(campaign.telegram_chat_id, 180)
            .await
            .expect("set cleanup");
        storage
            .mark_chat_changelog_announced(campaign.telegram_chat_id, "0.3.0")
            .await
            .expect("mark announced");
        let s2 = storage
            .get_chat_settings(campaign.telegram_chat_id)
            .await
            .expect("chat settings 2");
        assert_eq!(s2.auto_cleanup_secs, 180);
        assert!(s2.changelog_enabled);
        assert_eq!(s2.last_announced_version.as_deref(), Some("0.3.0"));
        storage
            .set_chat_changelog_enabled(campaign.telegram_chat_id, false)
            .await
            .expect("disable changelog");
        let s3 = storage
            .get_chat_settings(campaign.telegram_chat_id)
            .await
            .expect("chat settings 3");
        assert!(!s3.changelog_enabled);

        let mut next = campaign.clone();
        next.id = CampaignId(format!("pg-camp-{}", uuid::Uuid::new_v4()));
        let mut next_window = w2;
        next_window.campaign_id = next.id.clone();
        let hero = CharacterSheet::new(
            CharacterId(format!("pg-hero-{}", uuid::Uuid::new_v4())),
            next.id.clone(),
            next.owner,
            "Новый герой",
            10,
            12,
        );
        let scenario = dnd_domain::scenario::starter_oneshot_ashen_dawn();
        let mut invalid_window = next_window.clone();
        invalid_window.deadline_ms = u64::MAX;
        assert!(matches!(
            storage
                .create_oneshot(
                    &next,
                    &hero,
                    &invalid_window,
                    &scenario,
                    Some(&saved),
                    Some(&w1),
                )
                .await,
            Err(StorageError::OutOfRange(_))
        ));
        assert_eq!(
            storage.get_open_window(&cid).await.unwrap(),
            Some(w1.clone()),
        );
        assert!(storage.get_campaign(&next.id).await.unwrap().is_none());

        storage
            .create_oneshot(
                &next,
                &hero,
                &next_window,
                &scenario,
                Some(&saved),
                Some(&w1),
            )
            .await
            .expect("replace campaign");
        assert_eq!(
            storage.get_campaign_scenario(&next.id).await.unwrap(),
            Some(scenario),
        );
        assert_eq!(
            storage.get_campaign_by_chat(chat_id).await.unwrap(),
            Some(next.clone()),
        );
        assert_eq!(
            storage.get_open_window(&next.id).await.unwrap(),
            Some(next_window),
        );
        assert!(storage.get_open_window(&cid).await.unwrap().is_none());
        assert_eq!(storage.get_campaign(&cid).await.unwrap(), Some(saved));

        storage
            .set_chat_short_delivery(chat_id, false)
            .await
            .unwrap();
        assert!(
            !storage
                .get_chat_settings(chat_id)
                .await
                .unwrap()
                .short_delivery_enabled
        );
        let rec = crate::PublicTurnRecord {
            id: crate::turn_record_id(&WindowId("pg-rec-1".into())),
            campaign_id: cid.clone(),
            turn_number: 1,
            public_narration: "Проверка записи хода.".into(),
            next_scene_intro: None,
            roll_summaries: vec!["Торин: 1d20+2 [12] = 14 vs DC 13 (Успех)".into()],
            state_changes: vec![],
            is_campaign_finished: false,
            created_at_ms: 12_345,
        };
        storage.put_turn_record(&rec).await.unwrap();
        assert_eq!(storage.get_turn_record(&rec.id).await.unwrap(), Some(rec));
    }

    fn rand_chat_id() -> i32 {
        let bytes = *uuid::Uuid::new_v4().as_bytes();
        i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    }
}
