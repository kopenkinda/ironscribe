//! Storage layer for Ironscribe: interchangeable SQLite and PostgreSQL backends
//! behind one async [`Storage`] trait.

#[cfg(feature = "postgres")]
pub mod postgres;
#[cfg(feature = "sqlite")]
pub mod sqlite;

use std::sync::Arc;

use async_trait::async_trait;
use dnd_domain::event::{GameEvent, RecordedEvent, TurnSnapshot};
use dnd_domain::memory::EpisodeSummary;
use dnd_domain::model::{
    Campaign, CampaignId, CampaignMode, CampaignProjection, CharacterSheet, PartySecret, UserId,
};
use dnd_domain::window::{ActionWindow, WindowId, WindowKind, WindowStatus};
use serde::{Deserialize, Serialize};

pub type Result<T> = std::result::Result<T, StorageError>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiCallback {
    pub token: String,
    pub campaign_id: CampaignId,
    pub user_id: UserId,
    pub action_kind: String,
    pub payload: serde_json::Value,
    pub expires_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoreHit {
    pub id: i64,
    pub campaign_id: CampaignId,
    pub title: String,
    pub body: String,
    pub is_secret: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotChatRecord {
    pub chat_id: i64,
    pub chat_type: String,
    pub title: Option<String>,
    pub status: String,
    pub added_at_ms: u64,
    pub last_activity_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_at_ms: Option<u64>,
    pub turns_count: i64,
    pub rolls_count: i64,
    pub commands_count: i64,
    #[serde(default)]
    pub is_test: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CampaignStatRow {
    pub id: String,
    pub chat_id: i64,
    pub chat_title: Option<String>,
    pub name: String,
    pub turn: u32,
    pub members_count: usize,
    pub ruleset: String,
    pub updated_at: String,
    #[serde(default)]
    pub is_test: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BusinessStats {
    pub total_chats: i64,
    pub active_chats: i64,
    pub left_chats: i64,
    #[serde(default)]
    pub organic_active_chats: i64,
    #[serde(default)]
    pub test_active_chats: i64,
    pub chats_active_24h: i64,
    pub chats_active_7d: i64,
    #[serde(default)]
    pub organic_chats_active_24h: i64,
    #[serde(default)]
    pub organic_chats_active_7d: i64,
    pub chats_zero_turns: i64,
    #[serde(default)]
    pub organic_chats_zero_turns: i64,
    pub total_campaigns: i64,
    #[serde(default)]
    pub organic_campaigns: i64,
    pub open_windows: i64,
    pub outbox_pending: i64,
    #[serde(default)]
    pub outbox_dead: i64,
    pub total_characters: i64,
    pub total_events: i64,
    pub total_turns: i64,
    pub total_resolved_turns: i64,
    #[serde(default)]
    pub organic_resolved_turns: i64,
    pub total_rolls: i64,
    pub chats_truncated: bool,
    pub chats: Vec<BotChatRecord>,
    pub recent_campaigns: Vec<CampaignStatRow>,
    #[serde(default)]
    pub llm_usage_7d: Vec<LlmUsageRecord>,
}

/// Daily per-chat LLM usage counter for cost & quota calibration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LlmUsageRecord {
    pub chat_id: i64,
    #[serde(default)]
    pub chat_title: Option<String>,
    pub day_utc: String,
    pub model: String,
    pub stage: String,
    pub calls: i64,
    #[serde(default)]
    pub errors: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cached_tokens: i64,
    pub reasoning_tokens: i64,
    pub est_cost_micros: i64,
    #[serde(default)]
    pub is_test: bool,
}

const fn default_true() -> bool {
    true
}

/// Per-chat service settings (message cleanup TTL, release changelog announcements, role tags,
/// short delivery).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSettings {
    /// Auto-delete TTL in seconds for service messages (`0` disables auto-cleanup).
    pub auto_cleanup_secs: u64,
    /// Whether this chat receives automatic release announcements on bot upgrade.
    pub changelog_enabled: bool,
    /// Last release version announced to this chat, if any.
    pub last_announced_version: Option<String>,
    /// Whether opt-in Bot API 9.5+/10.5 member role tags are enabled for this chat.
    #[serde(default)]
    pub tags_enabled: bool,
    /// Whether compact v0.13.0 short delivery is enabled for this chat.
    #[serde(default = "default_true")]
    pub short_delivery_enabled: bool,
    /// Per-chat illustration override (`None` falls back to `ILLUSTRATED_CHAT_IDS` in groups).
    #[serde(default)]
    pub illustrations_enabled: Option<bool>,
}

/// Result of attempting to reserve a durable campaign illustration slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IllustrationClaim {
    Inserted,
    AlreadyClaimed,
    CapReached,
}

impl Default for ChatSettings {
    fn default() -> Self {
        Self {
            auto_cleanup_secs: 300,
            changelog_enabled: false,
            last_announced_version: None,
            tags_enabled: false,
            short_delivery_enabled: true,
            illustrations_enabled: None,
        }
    }
}

/// Saved original member tag and active role tag for restoring tags on `/tags off` or campaign end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMemberTagRecord {
    pub chat_id: i64,
    pub user_id: i64,
    pub original_tag: Option<String>,
    pub active_role_tag: Option<String>,
    pub updated_at_ms: u64,
}

/// Idempotent Telegram Stars (`XTR`) payment record keyed on `telegram_payment_charge_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StarPaymentRecord {
    pub telegram_payment_charge_id: String,
    pub user_id: i64,
    pub chat_id: i64,
    pub product_kind: String,
    pub amount_xtr: i32,
    pub payload: String,
    pub refunded: bool,
    pub created_at_ms: u64,
}

/// Per-chat purchased multi-act adventure credits and optional patron timestamp.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatEntitlements {
    pub chat_id: i64,
    pub evening_credits: i32,
    pub saga_credits: i32,
    pub patron_until_ms: Option<u64>,
    pub updated_at_ms: u64,
}

/// Encrypted BYOK OpenAI-compatible provider config scoped to one chat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatByokRecord {
    pub chat_id: i64,
    /// Original `chat_id` used to build the encryption AAD (preserved across supergroup migration).
    pub aad_chat_id: i64,
    pub owner_user_id: i64,
    pub base_url: String,
    pub model_dm: String,
    pub model_router: Option<String>,
    pub encrypted_api_key: String,
    pub updated_at_ms: u64,
}

/// An outgoing message queued for delivery to a chat (outbox row).
///
/// `id` is the window-scoped dedup key: enqueueing the same id twice is a
/// no-op. Rows are retried by the outbox sweeper until `mark_delivery_succeeded`
/// writes a `delivered` tombstone (pruned after retention); `mark_delivery_failed`
/// bumps `attempts` and reschedules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingDelivery {
    pub id: String,
    pub campaign_id: CampaignId,
    pub chat_id: i64,
    pub thread_id: Option<i32>,
    pub payload_json: serde_json::Value,
    pub attempts: u32,
    pub next_attempt_at_ms: u64,
    #[serde(default)]
    pub sent_parts: u32,
}

#[cfg(test)]
async fn assert_initial_delivery_part_survives_retry(
    storage: &dyn Storage,
    delivery: &PendingDelivery,
) {
    let id = &delivery.id;
    assert!(!storage.mark_first_delivery_part(id).await.unwrap());
    storage.enqueue_pending_delivery(delivery).await.unwrap();
    let (a, b) = tokio::join!(
        storage.mark_first_delivery_part(id),
        storage.mark_first_delivery_part(id),
    );
    assert_ne!(a.unwrap(), b.unwrap());
    let retry_at = delivery.next_attempt_at_ms + 1_000;
    storage.mark_delivery_failed(id, retry_at).await.unwrap();
    let retry = storage
        .claim_due_deliveries(retry_at, 60_000, 3, 500)
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.id == *id)
        .expect("retry row");
    assert_eq!(retry.sent_parts, 1);
    assert!(!storage.mark_first_delivery_part(id).await.unwrap());
    storage.mark_delivery_succeeded(id, retry_at).await.unwrap();
    assert!(!storage.mark_delivery_succeeded(id, retry_at).await.unwrap());
    assert!(!storage.mark_first_delivery_part(id).await.unwrap());
}

/// Durable player-allowed record of a resolved turn for the "Подробности" button (#37).
///
/// Security invariant: MUST never store `prompt_seed`, internal `scene_id`, or `PartySecret` bodies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicTurnRecord {
    pub id: String,
    pub campaign_id: CampaignId,
    pub turn_number: u32,
    pub public_narration: String,
    pub next_scene_intro: Option<String>,
    pub roll_summaries: Vec<String>,
    pub state_changes: Vec<String>,
    pub is_campaign_finished: bool,
    pub created_at_ms: u64,
}

/// Deterministic short ID (`<= 40` ASCII chars) safe for Telegram `callback_data` (`<= 64` bytes).
#[must_use]
pub fn turn_record_id(window_id: &WindowId) -> String {
    use sha2::{Digest as _, Sha256};

    if !window_id.0.is_empty()
        && window_id.0.len() <= 40
        && window_id
            .0
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return window_id.0.clone();
    }
    let digest = Sha256::digest(window_id.0.as_bytes());
    let mut out = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Deterministic 8-hex-char SHA-256 prefix for compact Telegram `callback_data` (`<= 64` bytes).
#[must_use]
pub fn short_window_hash(window_id: &str) -> String {
    use sha2::{Digest as _, Sha256};

    let digest = Sha256::digest(window_id.as_bytes());
    let mut out = String::with_capacity(8);
    for byte in &digest[..4] {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Durable deferred event queued for subsequent turns or crash recovery (#39).
///
/// Dedupe key combines campaign, source, effect, and recipient so retries and
/// duplicate deliveries can never grant the same reward or trigger the same event twice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeferredEventRecord {
    pub dedupe_key: String,
    pub campaign_id: CampaignId,
    pub source_id: String,
    pub event_kind: String,
    pub effect_key: String,
    pub recipient: String,
    pub reason: String,
    pub created_chapter: u32,
    pub expire_on_chapter_change: bool,
    pub status: String,
    pub payload_json: serde_json::Value,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// Deterministic SHA-256 hex dedupe key built from `(campaign_id, source_id, effect_key, recipient)`.
#[must_use]
pub fn deferred_event_dedupe_key(
    campaign_id: &CampaignId,
    source_id: &str,
    effect_key: &str,
    recipient: &str,
) -> String {
    use sha2::{Digest as _, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(campaign_id.0.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(source_id.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(effect_key.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(recipient.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Atomic commit bundle for closing a resolved window and opening the next one.
#[derive(Debug, Clone)]
pub struct TurnCommit {
    pub campaign_id: CampaignId,
    pub expected_campaign_version: i64,
    /// Closing window with its stored `version`; persisted as `Closed` with `version + 1`.
    pub closed_window: ActionWindow,
    /// Optional next window to insert as `Open` in the same transaction.
    pub next_window: Option<ActionWindow>,
    pub updated_characters: Vec<CharacterSheet>,
    pub events: Vec<(GameEvent, u64)>,
    pub snapshot: Option<TurnSnapshot>,
    pub episode_summary: Option<EpisodeSummary>,
    pub updated_scenario: Option<dnd_domain::scenario::ScenarioGraph>,
    pub updated_projection: Option<CampaignProjection>,
    pub turn_record: Option<PublicTurnRecord>,
    pub outbox_delivery: Option<PendingDelivery>,
    /// Deferred events persisted idempotently inside the same commit transaction (#39).
    pub deferred_events: Vec<DeferredEventRecord>,
    /// When advancing to a new chapter, expires pending chapter-scoped events (such as stale rest).
    pub prune_stale_rest_before_chapter: Option<u32>,
    pub advance_turn: bool,
}

#[derive(Debug, Clone)]
pub struct TurnCommitResult {
    pub campaign: Campaign,
    pub closed_window: ActionWindow,
    pub next_window: Option<ActionWindow>,
}

#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error("migration error: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),

    #[error("stored JSON decode error: {0}")]
    Decode(#[from] serde_json::Error),

    #[error(
        "campaign {campaign_id}: optimistic lock conflict (stored v{stored}, attempted v{attempted})"
    )]
    VersionConflict {
        campaign_id: String,
        stored: i64,
        attempted: i64,
    },

    #[error("campaign {0} not found")]
    CampaignNotFound(String),

    #[error("tenant isolation violation: entity {entity_id} belongs to another campaign")]
    TenantMismatch { entity_id: String },

    #[error("campaign {0} already has an open window")]
    WindowAlreadyOpen(String),

    #[error("the current oneshot changed; check the current party before trying again")]
    OneshotChanged,

    #[error("value {0} out of range for storage")]
    OutOfRange(i128),

    #[error("unsupported storage backend: {0}")]
    UnsupportedBackend(String),
}

#[async_trait]
pub trait Storage: Send + Sync {
    async fn migrate(&self) -> Result<()>;
    async fn upsert_campaign(&self, campaign: &Campaign) -> Result<Campaign>;
    /// Persist the whole startup before making the new campaign visible.
    async fn create_oneshot(
        &self,
        campaign: &Campaign,
        hero: &CharacterSheet,
        window: &ActionWindow,
        scenario: &dnd_domain::scenario::ScenarioGraph,
        previous: Option<&Campaign>,
        replaced: Option<&ActionWindow>,
    ) -> Result<()>;
    async fn get_campaign(&self, id: &CampaignId) -> Result<Option<Campaign>>;
    async fn get_campaign_by_chat(&self, chat_id: i64) -> Result<Option<Campaign>>;
    async fn migrate_chat_id(&self, id: &CampaignId, new_chat_id: i64) -> Result<()>;
    /// Atomically migrate all chat-scoped state (`campaigns`, `bot_chats`, `pending_deliveries`,
    /// `llm_usage_daily`) when Telegram upgrades a basic group into a supergroup.
    async fn migrate_chat(&self, old_chat_id: i64, new_chat_id: i64) -> Result<u64>;
    /// Atomically commit window close, sheet updates, events, snapshot, summary,
    /// campaign turn bump, optional next window, and optional outbox delivery.
    async fn commit_turn_resolution(&self, commit: &TurnCommit) -> Result<TurnCommitResult>;
    async fn upsert_character(&self, sheet: &CharacterSheet) -> Result<()>;
    async fn list_characters(&self, campaign_id: &CampaignId) -> Result<Vec<CharacterSheet>>;
    async fn append_event(&self, event: &GameEvent, at_ms: u64) -> Result<u64>;
    async fn list_events(
        &self,
        campaign_id: &CampaignId,
        after_seq: u64,
        limit: i64,
    ) -> Result<Vec<RecordedEvent>>;
    /// Returns up to `limit` most recent events for `campaign_id`, ordered ascending by `seq`.
    async fn list_recent_events(
        &self,
        campaign_id: &CampaignId,
        limit: i64,
    ) -> Result<Vec<RecordedEvent>>;
    async fn save_snapshot(&self, snapshot: &TurnSnapshot) -> Result<()>;
    async fn pop_latest_snapshot(&self, campaign_id: &CampaignId) -> Result<Option<TurnSnapshot>>;
    async fn add_lore(
        &self,
        campaign_id: &CampaignId,
        title: &str,
        body: &str,
        is_secret: bool,
    ) -> Result<i64>;
    async fn search_lore(
        &self,
        campaign_id: &CampaignId,
        query: &str,
        include_secret: bool,
    ) -> Result<Vec<LoreHit>>;
    async fn upsert_window(&self, window: &ActionWindow) -> Result<ActionWindow>;
    async fn get_open_window(&self, campaign_id: &CampaignId) -> Result<Option<ActionWindow>>;
    async fn get_last_closed_window(
        &self,
        campaign_id: &CampaignId,
    ) -> Result<Option<ActionWindow>>;
    /// Scene of the active window, or the latest completed window if play has stopped.
    async fn get_current_scene_id(&self, campaign_id: &CampaignId) -> Result<Option<String>>;
    async fn list_expired_open_windows(&self, now_ms: u64) -> Result<Vec<ActionWindow>>;
    /// Open windows whose deadline is within `(now_ms, now_ms + horizon_ms]` and not yet reminded.
    async fn list_windows_needing_reminder(
        &self,
        now_ms: u64,
        horizon_ms: u64,
    ) -> Result<Vec<ActionWindow>>;
    async fn close_open_windows_for_campaign(&self, campaign_id: &CampaignId) -> Result<u64>;
    /// Atomically mark an open window as reminded before deadline without overwriting slots.
    /// Returns `true` only if this call transitioned `reminded_before_deadline` from `false` to `true`.
    async fn mark_window_reminded(
        &self,
        campaign_id: &CampaignId,
        window_id: &WindowId,
    ) -> Result<bool>;
    /// Atomically update `scoreboard_message_id` on an active window without overwriting slots.
    async fn set_window_scoreboard_message(
        &self,
        campaign_id: &CampaignId,
        window_id: &WindowId,
        message_id: i32,
    ) -> Result<bool>;
    /// Clear persisted per-slot `stakes_message_id` on any active window (e.g. after chat migration).
    async fn clear_window_stakes_messages(&self, campaign_id: &CampaignId) -> Result<()>;
    async fn save_episode_summary(&self, summary: &EpisodeSummary) -> Result<()>;
    async fn get_latest_episode_summary(
        &self,
        campaign_id: &CampaignId,
    ) -> Result<Option<EpisodeSummary>>;
    async fn put_ui_callback(&self, cb: &UiCallback) -> Result<()>;
    /// Atomically inserts `cb` only if `cb.token` does not already exist.
    /// Returns `true` if inserted, `false` if a row with the same token already existed.
    async fn insert_ui_callback_if_absent(&self, cb: &UiCallback) -> Result<bool>;
    async fn get_ui_callback(&self, token: &str, now_ms: u64) -> Result<Option<UiCallback>>;
    async fn consume_ui_callback(
        &self,
        token: &str,
        user: UserId,
        expected_action_kind: &str,
        now_ms: u64,
    ) -> Result<Option<UiCallback>>;
    async fn extend_window_callbacks(
        &self,
        campaign_id: &CampaignId,
        new_expires_at_ms: u64,
    ) -> Result<u64>;
    async fn consume_oneshot_confirmation(
        &self,
        token: &str,
        user: UserId,
        now_ms: u64,
    ) -> Result<bool>;
    async fn prune_expired_callbacks(&self, now_ms: u64) -> Result<u64>;
    async fn ping(&self) -> Result<()>;
    async fn upsert_bot_chat(
        &self,
        chat_id: i64,
        chat_type: &str,
        title: Option<&str>,
        status: &str,
        now_ms: u64,
    ) -> Result<()>;
    async fn increment_chat_activity(
        &self,
        chat_id: i64,
        turns_delta: i64,
        rolls_delta: i64,
        commands_delta: i64,
        now_ms: u64,
    ) -> Result<()>;
    async fn get_business_stats(&self, now_ms: u64) -> Result<BusinessStats>;
    async fn get_chat_settings(&self, chat_id: i64) -> Result<ChatSettings>;
    async fn set_chat_cleanup_secs(&self, chat_id: i64, secs: u64) -> Result<()>;
    async fn set_chat_changelog_enabled(&self, chat_id: i64, enabled: bool) -> Result<()>;
    async fn set_chat_illustrations_enabled(
        &self,
        chat_id: i64,
        enabled: Option<bool>,
    ) -> Result<()>;

    /// Persist whether a chat belongs to internal/test traffic (`is_test`).
    /// Updates existing rows only so unvisited IDs never inflate `total_chats`.
    async fn set_chat_is_test(&self, chat_id: i64, is_test: bool) -> Result<()>;

    /// Reset `is_test` on all existing rows so removing an ID from `TEST_CHAT_IDS`
    /// returns it to the organic cohort on restart.
    async fn clear_all_test_chats(&self) -> Result<()>;
    /// Atomically claim a durable per-campaign illustration slot (`<= max_per_campaign`).
    /// Re-claiming an existing `slot_key` is idempotent (`AlreadyClaimed`).
    async fn try_claim_campaign_illustration(
        &self,
        campaign_id: &CampaignId,
        slot_key: &str,
        cover_key: &str,
        max_per_campaign: u32,
        now_ms: u64,
    ) -> Result<IllustrationClaim>;
    /// Release a previously claimed illustration slot after a hard API error.
    async fn release_campaign_illustration(
        &self,
        campaign_id: &CampaignId,
        slot_key: &str,
    ) -> Result<()>;
    async fn count_campaign_illustrations(&self, campaign_id: &CampaignId) -> Result<u32>;
    async fn set_campaign_thread_id(&self, id: &CampaignId, thread_id: Option<i32>) -> Result<()>;
    async fn set_chat_changelog_thread(&self, chat_id: i64, thread_id: Option<i32>) -> Result<()>;
    async fn list_chats_needing_changelog(
        &self,
        current_version: &str,
    ) -> Result<Vec<(i64, Option<i32>)>>;
    async fn mark_chat_left(&self, chat_id: i64) -> Result<()>;
    async fn mark_chat_changelog_announced(&self, chat_id: i64, version: &str) -> Result<()>;
    async fn enqueue_pending_delivery(&self, delivery: &PendingDelivery) -> Result<()>;
    async fn list_due_deliveries(
        &self,
        now_ms: u64,
        max_attempts: u32,
        limit: i64,
    ) -> Result<Vec<PendingDelivery>>;
    /// Atomically claim due pending deliveries by advancing their lease (`next_attempt_at_ms = now_ms + lease_ms`).
    async fn claim_due_deliveries(
        &self,
        now_ms: u64,
        lease_ms: u64,
        max_attempts: u32,
        limit: i64,
    ) -> Result<Vec<PendingDelivery>>;
    async fn mark_delivery_progress(&self, id: &str, sent_parts: u32) -> Result<()>;
    /// Records a sent primary card once. Only the successful caller may decorate that card.
    async fn mark_first_delivery_part(&self, id: &str) -> Result<bool>;
    /// Mark a pending delivery succeeded. Returns `true` only on the first `pending -> delivered` transition.
    async fn mark_delivery_succeeded(&self, id: &str, now_ms: u64) -> Result<bool>;
    async fn mark_delivery_failed(&self, id: &str, next_attempt_at_ms: u64) -> Result<()>;
    async fn mark_delivery_dead(&self, id: &str) -> Result<()>;
    async fn prune_delivered_outbox(&self, older_than_ms: u64) -> Result<u64>;
    async fn save_campaign_scenario(
        &self,
        campaign_id: &CampaignId,
        scenario: &dnd_domain::scenario::ScenarioGraph,
    ) -> Result<()>;
    async fn get_campaign_scenario(
        &self,
        campaign_id: &CampaignId,
    ) -> Result<Option<dnd_domain::scenario::ScenarioGraph>>;
    async fn list_recent_chat_scenarios(
        &self,
        chat_id: i64,
        limit: i64,
    ) -> Result<Vec<dnd_domain::scenario::ScenarioGraph>>;
    async fn record_llm_usage(&self, rec: &LlmUsageRecord) -> Result<()>;
    async fn get_llm_usage_summary(&self, days: i64) -> Result<Vec<LlmUsageRecord>>;
    async fn get_campaign_projection(
        &self,
        campaign_id: &CampaignId,
    ) -> Result<Option<CampaignProjection>>;
    async fn upsert_campaign_projection(
        &self,
        campaign_id: &CampaignId,
        projection: &CampaignProjection,
        updated_at_ms: u64,
    ) -> Result<()>;
    async fn save_party_secret(&self, secret: &PartySecret) -> Result<()>;
    async fn get_party_secret(&self, id: &str) -> Result<Option<PartySecret>>;
    async fn list_party_secrets(&self, campaign_id: &CampaignId) -> Result<Vec<PartySecret>>;
    async fn mark_party_secret_revealed(&self, id: &str) -> Result<()>;
    async fn set_chat_tags_enabled(&self, chat_id: i64, enabled: bool) -> Result<()>;
    async fn upsert_chat_member_tag(&self, rec: &ChatMemberTagRecord) -> Result<()>;
    async fn list_chat_member_tags(&self, chat_id: i64) -> Result<Vec<ChatMemberTagRecord>>;
    async fn delete_chat_member_tag(&self, chat_id: i64, user_id: i64) -> Result<()>;
    /// Atomically insert a Stars payment record keyed by `telegram_payment_charge_id` and grant
    /// its credits. Returns `true` if newly recorded, `false` if already processed.
    async fn record_star_payment_idempotent(&self, payment: &StarPaymentRecord) -> Result<bool>;
    async fn mark_star_payment_refunded(&self, charge_id: &str) -> Result<()>;
    async fn get_chat_entitlements(&self, chat_id: i64) -> Result<ChatEntitlements>;
    async fn consume_chat_credit(&self, chat_id: i64, mode: CampaignMode) -> Result<bool>;
    async fn count_chat_generated_oneshots_since(&self, chat_id: i64, since_ms: u64)
    -> Result<i64>;
    async fn upsert_chat_byok(&self, rec: &ChatByokRecord) -> Result<()>;
    async fn get_chat_byok(&self, chat_id: i64) -> Result<Option<ChatByokRecord>>;
    async fn delete_chat_byok(&self, chat_id: i64) -> Result<()>;
    async fn set_chat_short_delivery(&self, chat_id: i64, enabled: bool) -> Result<()>;
    async fn put_turn_record(&self, record: &PublicTurnRecord) -> Result<()>;
    async fn get_turn_record(&self, id: &str) -> Result<Option<PublicTurnRecord>>;
    async fn list_pending_deferred_events(
        &self,
        campaign_id: &CampaignId,
    ) -> Result<Vec<DeferredEventRecord>>;
    async fn mark_deferred_event_delivered(
        &self,
        campaign_id: &CampaignId,
        dedupe_key: &str,
        now_ms: u64,
    ) -> Result<bool>;
    /// Gracefully checkpoint (SQLite WAL truncate) and close database pools on shutdown.
    async fn close(&self) -> Result<()>;
}

pub async fn connect(backend: &str, database_url: &str) -> Result<Arc<dyn Storage>> {
    match backend {
        #[cfg(feature = "sqlite")]
        "sqlite" => Ok(Arc::new(sqlite::SqliteStorage::new(database_url).await?)),
        #[cfg(feature = "postgres")]
        "postgres" | "postgresql" => Ok(Arc::new(
            postgres::PostgresStorage::new(database_url).await?,
        )),
        other => Err(StorageError::UnsupportedBackend(other.to_owned())),
    }
}

pub(crate) fn to_u64(value: i64) -> Result<u64> {
    u64::try_from(value).map_err(|_| StorageError::OutOfRange(i128::from(value)))
}

pub(crate) fn to_i64(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|_| StorageError::OutOfRange(i128::from(value)))
}

pub(crate) fn to_i32(value: u32) -> Result<i32> {
    i32::try_from(value).map_err(|_| StorageError::OutOfRange(i128::from(value)))
}

pub(crate) const fn window_kind_str(kind: WindowKind) -> &'static str {
    match kind {
        WindowKind::Action => "action",
        WindowKind::Vote => "vote",
    }
}

pub(crate) const fn window_status_str(status: WindowStatus) -> &'static str {
    match status {
        WindowStatus::Open => "open",
        WindowStatus::Closing => "closing",
        WindowStatus::Closed => "closed",
    }
}

pub(crate) fn parse_window_status(raw: &str) -> Option<WindowStatus> {
    match raw {
        "open" => Some(WindowStatus::Open),
        "closing" => Some(WindowStatus::Closing),
        "closed" => Some(WindowStatus::Closed),
        _ => None,
    }
}

pub(crate) fn validate_turn_commit(commit: &TurnCommit) -> Result<()> {
    let cid = &commit.campaign_id;
    if &commit.closed_window.campaign_id != cid {
        return Err(StorageError::TenantMismatch {
            entity_id: commit.closed_window.id.0.clone(),
        });
    }
    if let Some(next) = &commit.next_window
        && &next.campaign_id != cid
    {
        return Err(StorageError::TenantMismatch {
            entity_id: next.id.0.clone(),
        });
    }
    for sheet in &commit.updated_characters {
        if &sheet.campaign_id != cid {
            return Err(StorageError::TenantMismatch {
                entity_id: sheet.id.0.clone(),
            });
        }
    }
    for (event, _) in &commit.events {
        if event.campaign_id() != cid {
            return Err(StorageError::TenantMismatch {
                entity_id: format!("event:{}", event.campaign_id().0),
            });
        }
    }
    if let Some(snapshot) = &commit.snapshot
        && &snapshot.campaign_id != cid
    {
        return Err(StorageError::TenantMismatch {
            entity_id: format!("snapshot:{}", snapshot.campaign_id.0),
        });
    }
    if let Some(summary) = &commit.episode_summary
        && &summary.campaign_id != cid
    {
        return Err(StorageError::TenantMismatch {
            entity_id: summary.id.clone(),
        });
    }
    if let Some(rec) = &commit.turn_record
        && &rec.campaign_id != cid
    {
        return Err(StorageError::TenantMismatch {
            entity_id: rec.id.clone(),
        });
    }
    if let Some(delivery) = &commit.outbox_delivery
        && &delivery.campaign_id != cid
    {
        return Err(StorageError::TenantMismatch {
            entity_id: delivery.id.clone(),
        });
    }
    for deferred in &commit.deferred_events {
        if &deferred.campaign_id != cid {
            return Err(StorageError::TenantMismatch {
                entity_id: deferred.dedupe_key.clone(),
            });
        }
        let expected_key = deferred_event_dedupe_key(
            &deferred.campaign_id,
            &deferred.source_id,
            &deferred.effect_key,
            &deferred.recipient,
        );
        if deferred.dedupe_key != expected_key {
            return Err(StorageError::TenantMismatch {
                entity_id: deferred.dedupe_key.clone(),
            });
        }
    }
    Ok(())
}

pub(crate) fn validate_create_oneshot(
    campaign: &Campaign,
    hero: &CharacterSheet,
    window: &ActionWindow,
    previous: Option<&Campaign>,
    replaced: Option<&ActionWindow>,
) -> Result<()> {
    if hero.campaign_id != campaign.id {
        return Err(StorageError::TenantMismatch {
            entity_id: hero.id.0.clone(),
        });
    }
    if window.campaign_id != campaign.id {
        return Err(StorageError::TenantMismatch {
            entity_id: window.id.0.clone(),
        });
    }
    if let Some(old) = replaced {
        let Some(prev) = previous else {
            return Err(StorageError::TenantMismatch {
                entity_id: old.id.0.clone(),
            });
        };
        if old.campaign_id != prev.id {
            return Err(StorageError::TenantMismatch {
                entity_id: old.id.0.clone(),
            });
        }
    }
    Ok(())
}

#[cfg(feature = "postgres")]
pub(crate) fn strip_nul_json(val: &mut serde_json::Value) {
    match val {
        serde_json::Value::String(s) => {
            if s.contains('\0') {
                *s = s.replace('\0', "");
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                strip_nul_json(item);
            }
        }
        serde_json::Value::Object(map) => {
            for v in map.values_mut() {
                strip_nul_json(v);
            }
        }
        _ => {}
    }
}

pub(crate) fn is_unique_violation(err: &sqlx::Error) -> bool {
    match err {
        sqlx::Error::Database(db) => {
            db.code().as_deref() == Some("23505")
                || db.message().to_ascii_lowercase().contains("unique")
        }
        _ => false,
    }
}

pub(crate) fn window_write_error(err: sqlx::Error, campaign_id: &CampaignId) -> StorageError {
    if is_unique_violation(&err) {
        StorageError::WindowAlreadyOpen(campaign_id.0.clone())
    } else {
        StorageError::Database(err)
    }
}
