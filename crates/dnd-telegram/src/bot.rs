//! Telegram adapter for Ironscribe v2: commands, reply-to-scene & DM actions,
//! short-token inline callbacks, fast lock + async turn resolution, hardened outbox,
//! deadline sweeper + reminders, group migration, and graceful long-polling runner.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::cleanup::{
    CleanupTracker, EPHEMERAL_ERROR_SECS, clear_inline_buttons, format_cleanup_duration,
    parse_cleanup_arg, set_disabled_result_button,
};
use crate::releases::{CURRENT_VERSION, announce_current_release, format_recent_changelog};
use crate::target::{
    ChatTarget, is_real_reply_to_bot, send_document_plain, send_photo_html, send_plain,
    send_text_html, send_text_html_reply,
};
use crate::{
    CB_NOOP_DISABLED, CB_PREFIX_ABILITY, CB_PREFIX_AID, CB_PREFIX_DETAILS, CB_PREFIX_DETAILS_PAGE,
    CB_PREFIX_FORMAT, CB_PREFIX_INSPIRATION, CB_PREFIX_JOIN, CB_PREFIX_PAY, CB_PREFIX_PERK,
    CB_PREFIX_REST, CB_PREFIX_RESTART_CANCEL, CB_PREFIX_RESTART_OK, CB_PREFIX_REVIVE,
    CB_PREFIX_ROLL, CB_PREFIX_SAFE, CB_PREFIX_SECRET, CB_PREFIX_SHARE_HERO, CB_PREFIX_SLOT_CANCEL,
    CB_PREFIX_SLOT_EDIT, CB_PREFIX_TONE, CB_PREFIX_VOTE, TgBot, observe_tg,
};

use dnd_domain::CampaignId;
use dnd_domain::event::GameEvent;
use dnd_domain::memory::EpistemicStatus;
use dnd_domain::model::{Ability, Campaign, CampaignTone, Condition, ItemStatus, UserId};
use dnd_domain::window::{PlayerSlotState, WindowId, WindowPreset};
use dnd_engine::coordinator::{EngineError, OneshotMode, SubmitOutcome, TurnCoordinator};
use dnd_rules::pregens::PregenArchetype;
use dnd_storage::{Storage, UiCallback};
use dnd_telemetry::{
    ChatTypeLabel, CommandLabel, MembershipEventLabel, Metrics, OutcomeLabel, UpdateKind,
    log_biz_event, redact_chat_id_for_log,
};
use serde_json::{Value, json};
use teloxide::dispatching::Dispatcher;
use teloxide::prelude::*;
use teloxide::types::{
    BotCommand, BotCommandScope, ChatAction, ChatId, ChatMemberUpdated, InlineKeyboardButton,
    InlineKeyboardMarkup, MessageId, ParseMode, ReactionType,
};
use teloxide::utils::command::BotCommands;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;
use uuid::Uuid;

use crate::delivery::{
    callback_expiry_for_window, deadline_sweeper, send_active_oneshot, send_started_oneshot,
    spawn_window_resolution,
};
use crate::render::{
    GENERATION_PROGRESS_QUIPS, GROUP_JOIN_WELCOME, INFO_NEW_PICKER_CALLBACK, INFO_RULES_CALLBACK,
    WELCOME_GROUP, WELCOME_PRIVATE, archetype_label_ru, condition_label_ru, extract_natural_d20,
    format_billing_exhausted_html, format_generation_progress, format_hero_card, format_scoreboard,
    format_stakes_card, format_summary, format_waiting_summary, friendly_error_message,
    is_billing_exhausted_str, kind_label, pack_html_blocks, parse_join_archetype, rules_guide_html,
    sanitize_donate_url, scene_map, v012_callback_alert, welcome_keyboard,
};
pub use crate::render::{
    chunk_message, escape_html, render_dm_html, render_dm_html_chunks, utf16_len,
};
pub(crate) use crate::render::{fmt_msk, without_turn_invitation};

pub(crate) const CALLBACK_TTL_MS: u64 = 12 * 60 * 60 * 1000;
pub(crate) const CALLBACK_GRACE_MS: u64 = 15 * 60 * 1000;
pub(crate) const ONESHOT_CONFIRM_TTL_MS: u64 = 5 * 60 * 1000;
const CANCEL_ONESHOT_PREFIX: &str = "cancel-oneshot:";
pub(crate) const SWEEP_INTERVAL_MS: u64 = 30_000;
pub(crate) const REMINDER_HORIZON_MS: u64 = 60 * 60 * 1000;
pub(crate) const OUTBOX_TOMBSTONE_TTL_MS: u64 = 7 * 24 * 60 * 60 * 1000;
pub(crate) const TELEGRAM_MAX_UTF16: usize = 3_900;
const MAX_ACTION_CHARS: usize = 1_500;
pub(crate) const MAX_STATUS_PREVIEW_CHARS: usize = 80;
pub(crate) const MAX_DELIVERY_ATTEMPTS: u32 = 10;
pub(crate) const DELIVERY_RETRY_BASE_MS: u64 = 30_000;
pub(crate) const DELIVERY_CLAIM_LEASE_MS: u64 = 60_000;
const ANONYMOUS_ADMIN_BOT_ID: u64 = 1_087_968_824;

#[allow(unreachable_code)]
mod commands {
    use teloxide::utils::command::BotCommands;

    #[derive(BotCommands, Clone)]
    #[command(rename_rule = "snake_case")]
    pub enum Command {
        #[command(description = "приветствие и быстрый старт")]
        Start(String),
        #[command(description = "правила игры и команды")]
        Help,
        #[command(description = "правила игры простым языком")]
        Rules,
        #[command(description = "новое приключение (можно указать тему или старт)")]
        NewOneshot(String),
        #[command(description = "вступить в игру или выбрать класс")]
        Join(String),
        #[command(description = "карточка вашего героя (HP, AC, характеристики, снаряжение)")]
        Hero,
        #[command(description = "переименовать вашего героя")]
        Rename(String),
        #[command(description = "поставить героя на паузу")]
        Pause,
        #[command(description = "вернуться в игру и узнать новости")]
        Resume,
        #[command(description = "кто сходил и сколько времени осталось")]
        Status,
        #[command(description = "короткая сводка прошлых событий")]
        Summary,
        #[command(description = "карта текущей сцены")]
        Map,
        #[command(description = "продлить срок хода (+6ч)")]
        Extend,
        #[command(description = "скачать историю партии")]
        Export,
        #[command(description = "автоуборка служебных сообщений (/cleanup 300 или /cleanup выкл)")]
        Cleanup(String),
        #[command(description = "последние обновления бота")]
        Changelog,
        #[command(description = "вкл/выкл анонсы обновлений в чате")]
        ChangelogPost,
        #[command(description = "статус анонсов обновлений")]
        ChangelogStatus,
        #[command(description = "привязать партию к текущему топику")]
        Topic,
        #[command(description = "устроить короткий или долгий привал")]
        Rest,
        #[command(description = "вкл/выкл ролевые теги участников (/tags on|off)")]
        Tags(String),
        #[command(description = "поддержать проект или купить кредиты Stars")]
        Donate,
        #[command(
            rename = "paysupport",
            description = "поддержка по оплате Telegram Stars"
        )]
        PaySupport,
        #[command(description = "условия использования бота")]
        Terms,
        #[command(description = "настроить свой API-ключ (только в личке)")]
        Byok(String),
        #[command(description = "возврат оплаты Stars (только администратор)")]
        Refund(String),
        #[command(description = "короткая подача постов (/brief on|off)")]
        Brief(String),
        #[command(description = "иллюстрации для чата (/illustrations on|off|default)")]
        Illustrations(String),
    }
}

pub use commands::Command;

const BILLING_ALERT_COOLDOWN_MS: u64 = 30 * 60 * 1_000;
const DEAD_OUTBOX_ALERT_COOLDOWN_MS: u64 = 15 * 60 * 1_000;

pub(crate) struct TaskDrain {
    tx: std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<()>>>,
    rx: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<()>>>,
    cancel: CancellationToken,
}

impl TaskDrain {
    fn new() -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            tx: std::sync::Mutex::new(Some(tx)),
            rx: Mutex::new(Some(rx)),
            cancel: CancellationToken::new(),
        }
    }

    pub(crate) fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    #[cfg(test)]
    pub(crate) fn cancel(&self) {
        self.cancel.cancel();
    }

    pub(crate) fn spawn<F>(&self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let permit = self.tx.lock().ok().and_then(|g| g.clone());
        tokio::spawn(async move {
            let _permit = permit;
            fut.await;
        });
    }

    async fn close_and_wait(&self, max_wait: Duration) {
        self.cancel.cancel();
        if let Ok(mut g) = self.tx.lock() {
            g.take();
        }
        if let Some(mut rx) = self.rx.lock().await.take() {
            let _ = tokio::time::timeout(max_wait, rx.recv()).await;
        }
    }
}

struct GenerationChatGuard {
    chats: Arc<std::sync::Mutex<HashSet<i64>>>,
    chat_id: i64,
}

impl Drop for GenerationChatGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.chats.lock() {
            guard.remove(&self.chat_id);
        }
    }
}

type ServiceMessageRing = (VecDeque<(i64, i32)>, HashSet<(i64, i32)>);

pub struct BotContext {
    pub coordinator: Arc<TurnCoordinator>,
    pub metrics: Arc<Metrics>,
    pub cleanup: Arc<CleanupTracker>,
    pub stakes_messages: Mutex<HashMap<(CampaignId, UserId, WindowId), MessageId>>,
    /// Tracks latest Bot API 10.5 `EphemeralMessageId` per `(chat_id, user_id, panel_kind)`.
    pub ephemeral_panels: crate::private_delivery::EphemeralPanelTracker,
    service_messages: Mutex<ServiceMessageRing>,
    resolving_campaigns: Mutex<HashMap<CampaignId, Arc<Mutex<()>>>>,
    generating_chats: Arc<std::sync::Mutex<HashSet<i64>>>,
    pub(crate) tasks: TaskDrain,
    bot_id: OnceLock<teloxide::types::UserId>,
    bot_username: OnceLock<String>,
    /// Optional validated HTTP(S) donation URL shown on billing exhaustion and `/start` / `/rules`.
    pub donate_url: Option<String>,
    /// Optional Telegram chat/topic for admin alerts (e.g. LLM balance/quota exhausted or dead outbox).
    pub admin_alert_target: Option<ChatTarget>,
    /// Disabled-by-default Telegram Stars (`XTR`) & BYOK config.
    pub monetization: crate::v012::MonetizationConfig,
    /// Global switch for compact v0.13.0 short delivery (`SHORT_DELIVERY_ENABLED`).
    pub short_delivery_enabled: bool,
    pub(crate) illustrations: Arc<crate::illustrations::IllustrationCatalog>,
    /// Opt-in Bot API 10.5 Rich Messages (`TableSpec`) for `/status` (`RICH_MESSAGES_ENABLED`).
    pub rich_messages_enabled: bool,
    last_billing_alert_ms: AtomicU64,
    last_dead_outbox_alert_ms: AtomicU64,
    join_prompt_last_ms: Mutex<HashMap<i64, u64>>,
}

impl BotContext {
    #[must_use]
    pub fn new(coordinator: Arc<TurnCoordinator>, metrics: Arc<Metrics>) -> Self {
        Self {
            coordinator,
            metrics,
            cleanup: Arc::new(CleanupTracker::new()),
            stakes_messages: Mutex::new(HashMap::new()),
            ephemeral_panels: crate::private_delivery::EphemeralPanelTracker::new(),
            service_messages: Mutex::new((VecDeque::new(), HashSet::new())),
            resolving_campaigns: Mutex::new(HashMap::new()),
            generating_chats: Arc::new(std::sync::Mutex::new(HashSet::new())),
            tasks: TaskDrain::new(),
            bot_id: OnceLock::new(),
            bot_username: OnceLock::new(),
            donate_url: None,
            admin_alert_target: None,
            monetization: crate::v012::MonetizationConfig::default(),
            short_delivery_enabled: true,
            illustrations: Arc::new(crate::illustrations::IllustrationCatalog::default()),
            rich_messages_enabled: false,
            last_billing_alert_ms: AtomicU64::new(0),
            last_dead_outbox_alert_ms: AtomicU64::new(0),
            join_prompt_last_ms: Mutex::new(HashMap::new()),
        }
    }

    #[must_use]
    pub fn with_short_delivery_enabled(mut self, enabled: bool) -> Self {
        self.short_delivery_enabled = enabled;
        self
    }

    #[must_use]
    pub fn with_illustrated_chats(mut self, chats: Vec<i64>) -> Self {
        let mut catalog = crate::illustrations::IllustrationCatalog::default();
        catalog.chats = chats.into_iter().collect();
        catalog
            .live_chats
            .clone_from(&self.illustrations.live_chats);
        catalog
            .image_generator
            .clone_from(&self.illustrations.image_generator);
        self.illustrations = Arc::new(catalog);
        self
    }

    #[must_use]
    pub fn with_live_illustrated_chats(mut self, chats: Vec<i64>) -> Self {
        let mut catalog = crate::illustrations::IllustrationCatalog::default();
        catalog.chats.clone_from(&self.illustrations.chats);
        catalog.live_chats = chats.into_iter().collect();
        catalog
            .image_generator
            .clone_from(&self.illustrations.image_generator);
        self.illustrations = Arc::new(catalog);
        self
    }

    #[must_use]
    pub fn with_image_generator(
        mut self,
        generator: Arc<dyn dnd_ai::provider::ImageGenerator>,
        model: String,
    ) -> Self {
        let mut catalog = crate::illustrations::IllustrationCatalog::default();
        catalog.chats.clone_from(&self.illustrations.chats);
        catalog
            .live_chats
            .clone_from(&self.illustrations.live_chats);
        catalog.image_generator = Some((generator, model));
        self.illustrations = Arc::new(catalog);
        self
    }

    #[must_use]
    pub fn with_rich_messages_enabled(mut self, enabled: bool) -> Self {
        self.rich_messages_enabled = enabled;
        self
    }

    #[must_use]
    pub fn with_monetization(mut self, cfg: crate::v012::MonetizationConfig) -> Self {
        self.monetization = cfg;
        self
    }

    fn set_bot_username(&self, username: String) {
        let _ = self.bot_username.set(username);
    }

    fn bot_username(&self) -> Option<&str> {
        self.bot_username.get().map(String::as_str)
    }

    #[must_use]
    pub fn with_donate_url(mut self, url: Option<String>) -> Self {
        self.donate_url = sanitize_donate_url(url);
        self
    }

    #[must_use]
    pub fn with_admin_alert_target(mut self, chat_id: Option<i64>, thread_id: Option<i32>) -> Self {
        self.admin_alert_target = chat_id.map(|cid| ChatTarget::from_db(cid, thread_id));
        self
    }

    fn set_bot_id(&self, id: teloxide::types::UserId) {
        let _ = self.bot_id.set(id);
    }

    pub(crate) fn bot_id(&self) -> Option<teloxide::types::UserId> {
        self.bot_id.get().copied()
    }

    fn try_begin_generation(&self, chat_id: i64) -> Option<GenerationChatGuard> {
        let mut guard = self.generating_chats.lock().ok()?;
        if guard.insert(chat_id) {
            Some(GenerationChatGuard {
                chats: Arc::clone(&self.generating_chats),
                chat_id,
            })
        } else {
            None
        }
    }

    async fn track_service_message(&self, chat: ChatId, msg_id: MessageId) {
        let mut guard = self.service_messages.lock().await;
        let key = (chat.0, msg_id.0);
        if guard.1.insert(key) {
            guard.0.push_back(key);
            while guard.0.len() > 2048 {
                if let Some(oldest) = guard.0.pop_front() {
                    guard.1.remove(&oldest);
                }
            }
        }
    }

    async fn is_service_message(&self, chat: ChatId, msg_id: MessageId) -> bool {
        self.service_messages
            .lock()
            .await
            .1
            .contains(&(chat.0, msg_id.0))
    }

    pub(crate) async fn campaign_resolve_lock(&self, campaign_id: &CampaignId) -> Arc<Mutex<()>> {
        let mut map = self.resolving_campaigns.lock().await;
        if map.len() >= 512 {
            map.retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        Arc::clone(
            map.entry(campaign_id.clone())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    fn claim_billing_alert_slot(&self, now: u64) -> Option<u64> {
        let prev = self.last_billing_alert_ms.load(Ordering::Relaxed);
        if prev != 0 && now.saturating_sub(prev) < BILLING_ALERT_COOLDOWN_MS {
            return None;
        }
        self.last_billing_alert_ms
            .compare_exchange(prev, now, Ordering::SeqCst, Ordering::Relaxed)
            .ok()
            .map(|_| prev)
    }

    fn rollback_billing_alert_slot(&self, prev: u64) {
        self.last_billing_alert_ms.store(prev, Ordering::SeqCst);
    }

    fn claim_dead_outbox_alert_slot(&self, now: u64) -> Option<u64> {
        let prev = self.last_dead_outbox_alert_ms.load(Ordering::Relaxed);
        if prev != 0 && now.saturating_sub(prev) < DEAD_OUTBOX_ALERT_COOLDOWN_MS {
            return None;
        }
        self.last_dead_outbox_alert_ms
            .compare_exchange(prev, now, Ordering::SeqCst, Ordering::Relaxed)
            .ok()
            .map(|_| prev)
    }

    fn rollback_dead_outbox_alert_slot(&self, prev: u64) {
        self.last_dead_outbox_alert_ms.store(prev, Ordering::SeqCst);
    }
}

pub(crate) struct TypingGuard {
    handle: tokio::task::JoinHandle<()>,
}

impl TypingGuard {
    pub(crate) fn start(bot: &TgBot, target: ChatTarget, metrics: Arc<Metrics>) -> Self {
        let bot = bot.clone();
        let handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(4));
            for _ in 0..35 {
                interval.tick().await;
                let mut req = bot.send_chat_action(target.chat_id, ChatAction::Typing);
                if let Some(thread_id) = target.thread_id {
                    req = req.message_thread_id(thread_id);
                }
                let _ = observe_tg(&metrics, "sendChatAction", req.send()).await;
            }
        });
        Self { handle }
    }
}

impl Drop for TypingGuard {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

pub(crate) async fn schedule_service_cleanup(
    bot: &TgBot,
    ctx: &BotContext,
    chat: ChatId,
    msg_id: MessageId,
) {
    ctx.track_service_message(chat, msg_id).await;
    let secs = match ctx.coordinator.storage.get_chat_settings(chat.0).await {
        Ok(s) => s.auto_cleanup_secs,
        Err(err) => {
            tracing::debug!(
                chat_id = redact_chat_id_for_log(chat.0),
                error = %err,
                "get_chat_settings failed; skipping service auto-cleanup"
            );
            return;
        }
    };
    if secs > 0 {
        ctx.cleanup
            .schedule_delete(
                bot.clone(),
                ctx.metrics.clone(),
                chat,
                msg_id,
                Duration::from_secs(secs),
            )
            .await;
    }
}

pub(crate) async fn schedule_error_cleanup(
    bot: &TgBot,
    ctx: &BotContext,
    chat: ChatId,
    msg_id: MessageId,
) {
    ctx.track_service_message(chat, msg_id).await;
    let chat_secs = match ctx.coordinator.storage.get_chat_settings(chat.0).await {
        Ok(s) => s.auto_cleanup_secs,
        Err(err) => {
            tracing::debug!(
                chat_id = redact_chat_id_for_log(chat.0),
                error = %err,
                "get_chat_settings failed; skipping error auto-cleanup"
            );
            return;
        }
    };
    if chat_secs > 0 {
        let secs = chat_secs.min(EPHEMERAL_ERROR_SECS);
        ctx.cleanup
            .schedule_delete(
                bot.clone(),
                ctx.metrics.clone(),
                chat,
                msg_id,
                Duration::from_secs(secs),
            )
            .await;
    }
}

/// True ONLY when an anonymous group admin posts as this exact group (`sender_chat == chat` AND
/// Telegram's anonymous admin proxy user `1087968824`), preventing linked-channel privilege escalation.
fn is_anonymous_group_admin(msg: &Message) -> bool {
    if msg.chat.is_private() {
        return false;
    }
    msg.sender_chat
        .as_ref()
        .is_some_and(|sc| sc.id == msg.chat.id)
        && msg
            .from
            .as_ref()
            .is_some_and(|u| u.id.0 == ANONYMOUS_ADMIN_BOT_ID)
}

/// True for any non-personal group sender (anonymous admin or send-as-channel) that cannot own a hero.
fn is_non_personal_group_sender(msg: &Message) -> bool {
    if msg.chat.is_private() {
        return false;
    }
    msg.sender_chat.is_some()
        || msg
            .from
            .as_ref()
            .is_some_and(|u| u.id.0 == ANONYMOUS_ADMIN_BOT_ID)
}

async fn is_chat_admin(
    bot: &TgBot,
    metrics: &Metrics,
    msg: &Message,
    user_id: teloxide::types::UserId,
) -> bool {
    if msg.chat.is_private() || is_anonymous_group_admin(msg) {
        return true;
    }
    observe_tg(
        metrics,
        "getChatMember",
        bot.get_chat_member(msg.chat.id, user_id).send(),
    )
    .await
    .is_ok_and(|member| member.is_privileged())
}

fn chat_meta(chat: &teloxide::types::Chat) -> (ChatTypeLabel, &'static str, Option<&str>) {
    if chat.is_private() {
        (ChatTypeLabel::Private, "private", chat.username())
    } else if chat.is_supergroup() {
        (ChatTypeLabel::Supergroup, "supergroup", chat.title())
    } else if chat.is_group() {
        (ChatTypeLabel::Group, "group", chat.title())
    } else {
        (ChatTypeLabel::Channel, "channel", chat.title())
    }
}

pub(crate) const fn should_record_slot_started(
    is_edit: bool,
    existing_msg: bool,
    action_rev: u32,
) -> bool {
    !is_edit && !existing_msg && action_rev == 1
}

pub(crate) async fn unfinished_paused_campaign_party(
    storage: &Arc<dyn dnd_storage::Storage>,
    chat_id: i64,
) -> Option<(CampaignId, dnd_telemetry::PartySizeLabel)> {
    let prev = storage.get_campaign_by_chat(chat_id).await.ok()??;
    if storage.get_open_window(&prev.id).await.ok()?.is_some() {
        return None;
    }
    let recent = storage.list_recent_events(&prev.id, 50).await.ok()?;
    if recent.iter().any(|ev| {
        matches!(
            ev.event,
            dnd_domain::event::GameEvent::CampaignFinished { .. }
        )
    }) {
        return None;
    }
    if let Ok(chars) = storage.list_characters(&prev.id).await
        && !chars.is_empty()
        && chars.iter().all(|c| c.hp_current <= 0)
    {
        return None;
    }
    Some((
        prev.id,
        dnd_telemetry::PartySizeLabel::from_count(prev.members.len()),
    ))
}

const fn cmd_label(cmd: &Command) -> CommandLabel {
    match cmd {
        Command::Start(_) => CommandLabel::Start,
        Command::Help => CommandLabel::Help,
        Command::Rules => CommandLabel::Rules,
        Command::NewOneshot(_) => CommandLabel::NewOneshot,
        Command::Join(_) => CommandLabel::Join,
        Command::Hero => CommandLabel::Hero,
        Command::Rename(_) => CommandLabel::Rename,
        Command::Pause => CommandLabel::Pause,
        Command::Resume => CommandLabel::Resume,
        Command::Status => CommandLabel::Status,
        Command::Summary => CommandLabel::Summary,
        Command::Map => CommandLabel::Map,
        Command::Extend => CommandLabel::Extend,
        Command::Export => CommandLabel::Export,
        Command::Cleanup(_) => CommandLabel::Cleanup,
        Command::Changelog => CommandLabel::Changelog,
        Command::ChangelogPost => CommandLabel::ChangelogPost,
        Command::ChangelogStatus => CommandLabel::ChangelogStatus,
        Command::Topic => CommandLabel::Topic,
        Command::Rest => CommandLabel::Rest,
        Command::Tags(_) => CommandLabel::Tags,
        Command::Donate => CommandLabel::Donate,
        Command::PaySupport => CommandLabel::PaySupport,
        Command::Terms => CommandLabel::Terms,
        Command::Byok(_) => CommandLabel::Byok,
        Command::Refund(_) => CommandLabel::Refund,
        Command::Brief(_) => CommandLabel::Brief,
        Command::Illustrations(_) => CommandLabel::Illustrations,
    }
}

pub(crate) async fn maybe_notify_admin_billing_exhausted(
    bot: &TgBot,
    ctx: &BotContext,
    origin: ChatTarget,
    raw_err: &str,
) {
    let Some(admin_target) = ctx.admin_alert_target else {
        return;
    };
    let Some(prev_slot) = ctx.claim_billing_alert_slot(now_ms()) else {
        return;
    };
    let snippet: String = dnd_ai::openai::redact_secrets_in_text(raw_err)
        .chars()
        .take(240)
        .collect();
    let mut alert = format!(
        "<b>Ironscribe: закончился баланс или квота LLM API</b>\n\
         Модели: DM=<code>{}</code>, Router=<code>{}</code>\n\
         Чат: <code>{}</code>\n\
         Ответ API: <code>{}</code>",
        escape_html(&ctx.coordinator.dm_model),
        escape_html(&ctx.coordinator.router_model),
        origin.chat_id.0,
        escape_html(&snippet),
    );
    if let Some(url) = ctx.donate_url.as_deref() {
        let _ = write!(
            alert,
            "\nСсылка на донаты в чате: <a href=\"{0}\">{0}</a>",
            escape_html(url)
        );
    }
    if let Err(err) = send_text_html(bot, &ctx.metrics, admin_target, &alert, None).await {
        ctx.rollback_billing_alert_slot(prev_slot);
        tracing::warn!(error = %err, "failed to send admin billing alert");
    }
}

pub(crate) async fn maybe_notify_admin_dead_outbox(
    bot: &TgBot,
    ctx: &BotContext,
    delivery_id: &str,
    chat_id: i64,
    raw_err: &str,
) {
    let Some(admin_target) = ctx.admin_alert_target else {
        return;
    };
    let Some(prev_slot) = ctx.claim_dead_outbox_alert_slot(now_ms()) else {
        return;
    };
    let snippet: String = dnd_ai::openai::redact_secrets_in_text(raw_err)
        .chars()
        .take(240)
        .collect();
    let alert = format!(
        "<b>Ironscribe: доставка итога хода переведена в dead-letter</b>\n\
         Outbox ID: <code>{}</code>\n\
         Чат: <code>{}</code>\n\
         Последняя ошибка: <code>{}</code>",
        escape_html(delivery_id),
        chat_id,
        escape_html(&snippet),
    );
    if let Err(err) = send_text_html(bot, &ctx.metrics, admin_target, &alert, None).await {
        ctx.rollback_dead_outbox_alert_slot(prev_slot);
        tracing::warn!(error = %err, "failed to send admin dead-outbox alert");
    }
}

pub(crate) async fn report_error_with_ctx<E: std::fmt::Display>(
    bot: &TgBot,
    target: ChatTarget,
    ctx: &BotContext,
    err: E,
) -> ResponseResult<()> {
    let raw = dnd_ai::openai::redact_secrets_in_text(&err.to_string());
    tracing::warn!("bot error: {raw}");
    if is_billing_exhausted_str(&raw) {
        let html = format_billing_exhausted_html(
            ctx.donate_url.as_deref(),
            ctx.admin_alert_target.is_some(),
        );
        let _ = send_text_html(bot, &ctx.metrics, target, &html, None).await;
        maybe_notify_admin_billing_exhausted(bot, ctx, target, &raw).await;
        return Ok(());
    }
    if let Ok(sent) = send_text_html(
        bot,
        &ctx.metrics,
        target,
        friendly_error_message(&raw),
        None,
    )
    .await
    {
        schedule_error_cleanup(bot, ctx, target.chat_id, sent.id).await;
    }
    Ok(())
}

macro_rules! try_or_report {
    ($res:expr, $bot:expr, $target:expr, $ctx:expr) => {
        match $res {
            Ok(value) => value,
            Err(err) => return report_error_with_ctx(&$bot, $target, &$ctx, err).await,
        }
    };
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

fn to_domain_user(tg_user_id: u64) -> UserId {
    UserId(i64::try_from(tg_user_id).unwrap_or(0))
}

pub(crate) fn short_token() -> String {
    let raw = Uuid::new_v4().simple().to_string();
    raw[..16].to_string()
}

pub(crate) async fn load_player_names(
    ctx: &BotContext,
    campaign_id: &CampaignId,
) -> HashMap<UserId, String> {
    ctx.coordinator
        .storage
        .list_characters(campaign_id)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|c| (c.owner, c.name))
        .collect()
}

pub(crate) async fn send_html_chunks(
    bot: &TgBot,
    metrics: &Metrics,
    target: ChatTarget,
    chunks: &[String],
    last_keyboard: Option<InlineKeyboardMarkup>,
    reply_to_first: Option<MessageId>,
) -> ResponseResult<Vec<MessageId>> {
    let mut ids = Vec::with_capacity(chunks.len());
    let total = chunks.len();
    for (idx, chunk) in chunks.iter().enumerate() {
        let kb = if idx + 1 == total {
            last_keyboard.clone()
        } else {
            None
        };
        let reply = if idx == 0 { reply_to_first } else { None };
        let sent = send_text_html_reply(bot, metrics, target, chunk, kb, reply).await?;
        ids.push(sent.id);
    }
    Ok(ids)
}

pub(crate) async fn send_html_chunked(
    bot: &TgBot,
    metrics: &Metrics,
    target: ChatTarget,
    html: &str,
) -> ResponseResult<Vec<MessageId>> {
    let chunks = pack_html_blocks(&[html.to_owned()], TELEGRAM_MAX_UTF16);
    send_html_chunks(bot, metrics, target, &chunks, None, None).await
}

pub(crate) async fn send_markdown_chunked(
    bot: &TgBot,
    metrics: &Metrics,
    target: ChatTarget,
    markdown: &str,
    reply_to_first: Option<MessageId>,
) -> ResponseResult<Vec<MessageId>> {
    let chunks = render_dm_html_chunks(markdown, TELEGRAM_MAX_UTF16);
    send_html_chunks(bot, metrics, target, &chunks, None, reply_to_first).await
}

pub(crate) async fn record_window_prompt_message(
    storage: &Arc<dyn Storage>,
    campaign_id: &CampaignId,
    window_id: &WindowId,
    msg_id: MessageId,
) {
    if let Err(err) = storage
        .set_window_scoreboard_message(campaign_id, window_id, msg_id.0)
        .await
    {
        tracing::warn!(
            error = %err,
            campaign_id = %campaign_id.0,
            window_id = %window_id.0,
            "record_window_prompt_message: set_window_scoreboard_message failed"
        );
    }
}

/// Shared group buttons use `UserId(0)` so any group member can click them.
pub(crate) const SHARED_BUTTON_USER: UserId = UserId(0);
pub(crate) const MAX_GROUP_PARTY_SIZE: usize = 6;
const JOIN_PROMPT_COOLDOWN_MS: u64 = 45_000;

pub(crate) async fn send_one_tap_join_prompt(
    bot: &TgBot,
    ctx: &BotContext,
    target: ChatTarget,
    campaign: &dnd_domain::model::Campaign,
    now: u64,
    reply_to: Option<MessageId>,
) {
    if campaign.members.len() >= MAX_GROUP_PARTY_SIZE {
        return;
    }
    {
        let mut last = ctx.join_prompt_last_ms.lock().await;
        if let Some(&prev) = last.get(&target.chat_id.0)
            && now.saturating_sub(prev) < JOIN_PROMPT_COOLDOWN_MS
        {
            return;
        }
        if last.len() >= 1024 {
            last.clear();
        }
        last.insert(target.chat_id.0, now);
    }
    let expires_at = now.saturating_add(CALLBACK_TTL_MS);
    let Ok(kb) = build_join_keyboard(ctx, &campaign.id, expires_at).await else {
        return;
    };
    let text = "<b>Вы еще не в отряде.</b> Выберите героя одним нажатием, чтобы сразу вступить в текущий ход:";
    if let Ok(sent) =
        send_text_html_reply(bot, &ctx.metrics, target, text, Some(kb), reply_to).await
    {
        schedule_service_cleanup(bot, ctx, target.chat_id, sent.id).await;
    }
}

pub(crate) async fn build_join_keyboard(
    ctx: &BotContext,
    campaign_id: &dnd_domain::CampaignId,
    expires_at_ms: u64,
) -> Result<InlineKeyboardMarkup, dnd_storage::StorageError> {
    let scenario = ctx
        .coordinator
        .scenario_for_campaign(campaign_id)
        .await
        .ok();
    let mut rows = Vec::new();
    for pair in [
        [
            ("join_fighter", "fighter", "Воин"),
            ("join_rogue", "rogue", "Плут"),
        ],
        [
            ("join_cleric", "cleric", "Жрец"),
            ("join_wizard", "wizard", "Маг"),
        ],
    ] {
        let mut row = Vec::new();
        for (action, arch_id, base_label) in pair {
            let label = scenario
                .as_ref()
                .and_then(|s| {
                    s.pregens
                        .iter()
                        .find(|p| p.archetype.eq_ignore_ascii_case(arch_id))
                })
                .map_or_else(
                    || base_label.to_owned(),
                    |p| format!("{base_label} · {}", p.name),
                );
            let token = short_token();
            ctx.coordinator
                .storage
                .put_ui_callback(&UiCallback {
                    token: token.clone(),
                    campaign_id: campaign_id.clone(),
                    user_id: SHARED_BUTTON_USER,
                    action_kind: action.to_string(),
                    payload: json!({}),
                    expires_at_ms,
                })
                .await?;
            row.push(InlineKeyboardButton::callback(
                label,
                format!("{CB_PREFIX_JOIN}{token}"),
            ));
        }
        rows.push(row);
    }
    Ok(InlineKeyboardMarkup::new(rows))
}

struct GenerationProgress {
    handle: tokio::task::JoinHandle<()>,
    _typing: TypingGuard,
    bot: TgBot,
    metrics: Arc<Metrics>,
    chat: ChatId,
    msg_id: MessageId,
}

impl GenerationProgress {
    async fn start(
        bot: &TgBot,
        metrics: Arc<Metrics>,
        target: ChatTarget,
        seed: u64,
    ) -> Option<Self> {
        let offset = usize::try_from(seed % (GENERATION_PROGRESS_QUIPS.len() as u64)).unwrap_or(0);
        let initial = format_generation_progress(0, offset);
        let sent = send_text_html(bot, &metrics, target, &initial, None)
            .await
            .ok()?;
        let typing = TypingGuard::start(bot, target, metrics.clone());
        let bg_bot = bot.clone();
        let bg_metrics = metrics.clone();
        let chat = target.chat_id;
        let msg_id = sent.id;
        let handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(9));
            interval.tick().await;
            for step in 1..=10 {
                interval.tick().await;
                let text = format_generation_progress(step, offset);
                let _ = observe_tg(
                    &bg_metrics,
                    "editMessageText",
                    bg_bot
                        .edit_message_text(chat, msg_id, text)
                        .parse_mode(ParseMode::Html)
                        .send(),
                )
                .await;
            }
        });
        Some(Self {
            handle,
            _typing: typing,
            bot: bot.clone(),
            metrics,
            chat,
            msg_id,
        })
    }

    async fn finish(self, ctx: &BotContext) {
        self.handle.abort();
        if observe_tg(
            &self.metrics,
            "deleteMessage",
            self.bot.delete_message(self.chat, self.msg_id).send(),
        )
        .await
        .is_err()
        {
            schedule_service_cleanup(&self.bot, ctx, self.chat, self.msg_id).await;
        }
    }
}

impl Drop for GenerationProgress {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

pub(crate) fn sanitize_oneshot_arg(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect()
}

fn parse_oneshot_mode(raw: &str) -> OneshotMode<'_> {
    let trimmed = raw.trim();
    let lower = trimmed.to_lowercase();
    if matches!(lower.as_str(), "starter" | "старт" | "стартовый") {
        OneshotMode::Starter
    } else if trimmed.is_empty() {
        OneshotMode::Generated { theme: None }
    } else {
        OneshotMode::Generated {
            theme: Some(trimmed),
        }
    }
}

struct CommandOutcomeGuard {
    metrics: Arc<Metrics>,
    label: CommandLabel,
    outcome: OutcomeLabel,
}

impl CommandOutcomeGuard {
    fn new(metrics: Arc<Metrics>, label: CommandLabel) -> Self {
        Self {
            metrics,
            label,
            outcome: OutcomeLabel::Error,
        }
    }

    fn mark_ok(&mut self) {
        self.outcome = OutcomeLabel::Ok;
    }
}

impl Drop for CommandOutcomeGuard {
    fn drop(&mut self) {
        self.metrics
            .record_command(self.label.clone(), self.outcome.clone());
    }
}

async fn reject_anonymous_player(
    bot: &TgBot,
    target: ChatTarget,
    ctx: &BotContext,
) -> ResponseResult<()> {
    let sent = send_plain(
        bot,
        &ctx.metrics,
        target,
        "Вы пишете от имени группы или канала. Чтобы играть за героя и нажимать кнопки, пишите от своего личного аккаунта.",
    )
    .await?;
    schedule_error_cleanup(bot, ctx, target.chat_id, sent.id).await;
    Ok(())
}

pub fn handle_command(
    bot: TgBot,
    msg: Message,
    cmd: Command,
    ctx: Arc<BotContext>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ResponseResult<()>> + Send>> {
    Box::pin(handle_command_inner(bot, msg, cmd, ctx))
}

struct CmdEnv<'a> {
    bot: &'a TgBot,
    msg: &'a Message,
    ctx: &'a Arc<BotContext>,
    storage: &'a Arc<dyn Storage>,
    target: ChatTarget,
    chat: ChatId,
    chat_id: i64,
    user: UserId,
    from_id: teloxide::types::UserId,
    is_private: bool,
    is_non_personal: bool,
}

#[allow(clippy::too_many_lines)]
async fn cmd_info_and_settings(
    env: &CmdEnv<'_>,
    cmd: Command,
    cmd_guard: &mut CommandOutcomeGuard,
) -> ResponseResult<()> {
    let bot = env.bot;
    let ctx = env.ctx;
    let storage = env.storage;
    let target = env.target;
    let chat = env.chat;
    let chat_id = env.chat_id;
    let user = env.user;
    let is_private = env.is_private;
    match cmd {
        Command::Start(payload) => {
            if is_private && let Some(secret_id) = payload.trim().strip_prefix("secret_") {
                if let Ok(Some(secret)) = storage.get_party_secret(secret_id).await {
                    if secret.recipient_user_id == user {
                        let html = format!(
                            "🔒 <b>Личная тайна: {}</b>\n\n{}",
                            escape_html(&secret.title),
                            escape_html(&secret.body)
                        );
                        send_text_html(bot, &ctx.metrics, target, &html, None).await?;
                    } else {
                        send_plain(
                            bot,
                            &ctx.metrics,
                            target,
                            "Эта тайна предназначена другому герою.",
                        )
                        .await?;
                    }
                } else {
                    send_plain(bot, &ctx.metrics, target, "Эта тайна больше не найдена.").await?;
                }
                cmd_guard.mark_ok();
                return Ok(());
            }
            if is_private && let Some(rec_id) = payload.trim().strip_prefix("turn_") {
                if let Ok(Some(record)) = storage.get_turn_record(rec_id).await
                    && let Ok(Some(campaign)) = storage.get_campaign(&record.campaign_id).await
                    && (campaign.telegram_chat_id == user.0 || campaign.members.contains_key(&user))
                {
                    let pages = crate::short_post::render_turn_details_pages(&record);
                    let kb =
                        crate::short_post::details_pagination_keyboard(&record.id, 0, pages.len());
                    send_text_html(bot, &ctx.metrics, target, &pages[0], kb).await?;
                } else {
                    send_plain(bot, &ctx.metrics, target, "Запись этого хода недоступна.").await?;
                }
                cmd_guard.mark_ok();
                return Ok(());
            }
            let welcome = if is_private {
                WELCOME_PRIVATE
            } else {
                WELCOME_GROUP
            };
            send_text_html(
                bot,
                &ctx.metrics,
                target,
                welcome,
                Some(welcome_keyboard(ctx.donate_url.as_deref())),
            )
            .await?;
            cmd_guard.mark_ok();
        }
        Command::Help | Command::Rules => {
            let sent = send_text_html(
                bot,
                &ctx.metrics,
                target,
                &rules_guide_html(ctx.donate_url.as_deref()),
                None,
            )
            .await?;
            schedule_service_cleanup(bot, ctx, chat, sent.id).await;
            cmd_guard.mark_ok();
        }
        Command::Changelog => {
            for msg_id in
                send_html_chunked(bot, &ctx.metrics, target, &format_recent_changelog(2)).await?
            {
                schedule_service_cleanup(bot, ctx, chat, msg_id).await;
            }
            cmd_guard.mark_ok();
        }
        Command::ChangelogStatus => {
            let settings =
                try_or_report!(storage.get_chat_settings(chat_id).await, bot, target, ctx);
            let state = if settings.changelog_enabled {
                "включены"
            } else {
                "выключены"
            };
            let last = settings
                .last_announced_version
                .as_deref()
                .map_or_else(|| "пока не отправлялись".to_owned(), |v| format!("v{v}"));
            let text = format!(
                "<b>Анонсы обновлений Ironscribe</b>\nСтатус в этом чате: <b>{state}</b>\nПоследняя объявленная версия: {last}\nТекущая версия бота: v{CURRENT_VERSION}\n\nПереключить: /changelog_post"
            );
            let sent = send_text_html(bot, &ctx.metrics, target, &text, None).await?;
            schedule_service_cleanup(bot, ctx, chat, sent.id).await;
            cmd_guard.mark_ok();
        }
        Command::ChangelogPost => {
            if !is_chat_admin(bot, &ctx.metrics, env.msg, env.from_id).await {
                let sent = send_plain(
                    bot,
                    &ctx.metrics,
                    target,
                    "Менять настройку анонсов может только администратор чата.",
                )
                .await?;
                schedule_error_cleanup(bot, ctx, chat, sent.id).await;
                cmd_guard.mark_ok();
                return Ok(());
            }
            let settings =
                try_or_report!(storage.get_chat_settings(chat_id).await, bot, target, ctx);
            let next = !settings.changelog_enabled;
            try_or_report!(
                storage.set_chat_changelog_enabled(chat_id, next).await,
                bot,
                target,
                ctx
            );
            if next {
                let _ = storage
                    .set_chat_changelog_thread(chat_id, target.thread_id_i32())
                    .await;
            }
            let reply = if next {
                "Анонсы обновлений Ironscribe в этом чате включены."
            } else {
                "Анонсы обновлений Ironscribe в этом чате выключены."
            };
            let sent = send_plain(bot, &ctx.metrics, target, reply).await?;
            schedule_service_cleanup(bot, ctx, chat, sent.id).await;
            cmd_guard.mark_ok();
        }
        Command::Cleanup(arg) => {
            let trimmed = arg.trim();
            if trimmed.is_empty() {
                let settings =
                    try_or_report!(storage.get_chat_settings(chat_id).await, bot, target, ctx);
                let text = format!(
                    "<b>Автоуборка служебных сообщений:</b> {}\n\nСцены мастера, итоги ходов, карты и сообщения игроков бот никогда не удаляет. Убираются только справка, ошибки и технические подтверждения.\n\nНастроить: <code>/cleanup 300</code> (от 10 до 3600 с) или <code>/cleanup off</code>.",
                    format_cleanup_duration(settings.auto_cleanup_secs),
                );
                let sent = send_text_html(bot, &ctx.metrics, target, &text, None).await?;
                schedule_service_cleanup(bot, ctx, chat, sent.id).await;
                cmd_guard.mark_ok();
                return Ok(());
            }
            if !is_chat_admin(bot, &ctx.metrics, env.msg, env.from_id).await {
                let sent = send_plain(
                    bot,
                    &ctx.metrics,
                    target,
                    "Менять автоуборку может только администратор чата.",
                )
                .await?;
                schedule_error_cleanup(bot, ctx, chat, sent.id).await;
                cmd_guard.mark_ok();
                return Ok(());
            }
            let Some(secs) = parse_cleanup_arg(trimmed) else {
                let sent = send_plain(
                    bot,
                    &ctx.metrics,
                    target,
                    "Укажите число от 10 до 3600 секунд (например, /cleanup 300) или /cleanup off.",
                )
                .await?;
                schedule_error_cleanup(bot, ctx, chat, sent.id).await;
                cmd_guard.mark_ok();
                return Ok(());
            };
            try_or_report!(
                storage.set_chat_cleanup_secs(chat_id, secs).await,
                bot,
                target,
                ctx
            );
            let sent = send_plain(
                bot,
                &ctx.metrics,
                target,
                &format!(
                    "Автоуборка служебных сообщений: {}.",
                    format_cleanup_duration(secs)
                ),
            )
            .await?;
            schedule_service_cleanup(bot, ctx, chat, sent.id).await;
            cmd_guard.mark_ok();
        }
        Command::Brief(arg) => {
            let trimmed = arg.trim().to_lowercase();
            if trimmed.is_empty() {
                let settings =
                    try_or_report!(storage.get_chat_settings(chat_id).await, bot, target, ctx);
                let active = ctx.short_delivery_enabled && settings.short_delivery_enabled;
                let state = if !ctx.short_delivery_enabled {
                    "отключена глобально"
                } else if active {
                    "включена"
                } else {
                    "выключена"
                };
                let text = format!(
                    "Короткая подача постов сейчас {state}. Переключить можно командой /brief on или /brief off."
                );
                let sent = send_plain(bot, &ctx.metrics, target, &text).await?;
                schedule_service_cleanup(bot, ctx, chat, sent.id).await;
                cmd_guard.mark_ok();
                return Ok(());
            }
            if !is_private && !is_chat_admin(bot, &ctx.metrics, env.msg, env.from_id).await {
                let sent = send_plain(
                    bot,
                    &ctx.metrics,
                    target,
                    "Переключать короткую подачу в группе может только администратор чата.",
                )
                .await?;
                schedule_error_cleanup(bot, ctx, chat, sent.id).await;
                cmd_guard.mark_ok();
                return Ok(());
            }
            let enabled = match trimmed.as_str() {
                "on" | "вкл" => true,
                "off" | "выкл" => false,
                _ => {
                    let sent = send_plain(
                        bot,
                        &ctx.metrics,
                        target,
                        "Укажите /brief on или /brief off.",
                    )
                    .await?;
                    schedule_error_cleanup(bot, ctx, chat, sent.id).await;
                    cmd_guard.mark_ok();
                    return Ok(());
                }
            };
            try_or_report!(
                storage.set_chat_short_delivery(chat_id, enabled).await,
                bot,
                target,
                ctx
            );
            let reply = if enabled {
                "Короткая подача постов включена."
            } else {
                "Короткая подача постов выключена, вернется подробный формат."
            };
            let sent = send_plain(bot, &ctx.metrics, target, reply).await?;
            schedule_service_cleanup(bot, ctx, chat, sent.id).await;
            cmd_guard.mark_ok();
        }
        Command::Illustrations(arg) => {
            let trimmed = arg.trim().to_lowercase();
            if trimmed.is_empty() {
                let settings =
                    try_or_report!(storage.get_chat_settings(chat_id).await, bot, target, ctx);
                let enabled = match settings.illustrations_enabled {
                    Some(v) => v,
                    None => {
                        ctx.illustrations.live_chats.contains(&chat_id)
                            || (!is_private && ctx.illustrations.chats.contains(&chat_id))
                    }
                };
                let state = if enabled {
                    "включены"
                } else {
                    "выключены"
                };
                let source = if settings.illustrations_enabled.is_some() {
                    "задано для чата"
                } else {
                    "по умолчанию"
                };
                let live_note = if ctx.illustrations.is_live_chat(chat_id) {
                    if enabled {
                        ", живая генерация включена"
                    } else {
                        ", живая генерация на паузе"
                    }
                } else {
                    ""
                };
                let short_delivery_off =
                    !ctx.short_delivery_enabled || !settings.short_delivery_enabled;
                let text = format!(
                    "Иллюстрации сейчас {state} ({source}, до 4 на приключение{live_note}). Управление командой /illustrations on, off или default.{}",
                    if short_delivery_off {
                        " Сейчас короткая подача выключена, поэтому обложки не показываются (/brief on)."
                    } else {
                        ""
                    }
                );
                let sent = send_plain(bot, &ctx.metrics, target, &text).await?;
                schedule_service_cleanup(bot, ctx, chat, sent.id).await;
                cmd_guard.mark_ok();
                return Ok(());
            }
            if !is_private && !is_chat_admin(bot, &ctx.metrics, env.msg, env.from_id).await {
                let sent = send_plain(
                    bot,
                    &ctx.metrics,
                    target,
                    "Переключать иллюстрации в группе может только администратор чата.",
                )
                .await?;
                schedule_error_cleanup(bot, ctx, chat, sent.id).await;
                cmd_guard.mark_ok();
                return Ok(());
            }
            let setting = match trimmed.as_str() {
                "on" | "вкл" | "1" | "true" => Some(true),
                "off" | "выкл" | "0" | "false" => Some(false),
                "default" | "reset" | "сброс" => None,
                _ => {
                    let sent = send_plain(
                        bot,
                        &ctx.metrics,
                        target,
                        "Укажите /illustrations on, /illustrations off или /illustrations default.",
                    )
                    .await?;
                    schedule_error_cleanup(bot, ctx, chat, sent.id).await;
                    cmd_guard.mark_ok();
                    return Ok(());
                }
            };
            try_or_report!(
                storage
                    .set_chat_illustrations_enabled(chat_id, setting)
                    .await,
                bot,
                target,
                ctx
            );
            let reply = match setting {
                Some(true) => {
                    let short_delivery_on = ctx.short_delivery_enabled
                        && storage
                            .get_chat_settings(chat_id)
                            .await
                            .is_ok_and(|s| s.short_delivery_enabled);
                    if short_delivery_on {
                        "Иллюстрации для этого чата включены (до 4 на приключение)."
                    } else {
                        "Иллюстрации для этого чата включены (до 4 на приключение). Для показа включите короткую подачу командой /brief on."
                    }
                }
                Some(false) => "Иллюстрации для этого чата выключены.",
                None => "Иллюстрации переведены на настройку по умолчанию.",
            };
            let sent = send_plain(bot, &ctx.metrics, target, reply).await?;
            schedule_service_cleanup(bot, ctx, chat, sent.id).await;
            cmd_guard.mark_ok();
        }
        _ => {}
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
async fn cmd_new_oneshot(
    env: &CmdEnv<'_>,
    raw_arg: String,
    cmd_guard: &mut CommandOutcomeGuard,
) -> ResponseResult<()> {
    let bot = env.bot;
    let ctx = env.ctx;
    let storage = env.storage;
    let target = env.target;
    let chat = env.chat;
    let chat_id = env.chat_id;
    let user = env.user;
    let is_private = env.is_private;
    if env.is_non_personal {
        reject_anonymous_player(bot, target, ctx).await?;
        cmd_guard.mark_ok();
        return Ok(());
    }
    let (tone, rest) = if raw_arg.trim().is_empty() {
        (CampaignTone::Classic, "")
    } else {
        CampaignTone::parse_prefix_ru(&raw_arg)
    };
    let theme_arg = rest.trim().to_owned();
    if theme_arg.is_empty() {
        if let Ok(Some(prev)) = storage.get_campaign_by_chat(chat_id).await
            && let Ok(Some(open_window)) = storage.get_open_window(&prev.id).await
        {
            send_active_oneshot(
                bot,
                target,
                ctx,
                &prev,
                &open_window,
                user,
                &raw_arg,
                now_ms(),
            )
            .await?;
        } else {
            send_text_html(
                bot,
                &ctx.metrics,
                target,
                crate::v012::format_picker_text(),
                Some(crate::v012::adventure_format_keyboard_with_tone("", tone)),
            )
            .await?;
            ctx.metrics.record_play_event(
                dnd_telemetry::GameModeLabel::D20,
                dnd_telemetry::PartySizeLabel::Solo,
                dnd_telemetry::InputSourceLabel::TextReply,
                dnd_telemetry::PlayEventLabel::LobbyOpened,
            );
        }
        cmd_guard.mark_ok();
        return Ok(());
    }
    let now = now_ms();
    let mode_preview = parse_oneshot_mode(&theme_arg);
    if let Ok(Some(prev)) = storage.get_campaign_by_chat(chat_id).await
        && let Ok(Some(open_window)) = storage.get_open_window(&prev.id).await
    {
        send_active_oneshot(bot, target, ctx, &prev, &open_window, user, &raw_arg, now).await?;
        cmd_guard.mark_ok();
        return Ok(());
    }
    if matches!(mode_preview, OneshotMode::Generated { .. }) {
        let Some(gen_guard) = ctx.try_begin_generation(chat_id) else {
            let sent = send_plain(
                bot,
                &ctx.metrics,
                target,
                "Приключение уже генерируется для этого чата, подождите несколько секунд.",
            )
            .await?;
            schedule_error_cleanup(bot, ctx, chat, sent.id).await;
            cmd_guard.mark_ok();
            return Ok(());
        };
        // Spawn heavy LLM scenario generation off the per-chat dispatcher queue.
        let bg_bot = bot.clone();
        let bg_ctx = ctx.clone();
        let span = tracing::info_span!(
            "oneshot.generate",
            chat_id = redact_chat_id_for_log(chat_id),
        );
        ctx.tasks.spawn(
            async move {
                let _gen_guard = gen_guard;
                let progress =
                    GenerationProgress::start(&bg_bot, bg_ctx.metrics.clone(), target, now).await;
                let mode = parse_oneshot_mode(&theme_arg);
                let prev_unfinished =
                    unfinished_paused_campaign_party(&bg_ctx.coordinator.storage, chat_id).await;
                let result = Box::pin(bg_ctx.coordinator.start_oneshot_with_length_and_tone(
                    chat_id,
                    target.thread_id_i32(),
                    user,
                    WindowPreset::Standard12h,
                    mode,
                    dnd_domain::model::CampaignMode::Oneshot,
                    tone,
                    now_ms(),
                ))
                .await;
                if let Some(p) = progress {
                    p.finish(&bg_ctx).await;
                }
                match result {
                    Ok((campaign, window)) => {
                        if let Some((prev_id, prev_party)) = prev_unfinished
                            && prev_id != campaign.id
                        {
                            crate::delivery::record_campaign_abandoned_once(
                                &bg_ctx.coordinator.storage,
                                &bg_ctx.metrics,
                                &prev_id,
                                prev_party,
                                dnd_telemetry::InputSourceLabel::System,
                            )
                            .await;
                        }
                        bg_ctx.metrics.record_play_event(
                            dnd_telemetry::GameModeLabel::D20,
                            dnd_telemetry::PartySizeLabel::from_count(window.slots.len()),
                            dnd_telemetry::InputSourceLabel::System,
                            dnd_telemetry::PlayEventLabel::CampaignStarted,
                        );
                        if let Err(err) = send_started_oneshot(
                            &bg_bot,
                            target,
                            &bg_ctx,
                            &campaign,
                            &window,
                            is_private,
                            now_ms(),
                        )
                        .await
                        {
                            tracing::warn!(
                                chat_id = redact_chat_id_for_log(chat_id),
                                campaign_id = %campaign.id.0,
                                error = %err,
                                "send_started_oneshot failed; retrying once"
                            );
                            tokio::time::sleep(Duration::from_secs(2)).await;
                            if let Err(err2) = send_started_oneshot(
                                &bg_bot,
                                target,
                                &bg_ctx,
                                &campaign,
                                &window,
                                is_private,
                                now_ms(),
                            )
                            .await
                            {
                                tracing::error!(
                                    chat_id = redact_chat_id_for_log(chat_id),
                                    campaign_id = %campaign.id.0,
                                    error = %err2,
                                    "send_started_oneshot retry failed"
                                );
                            }
                        }
                    }
                    Err(EngineError::ActiveOneshot { campaign, window }) => {
                        let _ = send_active_oneshot(
                            &bg_bot,
                            target,
                            &bg_ctx,
                            &campaign,
                            &window,
                            user,
                            &raw_arg,
                            now_ms(),
                        )
                        .await;
                    }
                    Err(err) => {
                        let _ = report_error_with_ctx(&bg_bot, target, &bg_ctx, err).await;
                    }
                }
            }
            .instrument(span),
        );
        cmd_guard.mark_ok();
        return Ok(());
    }
    let prev_unfinished = unfinished_paused_campaign_party(&ctx.coordinator.storage, chat_id).await;
    let result = Box::pin(ctx.coordinator.start_oneshot_with_mode(
        chat_id,
        target.thread_id_i32(),
        user,
        WindowPreset::Standard12h,
        mode_preview,
        now,
    ))
    .await;
    match result {
        Ok((campaign, window)) => {
            if let Some((prev_id, prev_party)) = prev_unfinished
                && prev_id != campaign.id
            {
                crate::delivery::record_campaign_abandoned_once(
                    &ctx.coordinator.storage,
                    &ctx.metrics,
                    &prev_id,
                    prev_party,
                    dnd_telemetry::InputSourceLabel::System,
                )
                .await;
            }
            ctx.metrics.record_play_event(
                dnd_telemetry::GameModeLabel::D20,
                dnd_telemetry::PartySizeLabel::from_count(window.slots.len()),
                dnd_telemetry::InputSourceLabel::System,
                dnd_telemetry::PlayEventLabel::CampaignStarted,
            );
            send_started_oneshot(bot, target, ctx, &campaign, &window, is_private, now).await?;
            cmd_guard.mark_ok();
        }
        Err(EngineError::ActiveOneshot { campaign, window }) => {
            send_active_oneshot(bot, target, ctx, &campaign, &window, user, &raw_arg, now).await?;
            cmd_guard.mark_ok();
        }
        Err(err) => {
            return report_error_with_ctx(bot, target, ctx, err).await;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
async fn cmd_monetization_and_tags(
    env: &CmdEnv<'_>,
    cmd: Command,
    cmd_guard: &mut CommandOutcomeGuard,
) -> ResponseResult<()> {
    let bot = env.bot;
    let ctx = env.ctx;
    let storage = env.storage;
    let target = env.target;
    let chat = env.chat;
    let chat_id = env.chat_id;
    let user = env.user;
    let is_private = env.is_private;
    match cmd {
        Command::Donate => {
            let mut text = String::from("<b>Поддержать Ironscribe</b>\n\n");
            if let Some(url) = ctx.donate_url.as_deref() {
                let _ = writeln!(
                    text,
                    "Внешняя ссылка для поддержки: <a href=\"{0}\">{0}</a>\n",
                    escape_html(url)
                );
            }
            let kb = if ctx.monetization.stars_payments_enabled {
                text.push_str(
                    "Или поддержите проект и откройте длинные форматы за Telegram Stars (★):",
                );
                Some(crate::v012::stars_donate_keyboard())
            } else {
                if ctx.donate_url.is_none() {
                    text.push_str("Оплата через Telegram Stars сейчас выключена на этом сервере.");
                }
                None
            };
            send_text_html(bot, &ctx.metrics, target, &text, kb).await?;
            cmd_guard.mark_ok();
        }
        Command::PaySupport => {
            send_text_html(
                bot,
                &ctx.metrics,
                target,
                crate::v012::PAYSUPPORT_TEXT,
                None,
            )
            .await?;
            cmd_guard.mark_ok();
        }
        Command::Terms => {
            send_text_html(bot, &ctx.metrics, target, crate::v012::TERMS_TEXT, None).await?;
            cmd_guard.mark_ok();
        }
        Command::Byok(raw_args) => {
            Box::pin(crate::v012::handle_byok_command(
                bot,
                &ctx.metrics,
                storage,
                &ctx.monetization,
                env.msg,
                target,
                is_private,
                user.0,
                &raw_args,
                now_ms(),
            ))
            .await?;
            cmd_guard.mark_ok();
        }
        Command::Refund(raw_args) => {
            Box::pin(crate::v012::handle_refund_command(
                bot,
                &ctx.metrics,
                storage,
                target,
                chat_id,
                ctx.monetization.admin_owner_chat_id,
                &raw_args,
            ))
            .await?;
            cmd_guard.mark_ok();
        }
        Command::Tags(raw_arg) => {
            if is_private {
                send_plain(
                    bot,
                    &ctx.metrics,
                    target,
                    "Команда /tags работает только в групповых чатах.",
                )
                .await?;
                cmd_guard.mark_ok();
                return Ok(());
            }
            if !is_chat_admin(bot, &ctx.metrics, env.msg, env.from_id).await {
                send_plain(
                    bot,
                    &ctx.metrics,
                    target,
                    "Включать и выключать /tags могут только администраторы чата.",
                )
                .await?;
                cmd_guard.mark_ok();
                return Ok(());
            }
            let arg = raw_arg.trim().to_ascii_lowercase();
            match arg.as_str() {
                "on" | "вкл" => {
                    use tg_raw::BotApi10Ext as _;
                    let can_manage = if let Some(bid) = ctx.bot_id() {
                        bot.get_chat_member_ext(chat, bid)
                            .await
                            .is_ok_and(|m| m.can_manage_tags())
                    } else {
                        false
                    };
                    if can_manage {
                        let _ = storage.set_chat_tags_enabled(chat.0, true).await;
                        if let Ok(Some(camp)) = storage.get_campaign_by_chat(chat.0).await
                            && let Ok(chars) = storage.list_characters(&camp.id).await
                        {
                            for ch in chars {
                                crate::v012::maybe_apply_role_tag(
                                    bot,
                                    storage,
                                    chat.0,
                                    ch.owner.0,
                                    ctx.bot_id(),
                                    ch.archetype.as_deref(),
                                    &ch.name,
                                    now_ms(),
                                )
                                .await;
                            }
                        }
                        send_plain(
                            bot,
                            &ctx.metrics,
                            target,
                            "Ролевые теги включены! После финала партии бот вернет прежние теги участников.",
                        )
                        .await?;
                    } else {
                        send_plain(
                            bot,
                            &ctx.metrics,
                            target,
                            "Чтобы бот ставил ролевые теги, выдайте ему право «Управление тегами участников» в настройках группы.",
                        )
                        .await?;
                    }
                }
                "off" | "выкл" => {
                    let _ = storage.set_chat_tags_enabled(chat.0, false).await;
                    crate::v012::restore_all_member_tags(bot, storage, chat.0).await;
                    send_plain(
                        bot,
                        &ctx.metrics,
                        target,
                        "Ролевые теги выключены, прежние теги восстановлены.",
                    )
                    .await?;
                }
                _ => {
                    send_plain(
                        bot,
                        &ctx.metrics,
                        target,
                        "Использование: /tags on или /tags off",
                    )
                    .await?;
                }
            }
            cmd_guard.mark_ok();
        }
        _ => {}
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
async fn cmd_campaign_party(
    env: &CmdEnv<'_>,
    campaign: &Campaign,
    cmd: Command,
    cmd_guard: &mut CommandOutcomeGuard,
) -> ResponseResult<()> {
    let bot = env.bot;
    let ctx = env.ctx;
    let storage = env.storage;
    let target = env.target;
    let chat = env.chat;
    let user = env.user;
    let is_private = env.is_private;
    if env.is_non_personal {
        reject_anonymous_player(bot, target, ctx).await?;
        cmd_guard.mark_ok();
        return Ok(());
    }
    match cmd {
        Command::Join(raw_class) => {
            let trimmed = raw_class.trim();
            if trimmed.is_empty() {
                let open = storage.get_open_window(&campaign.id).await.ok().flatten();
                let expires_at = open.as_ref().map_or_else(
                    || now_ms().saturating_add(CALLBACK_TTL_MS),
                    |w| callback_expiry_for_window(w, now_ms()),
                );
                let keyboard = try_or_report!(
                    build_join_keyboard(ctx, &campaign.id, expires_at).await,
                    bot,
                    target,
                    ctx
                );
                let sent = send_text_html(
                    bot,
                    &ctx.metrics,
                    target,
                    "<b>Выберите класс героя</b> (или введите <code>/join воин</code>, <code>плут</code>, <code>жрец</code>, <code>маг</code>):",
                    Some(keyboard),
                )
                .await?;
                schedule_service_cleanup(bot, ctx, chat, sent.id).await;
                cmd_guard.mark_ok();
                return Ok(());
            }
            let Some(archetype) = parse_join_archetype(trimmed) else {
                let sent = send_plain(
                    bot,
                    &ctx.metrics,
                    target,
                    "Доступные классы: воин, плут, жрец, маг. Например: /join маг",
                )
                .await?;
                schedule_error_cleanup(bot, ctx, chat, sent.id).await;
                cmd_guard.mark_ok();
                return Ok(());
            };
            let sheet = try_or_report!(
                ctx.coordinator
                    .join_with_pregen(&campaign.id, user, archetype)
                    .await,
                bot,
                target,
                ctx
            );
            send_text_html(bot, &ctx.metrics, target, &format_hero_card(&sheet), None).await?;
        }
        Command::Hero => {
            let chars = try_or_report!(
                storage.list_characters(&campaign.id).await,
                bot,
                target,
                ctx
            );
            if let Some(sheet) = chars.into_iter().find(|c| c.owner == user) {
                let html = format_hero_card(&sheet);
                let kb = crate::v012::hero_card_keyboard(&sheet, !is_private);
                if is_private {
                    send_text_html(bot, &ctx.metrics, target, &html, Some(kb)).await?;
                } else {
                    let private_html = crate::private_delivery::PrivateHtml::new(html);
                    let public_fallback =
                        crate::private_delivery::PublicFallbackHtml::from_public_character_sheet(
                            &sheet,
                            format_hero_card,
                        );
                    if let Some(msg_id) = crate::v012::send_ephemeral_hero(
                        bot,
                        &ctx.metrics,
                        target,
                        env.from_id.0,
                        &private_html,
                        &public_fallback,
                        kb,
                    )
                    .await
                    {
                        schedule_service_cleanup(bot, ctx, chat, msg_id).await;
                    }
                }
            } else {
                let sent = send_plain(
                    bot,
                    &ctx.metrics,
                    target,
                    "У вас еще нет героя в этой партии. Вступите командой /join или кнопкой под сценой.",
                )
                .await?;
                schedule_error_cleanup(bot, ctx, chat, sent.id).await;
            }
        }
        Command::Rename(raw_name) => {
            if raw_name.trim().is_empty() {
                let sent = send_plain(
                    bot,
                    &ctx.metrics,
                    target,
                    "Укажите новое имя героя: /rename Имя",
                )
                .await?;
                schedule_error_cleanup(bot, ctx, chat, sent.id).await;
                cmd_guard.mark_ok();
                return Ok(());
            }
            let sheet = try_or_report!(
                ctx.coordinator
                    .rename_character(&campaign.id, user, &raw_name)
                    .await,
                bot,
                target,
                ctx
            );
            send_text_html(bot, &ctx.metrics, target, &format_hero_card(&sheet), None).await?;
            crate::v012::maybe_apply_role_tag(
                bot,
                storage,
                chat.0,
                user.0,
                ctx.bot_id(),
                sheet.archetype.as_deref(),
                &sheet.name,
                now_ms(),
            )
            .await;
        }
        Command::Rest => {
            send_text_html(
                bot,
                &ctx.metrics,
                target,
                "<b>Привал отряда</b>\nВыберите отдых:\n• Короткий: половина HP и заряды способностей.\n• Долгий: полное HP, все ячейки заклинаний, но +1 к часам угрозы.",
                Some(crate::v012::rest_keyboard()),
            )
            .await?;
        }
        Command::Pause => {
            let ready_window = try_or_report!(
                ctx.coordinator.pause_player(&campaign.id, user).await,
                bot,
                target,
                ctx
            );
            ctx.metrics.record_play_event(
                dnd_telemetry::GameModeLabel::D20,
                dnd_telemetry::PartySizeLabel::from_count(campaign.members.len()),
                dnd_telemetry::InputSourceLabel::TextReply,
                dnd_telemetry::PlayEventLabel::PlayerPaused,
            );
            let sent = send_plain(
                bot,
                &ctx.metrics,
                target,
                "Ваш герой на паузе. Вернуться с краткой сводкой: /resume.",
            )
            .await?;
            schedule_service_cleanup(bot, ctx, chat, sent.id).await;
            if let Some(ready_window_id) = ready_window {
                spawn_window_resolution(
                    bot.clone(),
                    target,
                    ctx.clone(),
                    campaign.id.clone(),
                    ready_window_id,
                    None,
                    "resolved_after_pause",
                );
            }
        }
        Command::Resume => {
            let catchup = try_or_report!(
                ctx.coordinator
                    .resume_player_catchup(&campaign.id, user)
                    .await,
                bot,
                target,
                ctx
            );
            send_markdown_chunked(bot, &ctx.metrics, target, &catchup, None).await?;
        }
        _ => {}
    }
    cmd_guard.mark_ok();
    Ok(())
}

#[allow(clippy::too_many_lines)]
async fn cmd_campaign_views(
    env: &CmdEnv<'_>,
    campaign: &Campaign,
    cmd: Command,
    cmd_guard: &mut CommandOutcomeGuard,
) -> ResponseResult<()> {
    let bot = env.bot;
    let ctx = env.ctx;
    let storage = env.storage;
    let target = env.target;
    let chat = env.chat;
    let user = env.user;
    match cmd {
        Command::Status => {
            if let Some(window) = try_or_report!(
                storage.get_open_window(&campaign.id).await,
                bot,
                target,
                ctx
            ) {
                let names = load_player_names(ctx, &campaign.id).await;
                if ctx.rich_messages_enabled {
                    let spec = crate::render::build_scoreboard_table_spec(&window, &names);
                    let ephemeral_for = (!env.is_private).then_some(env.from_id.0);
                    match crate::private_delivery::try_send_rich_table(
                        bot,
                        &ctx.metrics,
                        target,
                        ephemeral_for,
                        &spec,
                    )
                    .await
                    {
                        Ok(crate::private_delivery::RichSendOutcome::SentEphemeral) => {
                            cmd_guard.mark_ok();
                            return Ok(());
                        }
                        Ok(crate::private_delivery::RichSendOutcome::SentRegular(msg_id)) => {
                            schedule_service_cleanup(bot, ctx, chat, msg_id).await;
                            cmd_guard.mark_ok();
                            return Ok(());
                        }
                        Ok(crate::private_delivery::RichSendOutcome::FallbackToHtml) => {}
                        Err(err) => return Err(err),
                    }
                }
                for msg_id in send_html_chunked(
                    bot,
                    &ctx.metrics,
                    target,
                    &format_scoreboard(&window, &names),
                )
                .await?
                {
                    schedule_service_cleanup(bot, ctx, chat, msg_id).await;
                }
            } else {
                let sent =
                    send_plain(bot, &ctx.metrics, target, "Активного хода сейчас нет.").await?;
                schedule_error_cleanup(bot, ctx, chat, sent.id).await;
            }
        }
        Command::Summary => {
            if let Some(summary) = try_or_report!(
                storage.get_latest_episode_summary(&campaign.id).await,
                bot,
                target,
                ctx
            ) {
                send_html_chunked(bot, &ctx.metrics, target, &format_summary(&summary)).await?;
            } else {
                let sent = send_plain(bot, &ctx.metrics, target, "Сводок пока нет.").await?;
                schedule_error_cleanup(bot, ctx, chat, sent.id).await;
            }
        }
        Command::Map => {
            let scene_id = try_or_report!(
                storage.get_current_scene_id(&campaign.id).await,
                bot,
                target,
                ctx
            );
            let scenario = try_or_report!(
                ctx.coordinator.scenario_for_campaign(&campaign.id).await,
                bot,
                target,
                ctx
            );
            let map = match scene_map(&scenario, scene_id) {
                Ok(map) => map,
                Err(text) => {
                    let sent = send_plain(bot, &ctx.metrics, target, &text).await?;
                    schedule_error_cleanup(bot, ctx, chat, sent.id).await;
                    cmd_guard.mark_ok();
                    return Ok(());
                }
            };
            ctx.metrics.record_map_render();
            let png = try_or_report!(dnd_map::render_png(&map), bot, target, ctx);
            let caption = format!(
                "<b>Карта: {}</b> ({}x{}, 1 клетка = 5 фт)",
                escape_html(&map.title),
                map.width,
                map.height
            );
            send_photo_html(
                bot,
                &ctx.metrics,
                target,
                png,
                "ironscribe-map.png",
                &caption,
            )
            .await?;
        }
        Command::Extend => {
            if env.is_non_personal {
                reject_anonymous_player(bot, target, ctx).await?;
                cmd_guard.mark_ok();
                return Ok(());
            }
            let now = now_ms();
            let window = try_or_report!(
                ctx.coordinator
                    .extend_window_deadline(&campaign.id, user, 6 * 3_600_000, now)
                    .await,
                bot,
                target,
                ctx
            );
            let names = load_player_names(ctx, &campaign.id).await;
            let text = format!(
                "Срок хода продлен на 6 часов.\n\n{}",
                format_scoreboard(&window, &names)
            );
            send_html_chunked(bot, &ctx.metrics, target, &text).await?;
        }
        Command::Export => {
            let chars = try_or_report!(
                storage.list_characters(&campaign.id).await,
                bot,
                target,
                ctx
            );
            let summary = try_or_report!(
                storage.get_latest_episode_summary(&campaign.id).await,
                bot,
                target,
                ctx
            );
            let events = storage
                .list_recent_events(&campaign.id, 500)
                .await
                .unwrap_or_default();
            let mut md = format!(
                "# {}\n\n- Ходов сыграно: {}\n\n## Герои\n",
                campaign.name, campaign.turn.0
            );
            for ch in &chars {
                let class_str = archetype_label_ru(ch.archetype.as_deref()).unwrap_or("Герой");
                let m = |ab: Ability| format!("{:+}", ch.abilities.modifier(ab));
                let _ = writeln!(
                    md,
                    "- **{}** ({class_str}, ур. {}, HP {}/{}, AC {}, СИЛ {}, ЛОВ {}, ТЕЛ {}, ИНТ {}, МДР {}, ХАР {})",
                    ch.name,
                    ch.level,
                    ch.hp_current,
                    ch.hp_max,
                    ch.ac,
                    m(Ability::Str),
                    m(Ability::Dex),
                    m(Ability::Con),
                    m(Ability::Int),
                    m(Ability::Wis),
                    m(Ability::Cha),
                );
                let mut status_tags: Vec<String> = Vec::new();
                if ch.is_unconscious() {
                    status_tags.push("без сознания".to_owned());
                }
                let exh = ch.effective_exhaustion();
                if exh > 0 {
                    status_tags.push(format!("истощение {exh}"));
                }
                for cond in &ch.conditions {
                    if matches!(cond, Condition::Unconscious | Condition::Exhaustion) {
                        continue;
                    }
                    status_tags.push(condition_label_ru(*cond).to_owned());
                }
                if !status_tags.is_empty() {
                    let _ = writeln!(md, "  - Состояния: {}", status_tags.join(", "));
                }
                if !ch.inventory.is_empty() {
                    let items: Vec<String> = ch
                        .inventory
                        .iter()
                        .map(|it| {
                            let mut part = if it.quantity > 1 {
                                format!("{} x{}", it.name, it.quantity)
                            } else {
                                it.name.clone()
                            };
                            if it.is_key {
                                part.push_str(" [ключ]");
                            }
                            if it.status == ItemStatus::Used {
                                part.push_str(" [использован]");
                            } else if it.status == ItemStatus::Lost {
                                part.push_str(" [утерян]");
                            }
                            if let Some(notes) =
                                it.notes.as_deref().map(str::trim).filter(|s| !s.is_empty())
                            {
                                part.push_str(" (");
                                part.push_str(notes);
                                part.push(')');
                            }
                            part
                        })
                        .collect();
                    let _ = writeln!(md, "  - Снаряжение: {}", items.join(", "));
                }
            }
            if let Some(s) = summary {
                let _ = writeln!(md, "\n## Сводка эпизода #{}", s.episode_number);
                for entry in &s.entries {
                    let label = if entry.resolved {
                        "Закрыто"
                    } else {
                        match entry.status {
                            EpistemicStatus::ObservedFact => "Факт",
                            EpistemicStatus::Hypothesis => "Предположение",
                            EpistemicStatus::OpenQuestion => "Открытый вопрос",
                        }
                    };
                    let _ = writeln!(md, "- [{label}] {}", entry.text);
                }
            }
            let narrations: Vec<String> = events
                .iter()
                .filter_map(|rec| match &rec.event {
                    GameEvent::DmNarrated {
                        turn,
                        scene_id,
                        text,
                        ..
                    } => Some(format!("### Ход {} ({scene_id})\n{text}\n", turn.0)),
                    GameEvent::ClockAdvanced {
                        clock_name,
                        new_value,
                        max_value,
                        reason,
                        ..
                    } => Some(format!(
                        "- {}: {new_value}/{max_value} ({reason})\n",
                        dnd_domain::scenario::format_clock_label(clock_name)
                    )),
                    _ => None,
                })
                .collect();
            if !narrations.is_empty() {
                md.push_str("\n## Хроника событий\n\n");
                for block in narrations {
                    md.push_str(&block);
                    md.push('\n');
                }
            }
            send_document_plain(
                bot,
                &ctx.metrics,
                target,
                md.into_bytes(),
                "ironscribe-export.md",
                "Экспорт партии в Markdown.",
            )
            .await?;
        }
        Command::Topic => {
            if campaign.owner != user
                && !is_chat_admin(bot, &ctx.metrics, env.msg, env.from_id).await
            {
                let sent = send_plain(
                    bot,
                    &ctx.metrics,
                    target,
                    "Переносить партию в другой топик может владелец партии или администратор чата.",
                )
                .await?;
                schedule_error_cleanup(bot, ctx, chat, sent.id).await;
                cmd_guard.mark_ok();
                return Ok(());
            }
            try_or_report!(
                storage
                    .set_campaign_thread_id(&campaign.id, target.thread_id_i32())
                    .await,
                bot,
                target,
                ctx
            );
            if let Ok(Some(open)) = storage.get_open_window(&campaign.id).await {
                let mut anchor_html = if target.thread_id.is_some() {
                    format!(
                        "<b>Приключение «{}» перенесено в этот топик.</b>\n",
                        escape_html(&campaign.name)
                    )
                } else {
                    format!(
                        "<b>Привязка приключения «{}» к отдельному топику снята.</b>\n",
                        escape_html(&campaign.name)
                    )
                };
                let _ = writeln!(
                    anchor_html,
                    "Открыт текущий ход ({}).",
                    kind_label(open.kind)
                );
                anchor_html
                    .push_str("Чтобы походить в текущем ходе, ответьте реплаем на это сообщение.");
                let anchor = send_text_html(bot, &ctx.metrics, target, &anchor_html, None).await?;
                record_window_prompt_message(storage, &campaign.id, &open.id, anchor.id).await;
            } else {
                let reply_text = if target.thread_id.is_some() {
                    "Готово: партия привязана к этому топику. Автоматические сводки и напоминания будут приходить сюда."
                } else {
                    "Готово: привязка к отдельному топику снята (ответы пойдут в основной чат / General)."
                };
                let sent = send_plain(bot, &ctx.metrics, target, reply_text).await?;
                schedule_service_cleanup(bot, ctx, chat, sent.id).await;
            }
        }
        _ => {}
    }
    cmd_guard.mark_ok();
    Ok(())
}

#[allow(clippy::too_many_lines)]
#[tracing::instrument(skip_all, fields(chat_id = redact_chat_id_for_log(msg.chat.id.0)))]
async fn handle_command_inner(
    bot: TgBot,
    msg: Message,
    cmd: Command,
    ctx: Arc<BotContext>,
) -> ResponseResult<()> {
    let Some(from) = msg.from.as_ref() else {
        return Ok(());
    };
    let target = ChatTarget::from_message(&msg);
    let chat = target.chat_id;
    let chat_id = chat.0;
    let user = to_domain_user(from.id.0);
    let is_private = msg.chat.is_private();
    let is_non_personal = is_non_personal_group_sender(&msg);
    let storage = ctx.coordinator.storage.clone();
    let (chat_type_lbl, chat_type_str, chat_title) = chat_meta(&msg.chat);
    let now_for_stats = now_ms();
    ctx.metrics
        .record_update(UpdateKind::Message, chat_type_lbl);
    let mut cmd_guard = CommandOutcomeGuard::new(ctx.metrics.clone(), cmd_label(&cmd));
    let _ = storage
        .upsert_bot_chat(chat_id, chat_type_str, chat_title, "active", now_for_stats)
        .await;
    let _ = storage
        .increment_chat_activity(chat_id, 0, 0, 1, now_for_stats)
        .await;
    log_biz_event(
        "command",
        chat_id,
        chat_title,
        None,
        &format!("{:?}", cmd_label(&cmd)),
    );

    let env = CmdEnv {
        bot: &bot,
        msg: &msg,
        ctx: &ctx,
        storage: &storage,
        target,
        chat,
        chat_id,
        user,
        from_id: from.id,
        is_private,
        is_non_personal,
    };

    match cmd {
        Command::Start(_)
        | Command::Help
        | Command::Rules
        | Command::Changelog
        | Command::ChangelogStatus
        | Command::ChangelogPost
        | Command::Cleanup(_)
        | Command::Brief(_)
        | Command::Illustrations(_) => {
            Box::pin(cmd_info_and_settings(&env, cmd, &mut cmd_guard)).await
        }
        Command::NewOneshot(raw_arg) => {
            Box::pin(cmd_new_oneshot(&env, raw_arg, &mut cmd_guard)).await
        }
        Command::Donate
        | Command::PaySupport
        | Command::Terms
        | Command::Byok(_)
        | Command::Refund(_)
        | Command::Tags(_) => Box::pin(cmd_monetization_and_tags(&env, cmd, &mut cmd_guard)).await,
        Command::Join(_)
        | Command::Hero
        | Command::Rename(_)
        | Command::Rest
        | Command::Pause
        | Command::Resume => {
            let Some(campaign) = try_or_report!(
                storage.get_campaign_by_chat(chat_id).await,
                &bot,
                target,
                &ctx
            ) else {
                let sent = send_plain(
                    &bot,
                    &ctx.metrics,
                    target,
                    "Партия в этом чате не найдена. Запустите /new_oneshot.",
                )
                .await?;
                schedule_error_cleanup(&bot, &ctx, chat, sent.id).await;
                cmd_guard.mark_ok();
                return Ok(());
            };
            Box::pin(cmd_campaign_party(&env, &campaign, cmd, &mut cmd_guard)).await
        }
        Command::Status
        | Command::Summary
        | Command::Map
        | Command::Extend
        | Command::Export
        | Command::Topic => {
            let Some(campaign) = try_or_report!(
                storage.get_campaign_by_chat(chat_id).await,
                &bot,
                target,
                &ctx
            ) else {
                let sent = send_plain(
                    &bot,
                    &ctx.metrics,
                    target,
                    "Партия в этом чате не найдена. Запустите /new_oneshot.",
                )
                .await?;
                schedule_error_cleanup(&bot, &ctx, chat, sent.id).await;
                cmd_guard.mark_ok();
                return Ok(());
            };
            Box::pin(cmd_campaign_views(&env, &campaign, cmd, &mut cmd_guard)).await
        }
    }
}

/// Handle Telegram group -> supergroup chat ID migration (e.g. when enabling Forum Topics).
pub fn handle_chat_migration(
    bot: TgBot,
    msg: Message,
    ctx: Arc<BotContext>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ResponseResult<()>> + Send>> {
    Box::pin(handle_chat_migration_inner(bot, msg, ctx))
}

#[tracing::instrument(skip_all, fields(chat_id = redact_chat_id_for_log(msg.chat.id.0)))]
async fn handle_chat_migration_inner(
    bot: TgBot,
    msg: Message,
    ctx: Arc<BotContext>,
) -> ResponseResult<()> {
    let storage = &ctx.coordinator.storage;
    let (old_id, new_id) = if let Some(to_id) = msg.migrate_to_chat_id() {
        (msg.chat.id.0, to_id.0)
    } else if let Some(from_id) = msg.migrate_from_chat_id() {
        (from_id.0, msg.chat.id.0)
    } else {
        return Ok(());
    };
    if old_id == new_id {
        return Ok(());
    }
    ctx.cleanup.cancel_chat(old_id).await;
    match storage.migrate_chat(old_id, new_id).await {
        Ok(rows) => {
            tracing::info!(
                old_chat_id = redact_chat_id_for_log(old_id),
                new_chat_id = redact_chat_id_for_log(new_id),
                migrated_campaigns = rows,
                "migrated group chat state to supergroup"
            );
            if rows > 0
                && let Ok(Some(campaign)) = storage.get_campaign_by_chat(new_id).await
            {
                ctx.stakes_messages
                    .lock()
                    .await
                    .retain(|(cid, _, _), _| cid != &campaign.id);
                let _ = storage.clear_window_stakes_messages(&campaign.id).await;
                if let Ok(Some(open)) = storage.get_open_window(&campaign.id).await {
                    let target = ChatTarget::from_db(new_id, campaign.telegram_thread_id);
                    let mut notice = format!(
                        "<b>Чат обновлен до супергруппы, партия «{}» перенесена.</b>\n",
                        escape_html(&campaign.name)
                    );
                    let _ = writeln!(notice, "Открыт текущий ход ({}).", kind_label(open.kind));
                    notice.push_str(
                        "Чтобы продолжить, ответьте реплаем на это сообщение или перенесите игру в нужный топик командой /topic.",
                    );
                    if let Ok(sent) =
                        send_text_html(&bot, &ctx.metrics, target, &notice, None).await
                    {
                        record_window_prompt_message(storage, &campaign.id, &open.id, sent.id)
                            .await;
                    }
                }
            }
        }
        Err(err) => {
            tracing::warn!(
                old_chat_id = redact_chat_id_for_log(old_id),
                new_chat_id = redact_chat_id_for_log(new_id),
                error = %err,
                "migrate_chat failed"
            );
        }
    }
    Ok(())
}

pub fn handle_reply_action(
    bot: TgBot,
    msg: Message,
    ctx: Arc<BotContext>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ResponseResult<()>> + Send>> {
    Box::pin(handle_action_inner(bot, msg, ctx, false))
}

pub fn handle_edited_action(
    bot: TgBot,
    msg: Message,
    ctx: Arc<BotContext>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ResponseResult<()>> + Send>> {
    Box::pin(handle_action_inner(bot, msg, ctx, true))
}

async fn set_reaction_best_effort(
    bot: &TgBot,
    metrics: &Metrics,
    chat: ChatId,
    msg_id: MessageId,
    emoji: Option<&str>,
) {
    let list = match emoji {
        Some(e) => vec![ReactionType::Emoji {
            emoji: e.to_owned(),
        }],
        None => Vec::new(),
    };
    let _ = observe_tg(
        metrics,
        "setMessageReaction",
        bot.set_message_reaction(chat, msg_id).reaction(list).send(),
    )
    .await;
}

#[allow(clippy::too_many_lines)]
async fn handle_action_inner(
    bot: TgBot,
    msg: Message,
    ctx: Arc<BotContext>,
    is_edit: bool,
) -> ResponseResult<()> {
    let ui_t0 = std::time::Instant::now();
    let Some(from) = msg.from.as_ref() else {
        return Ok(());
    };
    let Some(text) = msg.text() else {
        return Ok(());
    };
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.starts_with('/') {
        return Ok(());
    }

    let is_private = msg.chat.is_private();
    let target = ChatTarget::from_message(&msg);
    let chat = target.chat_id;

    if !is_private {
        let valid_reply = if let Some(bot_id) = ctx.bot_id() {
            is_real_reply_to_bot(&msg, bot_id)
        } else if let Some(reply) = msg.reply_to_message() {
            let is_topic_root =
                msg.is_topic_message && Some(reply.id) == msg.thread_id.map(|t| t.0);
            reply.from.as_ref().is_some_and(|f| f.is_bot)
                && reply.forum_topic_created().is_none()
                && !is_topic_root
        } else {
            false
        };
        if !valid_reply {
            return Ok(());
        }
        if let Some(reply) = msg.reply_to_message()
            && ctx.is_service_message(chat, reply.id).await
        {
            return Ok(());
        }
    }

    let user = to_domain_user(from.id.0);
    let now = now_ms();
    let storage = &ctx.coordinator.storage;
    let (chat_type_lbl, chat_type_str, chat_title) = chat_meta(&msg.chat);
    ctx.metrics.record_update(
        if is_edit {
            UpdateKind::EditedMessage
        } else {
            UpdateKind::Message
        },
        chat_type_lbl,
    );
    let _ = storage
        .upsert_bot_chat(chat.0, chat_type_str, chat_title, "active", now)
        .await;

    let Some(campaign) =
        try_or_report!(storage.get_campaign_by_chat(chat.0).await, bot, target, ctx)
    else {
        return Ok(());
    };

    // Ignore replies posted in an unrelated forum topic.
    if !is_private && campaign.telegram_thread_id != target.thread_id_i32() {
        return Ok(());
    }

    let span = tracing::info_span!(
        "handle_action",
        chat_id = redact_chat_id_for_log(chat.0),
        campaign_id = %campaign.id.0,
        is_edit = is_edit,
    );
    let trimmed = trimmed.to_owned();
    let storage = &ctx.coordinator.storage;
    let ctx_ref = &ctx;
    let msg_ref = &msg;
    let chat_title_owned = chat_title.map(str::to_owned);
    Box::pin(tracing::Instrument::instrument(async move {
    let trimmed = trimmed.as_str();
    let ctx = ctx_ref;
    let msg = msg_ref;
    let chat_title = chat_title_owned.as_deref();
    if is_non_personal_group_sender(msg) {
        return reject_anonymous_player(&bot, target, ctx).await;
    }

    if trimmed.chars().count() > MAX_ACTION_CHARS {
        let sent = send_plain(
            &bot,
            &ctx.metrics,
            target,
            "Заявка слишком длинная (максимум 1500 символов). Сократите описание действия и отправьте снова.",
        )
        .await?;
        schedule_error_cleanup(&bot, ctx, chat, sent.id).await;
        return Ok(());
    }

    let open_window = storage.get_open_window(&campaign.id).await.ok().flatten();
    if !is_private
        && !campaign.members.contains_key(&user)
        && open_window.as_ref().is_some_and(|w| {
            w.status == dnd_domain::window::WindowStatus::Open && now < w.deadline_ms
        })
    {
        if !is_edit {
            send_one_tap_join_prompt(&bot, ctx, target, &campaign, now, Some(msg.id)).await;
        }
        return Ok(());
    }
    if is_edit {
        let Some(ref open) = open_window else {
            return Ok(());
        };
        if open
            .scoreboard_message_id
            .is_some_and(|boundary| i64::from(msg.id.0) <= boundary)
        {
            return Ok(());
        }
        if let Some(PlayerSlotState::ActionRecorded {
            source_message_id, ..
        }) = open.slots.get(&user)
            && *source_message_id != i64::from(msg.id.0)
        {
            return Ok(());
        }
    }
    if is_private && open_window.is_none() {
        return Ok(());
    }

    if let Some(reply) = msg.reply_to_message()
        && let Some(ref open) = open_window
        && open
            .scoreboard_message_id
            .is_some_and(|boundary| i64::from(reply.id.0) < boundary)
    {
        if is_edit {
            return Ok(());
        }
        let mut notice = format!(
            "<b>Это сообщение относится к прошлому ходу, он уже закрыт.</b>\nСейчас открыт текущий ход ({}).",
            kind_label(open.kind),
        );
        if let Ok(Some(summary)) = storage.get_latest_episode_summary(&campaign.id).await {
            let recent: Vec<&str> = summary
                .entries
                .iter()
                .rev()
                .take(2)
                .map(|entry| entry.text.as_str())
                .collect();
            if !recent.is_empty() {
                notice.push_str("\n\n<b>Что изменилось:</b>");
                for item in recent.into_iter().rev() {
                    let _ = write!(notice, "\n- {}", escape_html(item));
                }
            }
        }
        notice.push_str(
            "\n\nЧтобы походить в текущем ходе, ответьте реплаем на последнее сообщение мастера.",
        );
        let sent = send_text_html(&bot, &ctx.metrics, target, &notice, None).await?;
        schedule_service_cleanup(&bot, ctx, chat, sent.id).await;
        return Ok(());
    }

    // Visual ack via valid Bot API 10.5 reaction ("👀" -> "✍" or "👌", clear on error).
    if !is_edit {
        set_reaction_best_effort(&bot, &ctx.metrics, chat, msg.id, Some("👀")).await;
    }

    let (window_id, action_rev, stakes) = match Box::pin(ctx.coordinator.submit_action(
        &campaign.id,
        user,
        trimmed.to_owned(),
        i64::from(msg.id.0),
        now,
    ))
    .await
    {
        Ok(SubmitOutcome::ActionRecorded {
            window_id,
            action_rev,
            stakes,
        }) => (window_id, action_rev, stakes),
        Ok(SubmitOutcome::QuestionAnswered { answer }) => {
            if !is_edit {
                set_reaction_best_effort(&bot, &ctx.metrics, chat, msg.id, Some("👌")).await;
            }
            send_markdown_chunked(&bot, &ctx.metrics, target, &answer, Some(msg.id)).await?;
            return Ok(());
        }
        Err(EngineError::NoOpenWindow) => {
            if !is_edit {
                set_reaction_best_effort(&bot, &ctx.metrics, chat, msg.id, None).await;
            }
            let sent = send_plain(&bot, &ctx.metrics, target, "Сейчас нет активного хода.").await?;
            schedule_error_cleanup(&bot, ctx, chat, sent.id).await;
            return Ok(());
        }
        Err(err) => {
            if !is_edit {
                set_reaction_best_effort(&bot, &ctx.metrics, chat, msg.id, Some("🤔")).await;
            }
            return report_error_with_ctx(&bot, target, ctx, err).await;
        }
    };

    if !is_edit {
        set_reaction_best_effort(&bot, &ctx.metrics, chat, msg.id, Some("✍")).await;
    }

    let fresh_window = storage.get_open_window(&campaign.id).await.ok().flatten();
    let expires_at = fresh_window.as_ref().map_or_else(
        || now.saturating_add(CALLBACK_TTL_MS),
        |w| callback_expiry_for_window(w, now),
    );

    let row = try_or_report!(
        stakes_buttons(
            ctx.as_ref(),
            &campaign.id,
            &window_id,
            user,
            action_rev,
            msg.id,
            &stakes,
            expires_at,
            false,
        )
        .await,
        bot,
        target,
        ctx
    );
    let show_safe_option = row.len() > 1;
    let chars = storage
        .list_characters(&campaign.id)
        .await
        .unwrap_or_default();
    let mut rows = vec![row];
    if stakes.requires_roll() {
        let has_inspiration = chars
            .iter()
            .find(|c| c.owner == user)
            .is_some_and(|c| c.inspiration);
        let already_aided = storage
            .get_campaign_projection(&campaign.id)
            .await
            .ok()
            .flatten()
            .is_some_and(|p| p.aided_users.contains_key(&user));
        if has_inspiration && !already_aided {
            rows.push(vec![InlineKeyboardButton::callback(
                "✨ Потратить вдохновение (+преимущество)",
                format!("{CB_PREFIX_INSPIRATION}spend"),
            )]);
        }
    }
    let edit_token = short_token();
    let cancel_token = short_token();
    let mut slot_row = Vec::new();
    if storage
        .put_ui_callback(&UiCallback {
            token: edit_token.clone(),
            campaign_id: campaign.id.clone(),
            user_id: user,
            action_kind: "slot_edit".to_string(),
            payload: json!({
                "window_id": window_id.0,
                "action_rev": action_rev,
                "source_message_id": msg.id.0,
            }),
            expires_at_ms: expires_at,
        })
        .await
        .is_ok()
    {
        slot_row.push(InlineKeyboardButton::callback(
            "Изменить",
            format!("{CB_PREFIX_SLOT_EDIT}{edit_token}"),
        ));
    }
    if storage
        .put_ui_callback(&UiCallback {
            token: cancel_token.clone(),
            campaign_id: campaign.id.clone(),
            user_id: user,
            action_kind: "slot_cancel".to_string(),
            payload: json!({
                "window_id": window_id.0,
                "action_rev": action_rev,
                "source_message_id": msg.id.0,
            }),
            expires_at_ms: expires_at,
        })
        .await
        .is_ok()
    {
        slot_row.push(InlineKeyboardButton::callback(
            "Отменить",
            format!("{CB_PREFIX_SLOT_CANCEL}{cancel_token}"),
        ));
    }
    if !slot_row.is_empty() {
        rows.push(slot_row);
    }
    let keyboard = InlineKeyboardMarkup::new(rows);
    let names: HashMap<UserId, String> = chars.into_iter().map(|c| (c.owner, c.name)).collect();
    let hero_name = names.get(&user).map(String::as_str);
    let card_html = format_stakes_card(hero_name, &stakes, show_safe_option);

    let key = (campaign.id.clone(), user, window_id.clone());
    let cached_msg = { ctx.stakes_messages.lock().await.get(&key).copied() };
    let db_msg = fresh_window
        .as_ref()
        .and_then(|w| w.slot_stakes_message_id(user))
        .and_then(|id| i32::try_from(id).ok())
        .map(MessageId);
    let existing_msg = cached_msg.or(db_msg);

    if existing_msg.is_some() {
        ctx.metrics.record_action_edited();
    } else {
        ctx.metrics.record_turn_submitted();
        let _ = storage.increment_chat_activity(chat.0, 1, 0, 0, now).await;
    }
    log_biz_event(
        if existing_msg.is_some() {
            "action_edited"
        } else {
            "turn_submitted"
        },
        chat.0,
        chat_title,
        Some(&campaign.id.0),
        "player reply recorded",
    );

    if let Some(msg_id) = existing_msg {
        ctx.cleanup.cancel(chat, msg_id, &ctx.metrics).await;
        if observe_tg(
            &ctx.metrics,
            "editMessageText",
            bot.edit_message_text(chat, msg_id, &card_html)
                .parse_mode(ParseMode::Html)
                .reply_markup(keyboard.clone())
                .send(),
        )
        .await
        .is_ok()
        {
            ctx.metrics.record_play_stage_duration(
                dnd_telemetry::GameModeLabel::D20,
                fresh_window.as_ref().map_or_else(
                    || dnd_telemetry::PartySizeLabel::from_count(campaign.members.len()),
                    crate::active_party_size,
                ),
                dnd_telemetry::PlayStageLabel::UiReply,
                ui_t0.elapsed().as_secs_f64(),
            );
            return Ok(());
        }
    }
    let sent = send_text_html_reply(
        &bot,
        &ctx.metrics,
        target,
        &card_html,
        Some(keyboard),
        Some(msg.id),
    )
    .await?;
    if existing_msg.is_none() && should_record_slot_started(is_edit, false, action_rev) {
        let party = fresh_window.as_ref().map_or_else(
            || dnd_telemetry::PartySizeLabel::from_count(campaign.members.len()),
            crate::active_party_size,
        );
        ctx.metrics.record_play_event(
            dnd_telemetry::GameModeLabel::D20,
            party,
            dnd_telemetry::InputSourceLabel::TextReply,
            dnd_telemetry::PlayEventLabel::SlotStarted,
        );
        ctx.metrics.record_play_stage_duration(
            dnd_telemetry::GameModeLabel::D20,
            party,
            dnd_telemetry::PlayStageLabel::UiReply,
            ui_t0.elapsed().as_secs_f64(),
        );
    }
    {
        let mut map = ctx.stakes_messages.lock().await;
        if map.len() >= 1024 {
            map.clear();
        }
        map.insert(key, sent.id);
    }
    let _ = ctx
        .coordinator
        .set_slot_stakes_message_id(&campaign.id, &window_id, user, i64::from(sent.id.0))
        .await;
    Ok(())
    }, span))
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn stakes_buttons(
    ctx: &BotContext,
    campaign_id: &CampaignId,
    window_id: &WindowId,
    user_id: UserId,
    action_rev: u32,
    reply_to: MessageId,
    stakes: &dnd_domain::window::StakesProposal,
    expires_at_ms: u64,
    private_stakes: bool,
) -> Result<Vec<InlineKeyboardButton>, dnd_storage::StorageError> {
    let risky = stakes.requires_roll();
    let confirm = if risky {
        "🎲 Рискнуть"
    } else {
        "✅ Подтвердить действие"
    };
    let mut row = Vec::new();
    for (kind, prefix, label) in [
        ("roll_now", CB_PREFIX_ROLL, confirm),
        ("safe_fallback", CB_PREFIX_SAFE, "🛡 Безопасно"),
    ] {
        if kind == "safe_fallback" && (!risky || stakes.safe_fallback.trim().is_empty()) {
            continue;
        }
        let token = short_token();
        let registered = ctx
            .coordinator
            .storage
            .put_ui_callback(&UiCallback {
                token: token.clone(),
                campaign_id: campaign_id.clone(),
                user_id,
                action_kind: kind.to_owned(),
                expires_at_ms,
                payload: json!({"window_id": window_id.0, "action_rev": action_rev,
                    "reply_to": reply_to.0, "private_stakes": private_stakes}),
            })
            .await;
        if kind == "roll_now" {
            registered?;
        } else if registered.is_err() {
            break;
        }
        row.push(InlineKeyboardButton::callback(
            label,
            format!("{prefix}{token}"),
        ));
    }
    Ok(row)
}

pub fn handle_callback(
    bot: TgBot,
    q: CallbackQuery,
    ctx: Arc<BotContext>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ResponseResult<()>> + Send>> {
    Box::pin(handle_callback_inner(bot, q, ctx))
}

#[allow(clippy::too_many_lines)]
async fn handle_v012_callback(
    bot: &TgBot,
    q: &CallbackQuery,
    ctx: &Arc<BotContext>,
    data: &str,
    user: UserId,
) -> ResponseResult<()> {
    if let Some(secret_id) = data.strip_prefix(CB_PREFIX_SECRET) {
        crate::v012::deliver_secret_ephemeral_or_deeplink(
            bot,
            &ctx.metrics,
            &ctx.coordinator.storage,
            q,
            secret_id,
            ctx.bot_username(),
        )
        .await;
        return Ok(());
    }
    if let Some(product_id) = data.strip_prefix(CB_PREFIX_PAY) {
        let _ = bot.answer_callback_query(q.id.clone()).send().await;
        if ctx.monetization.stars_payments_enabled
            && let Some(msg) = q.message.as_ref()
            && let Err(err) = crate::v012::send_stars_invoice(
                bot,
                &ctx.metrics,
                msg.chat().id,
                user.0,
                product_id,
            )
            .await
        {
            let target = ChatTarget::from_db(msg.chat().id.0, None);
            let _ = send_plain(
                bot,
                &ctx.metrics,
                target,
                &format!("Не удалось открыть счет: {err}"),
            )
            .await;
        }
        return Ok(());
    }
    if let Some(tone_arg) = data.strip_prefix(CB_PREFIX_TONE) {
        use teloxide::payloads::EditMessageReplyMarkupSetters as _;
        let _ = bot.answer_callback_query(q.id.clone()).send().await;
        if let Some(msg) = q.message.as_ref() {
            let (tone, theme_opt) = crate::v012::parse_tone_callback(tone_arg);
            let kb =
                crate::v012::adventure_format_keyboard_with_tone(theme_opt.unwrap_or(""), tone);
            if let Err(err) = observe_tg(
                &ctx.metrics,
                "editMessageReplyMarkup",
                bot.edit_message_reply_markup(msg.chat().id, msg.id())
                    .reply_markup(kb)
                    .send(),
            )
            .await
                && !err.to_string().contains("message is not modified")
            {
                tracing::warn!(error = %err, "tone picker edit failed");
            }
        }
        return Ok(());
    }
    if let Some(fmt_arg) = data.strip_prefix(CB_PREFIX_FORMAT) {
        let _ = observe_tg(
            &ctx.metrics,
            "answerCallbackQuery",
            bot.answer_callback_query(q.id.clone()).send(),
        )
        .await;
        if let Some(msg) = q.message.as_ref() {
            let (fmt_choice, tone, theme_opt) = crate::v012::parse_format_callback_choice(fmt_arg);
            let chat_id = msg.chat().id.0;
            let thread_id = msg
                .regular_message()
                .and_then(|m| m.thread_id)
                .map(|t| t.0.0);
            let is_private = chat_id > 0;
            let target = ChatTarget::from_db(chat_id, thread_id);
            let is_picker_msg = msg
                .regular_message()
                .and_then(|m| m.text())
                .is_some_and(|t| t.contains("Выберите формат"));
            if let Ok(Some(prev)) = ctx.coordinator.storage.get_campaign_by_chat(chat_id).await
                && let Ok(Some(open_window)) =
                    ctx.coordinator.storage.get_open_window(&prev.id).await
            {
                if is_picker_msg {
                    clear_inline_buttons(bot, &ctx.metrics, msg.chat().id, msg.id()).await;
                }
                let _ =
                    send_active_oneshot(bot, target, ctx, &prev, &open_window, user, "", now_ms())
                        .await;
                return Ok(());
            }
            let c_mode = match fmt_choice {
                crate::v012::FormatChoice::Starter => {
                    let prev_unfinished =
                        unfinished_paused_campaign_party(&ctx.coordinator.storage, chat_id).await;
                    if !is_picker_msg && prev_unfinished.is_some() {
                        let notice = format!(
                            "В этом чате есть приостановленная партия. Продолжить ее можно командой /resume.\n\n{}",
                            crate::v012::format_picker_text()
                        );
                        if let Ok(sent) = send_text_html(
                            bot,
                            &ctx.metrics,
                            target,
                            &notice,
                            Some(crate::v012::adventure_format_keyboard_with_tone("", tone)),
                        )
                        .await
                        {
                            schedule_service_cleanup(bot, ctx, target.chat_id, sent.id).await;
                        }
                        return Ok(());
                    }
                    let Some(_gen_guard) = ctx.try_begin_generation(chat_id) else {
                        if let Ok(sent) = send_plain(
                            bot,
                            &ctx.metrics,
                            target,
                            "Приключение уже генерируется для этого чата, подождите несколько секунд.",
                        )
                        .await
                        {
                            schedule_service_cleanup(bot, ctx, target.chat_id, sent.id).await;
                        }
                        return Ok(());
                    };
                    if is_picker_msg {
                        clear_inline_buttons(bot, &ctx.metrics, msg.chat().id, msg.id()).await;
                    }
                    match Box::pin(ctx.coordinator.start_oneshot_with_length_and_tone(
                        chat_id,
                        thread_id,
                        user,
                        WindowPreset::Standard12h,
                        OneshotMode::Starter,
                        dnd_domain::model::CampaignMode::Oneshot,
                        tone,
                        now_ms(),
                    ))
                    .await
                    {
                        Ok((camp, win)) => {
                            if let Some((prev_id, prev_party)) = prev_unfinished
                                && prev_id != camp.id
                            {
                                crate::delivery::record_campaign_abandoned_once(
                                    &ctx.coordinator.storage,
                                    &ctx.metrics,
                                    &prev_id,
                                    prev_party,
                                    dnd_telemetry::InputSourceLabel::Callback,
                                )
                                .await;
                            }
                            ctx.metrics.record_play_event(
                                dnd_telemetry::GameModeLabel::D20,
                                dnd_telemetry::PartySizeLabel::from_count(win.slots.len()),
                                dnd_telemetry::InputSourceLabel::Callback,
                                dnd_telemetry::PlayEventLabel::CampaignStarted,
                            );
                            let _ = send_started_oneshot(
                                bot,
                                target,
                                ctx,
                                &camp,
                                &win,
                                is_private,
                                now_ms(),
                            )
                            .await;
                        }
                        Err(EngineError::ActiveOneshot { campaign, window }) => {
                            let _ = send_active_oneshot(
                                bot,
                                target,
                                ctx,
                                &campaign,
                                &window,
                                user,
                                "",
                                now_ms(),
                            )
                            .await;
                        }
                        Err(err) => {
                            let _ = report_error_with_ctx(bot, target, ctx, err).await;
                        }
                    }
                    return Ok(());
                }
                crate::v012::FormatChoice::Generated(m) => m,
            };
            if let Err(reason) = crate::v012::check_generation_quota(
                &ctx.coordinator.storage,
                &ctx.monetization,
                chat_id,
                c_mode,
                now_ms(),
            )
            .await
            {
                let _ = send_plain(bot, &ctx.metrics, target, &reason).await;
                return Ok(());
            }
            let Some(gen_guard) = ctx.try_begin_generation(chat_id) else {
                if let Ok(sent) = send_plain(
                    bot,
                    &ctx.metrics,
                    target,
                    "Приключение уже генерируется для этого чата, подождите несколько секунд.",
                )
                .await
                {
                    schedule_service_cleanup(bot, ctx, target.chat_id, sent.id).await;
                }
                return Ok(());
            };
            if is_picker_msg {
                clear_inline_buttons(bot, &ctx.metrics, msg.chat().id, msg.id()).await;
            }
            let bg_bot = bot.clone();
            let bg_ctx = ctx.clone();
            let owned_theme = theme_opt.map(str::to_owned);
            ctx.tasks.spawn(async move {
                let _gen_guard = gen_guard;
                let progress =
                    GenerationProgress::start(&bg_bot, bg_ctx.metrics.clone(), target, now_ms())
                        .await;
                let prev_unfinished =
                    unfinished_paused_campaign_party(&bg_ctx.coordinator.storage, chat_id).await;
                let res = Box::pin(bg_ctx.coordinator.start_oneshot_with_length_and_tone(
                    chat_id,
                    thread_id,
                    user,
                    WindowPreset::Standard12h,
                    OneshotMode::Generated {
                        theme: owned_theme.as_deref(),
                    },
                    c_mode,
                    tone,
                    now_ms(),
                ))
                .await;
                if let Some(p) = progress {
                    p.finish(&bg_ctx).await;
                }
                match res {
                    Ok((camp, win)) => {
                        if let Some((prev_id, prev_party)) = prev_unfinished
                            && prev_id != camp.id
                        {
                            crate::delivery::record_campaign_abandoned_once(
                                &bg_ctx.coordinator.storage,
                                &bg_ctx.metrics,
                                &prev_id,
                                prev_party,
                                dnd_telemetry::InputSourceLabel::System,
                            )
                            .await;
                        }
                        bg_ctx.metrics.record_play_event(
                            dnd_telemetry::GameModeLabel::D20,
                            dnd_telemetry::PartySizeLabel::from_count(win.slots.len()),
                            dnd_telemetry::InputSourceLabel::Callback,
                            dnd_telemetry::PlayEventLabel::CampaignStarted,
                        );
                        if bg_ctx.monetization.stars_payments_enabled
                            && matches!(
                                c_mode,
                                dnd_domain::model::CampaignMode::Evening
                                    | dnd_domain::model::CampaignMode::Saga
                            )
                            && !bg_ctx
                                .coordinator
                                .storage
                                .consume_chat_credit(chat_id, c_mode)
                                .await
                                .unwrap_or(false)
                        {
                            tracing::warn!(
                                chat_id,
                                mode = ?c_mode,
                                "campaign created but credit deduction returned false"
                            );
                        }
                        let _ = send_started_oneshot(
                            &bg_bot,
                            target,
                            &bg_ctx,
                            &camp,
                            &win,
                            is_private,
                            now_ms(),
                        )
                        .await;
                    }
                    Err(EngineError::ActiveOneshot { campaign, window }) => {
                        let _ = send_active_oneshot(
                            &bg_bot,
                            target,
                            &bg_ctx,
                            &campaign,
                            &window,
                            user,
                            "",
                            now_ms(),
                        )
                        .await;
                    }
                    Err(err) => {
                        let _ = report_error_with_ctx(&bg_bot, target, &bg_ctx, err).await;
                    }
                }
            });
        }
        return Ok(());
    }
    if let Some(msg) = q.message.as_ref() {
        let target = ChatTarget::from_db(msg.chat().id.0, None);
        let storage = &ctx.coordinator.storage;
        let camp_opt = storage
            .get_campaign_by_chat(msg.chat().id.0)
            .await
            .ok()
            .flatten();
        let Some(camp) = camp_opt else {
            let _ = bot
                .answer_callback_query(q.id.clone())
                .text("Нет активной партии.")
                .show_alert(true)
                .send()
                .await;
            return Ok(());
        };
        let resolve_lock = ctx.campaign_resolve_lock(&camp.id).await;
        let _resolve_guard = resolve_lock.lock().await;
        let reply_text = if let Some(ability_id) = data.strip_prefix(CB_PREFIX_ABILITY) {
            ctx.coordinator
                .use_class_ability(&camp.id, user, ability_id, None, now_ms())
                .await
                .map_err(|e| v012_callback_alert(&e))
        } else if let Some(target_uid) = data
            .strip_prefix(CB_PREFIX_AID)
            .and_then(|s| s.parse::<i64>().ok())
        {
            let ui_t0 = std::time::Instant::now();
            let aid_res = ctx
                .coordinator
                .aid_ally(&camp.id, user, UserId(target_uid), now_ms())
                .await;
            ctx.metrics.record_play_stage_duration(
                dnd_telemetry::GameModeLabel::D20,
                dnd_telemetry::PartySizeLabel::from_count(camp.members.len()),
                dnd_telemetry::PlayStageLabel::UiReply,
                ui_t0.elapsed().as_secs_f64(),
            );
            if aid_res.is_ok() {
                ctx.metrics.record_play_event(
                    dnd_telemetry::GameModeLabel::D20,
                    dnd_telemetry::PartySizeLabel::from_count(camp.members.len()),
                    dnd_telemetry::InputSourceLabel::Callback,
                    dnd_telemetry::PlayEventLabel::AssistConfirmed,
                );
            }
            aid_res.map_err(|e| v012_callback_alert(&e))
        } else if let Some(downed_uid) = data
            .strip_prefix(CB_PREFIX_REVIVE)
            .and_then(|s| s.parse::<i64>().ok())
        {
            ctx.coordinator
                .revive_ally(&camp.id, user, UserId(downed_uid), now_ms())
                .await
                .map_err(|e| v012_callback_alert(&e))
        } else if let Some(rest_kind) = data.strip_prefix(CB_PREFIX_REST) {
            let is_long = rest_kind == "long";
            ctx.coordinator
                .take_party_rest(&camp.id, user, is_long, now_ms())
                .await
                .map_err(|e| v012_callback_alert(&e))
        } else if let Some(perk_arg) = data.strip_prefix(CB_PREFIX_PERK) {
            if let Some((uid_s, perk_id)) = perk_arg.split_once(':')
                && uid_s.parse::<i64>().ok() == Some(user.0)
            {
                ctx.coordinator
                    .apply_level_perk(&camp.id, user, perk_id, now_ms())
                    .await
                    .map_err(|e| v012_callback_alert(&e))
            } else {
                Err("Эта кнопка предназначена другому игроку.".to_owned())
            }
        } else if let Some(owner_s) = data.strip_prefix(CB_PREFIX_SHARE_HERO) {
            if owner_s.parse::<i64>().ok() == Some(user.0) {
                if let Ok(chars) = storage.list_characters(&camp.id).await
                    && let Some(sheet) = chars.into_iter().find(|c| c.owner == user)
                {
                    let _ =
                        send_text_html(bot, &ctx.metrics, target, &format_hero_card(&sheet), None)
                            .await;
                    let _ = bot.answer_callback_query(q.id.clone()).send().await;
                    return Ok(());
                }
                Err("Герой не найден.".to_owned())
            } else {
                Err("Поделиться карточкой может только ее владелец.".to_owned())
            }
        } else {
            ctx.coordinator
                .spend_inspiration_now(&camp.id, user, now_ms())
                .await
                .map_err(|e| v012_callback_alert(&e))
        };
        match reply_text {
            Ok(text) => {
                let _ = bot.answer_callback_query(q.id.clone()).send().await;
                let _ = send_plain(bot, &ctx.metrics, target, &text).await;
            }
            Err(err) => {
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text(err)
                    .show_alert(true)
                    .send()
                    .await;
            }
        }
    }
    Ok(())
}

#[tracing::instrument(skip_all)]
async fn handle_callback_inner(
    bot: TgBot,
    q: CallbackQuery,
    ctx: Arc<BotContext>,
) -> ResponseResult<()> {
    let user = to_domain_user(q.from.id.0);
    let (cb_chat_type, cb_chat_title) =
        q.message
            .as_ref()
            .map_or((ChatTypeLabel::Group, None), |m| {
                let meta = chat_meta(m.chat());
                (meta.0, meta.2)
            });
    ctx.metrics
        .record_update(UpdateKind::CallbackQuery, cb_chat_type);

    let Some(data) = q.data.as_deref() else {
        return Ok(());
    };
    if data == CB_NOOP_DISABLED {
        let _ = observe_tg(
            &ctx.metrics,
            "answerCallbackQuery",
            bot.answer_callback_query(q.id).send(),
        )
        .await;
        return Ok(());
    }
    if crate::scene_controls::is_scene_control_callback(data) {
        Box::pin(crate::scene_controls::handle_scene_callback(
            &bot, &q, &ctx, data, user,
        ))
        .await;
        return Ok(());
    }
    if let Some(details_payload) = data.strip_prefix(CB_PREFIX_DETAILS) {
        Box::pin(crate::short_post::handle_details_callback(
            &bot,
            &ctx.metrics,
            &ctx.coordinator.storage,
            &ctx.ephemeral_panels,
            &q,
            details_payload,
            ctx.bot_username(),
            false,
        ))
        .await;
        return Ok(());
    }
    if let Some(page_payload) = data.strip_prefix(CB_PREFIX_DETAILS_PAGE) {
        Box::pin(crate::short_post::handle_details_callback(
            &bot,
            &ctx.metrics,
            &ctx.coordinator.storage,
            &ctx.ephemeral_panels,
            &q,
            page_payload,
            ctx.bot_username(),
            true,
        ))
        .await;
        return Ok(());
    }
    if data.starts_with(CB_PREFIX_SECRET)
        || data.starts_with(CB_PREFIX_PAY)
        || data.starts_with(CB_PREFIX_FORMAT)
        || data.starts_with(CB_PREFIX_TONE)
        || data.starts_with(CB_PREFIX_ABILITY)
        || data.starts_with(CB_PREFIX_AID)
        || data.starts_with(CB_PREFIX_REVIVE)
        || data.starts_with(CB_PREFIX_REST)
        || data.starts_with(CB_PREFIX_PERK)
        || data.starts_with(CB_PREFIX_SHARE_HERO)
        || data.starts_with(CB_PREFIX_INSPIRATION)
    {
        return Box::pin(handle_v012_callback(&bot, &q, &ctx, data, user)).await;
    }
    Box::pin(handle_ui_token_callback(
        &bot,
        &q,
        &ctx,
        data,
        user,
        cb_chat_title,
    ))
    .await
}

#[allow(clippy::too_many_lines)]
async fn handle_ui_token_callback(
    bot: &TgBot,
    q: &CallbackQuery,
    ctx: &Arc<BotContext>,
    data: &str,
    user: UserId,
    cb_chat_title: Option<&str>,
) -> ResponseResult<()> {
    let ui_t0 = std::time::Instant::now();
    let cancel_token = data
        .strip_prefix(CB_PREFIX_RESTART_CANCEL)
        .or_else(|| data.strip_prefix(CANCEL_ONESHOT_PREFIX));
    let token = cancel_token
        .or_else(|| data.strip_prefix(CB_PREFIX_ROLL))
        .or_else(|| data.strip_prefix(CB_PREFIX_SAFE))
        .or_else(|| data.strip_prefix(CB_PREFIX_JOIN))
        .or_else(|| data.strip_prefix(CB_PREFIX_VOTE))
        .or_else(|| data.strip_prefix(CB_PREFIX_RESTART_OK))
        .unwrap_or(data);

    let callback_target = q
        .message
        .as_ref()
        .and_then(|m| m.regular_message())
        .map(ChatTarget::from_message);
    let callback_msg_id = q
        .message
        .as_ref()
        .map(teloxide::types::MaybeInaccessibleMessage::id);
    let is_private_cb = q.message.as_ref().is_some_and(|m| m.chat().is_private());

    if cancel_token.is_none() && token == INFO_RULES_CALLBACK {
        let _ = observe_tg(
            &ctx.metrics,
            "answerCallbackQuery",
            bot.answer_callback_query(q.id.clone()).send(),
        )
        .await;
        if let Some(msg) = q.message.as_ref() {
            let target =
                callback_target.unwrap_or_else(|| ChatTarget::from_db(msg.chat().id.0, None));
            let sent = send_text_html(
                bot,
                &ctx.metrics,
                target,
                &rules_guide_html(ctx.donate_url.as_deref()),
                None,
            )
            .await?;
            schedule_service_cleanup(bot, ctx, target.chat_id, sent.id).await;
        }
        return Ok(());
    }
    if cancel_token.is_none() && token == INFO_NEW_PICKER_CALLBACK {
        let _ = observe_tg(
            &ctx.metrics,
            "answerCallbackQuery",
            bot.answer_callback_query(q.id.clone()).send(),
        )
        .await;
        if let Some(msg) = q.message.as_ref() {
            let target =
                callback_target.unwrap_or_else(|| ChatTarget::from_db(msg.chat().id.0, None));
            let storage = &ctx.coordinator.storage;
            if let Ok(Some(prev)) = storage.get_campaign_by_chat(target.chat_id.0).await
                && let Ok(Some(open_window)) = storage.get_open_window(&prev.id).await
            {
                send_active_oneshot(bot, target, ctx, &prev, &open_window, user, "", now_ms())
                    .await?;
            } else {
                send_text_html(
                    bot,
                    &ctx.metrics,
                    target,
                    crate::v012::format_picker_text(),
                    Some(crate::v012::adventure_format_keyboard_with_tone(
                        "",
                        CampaignTone::Classic,
                    )),
                )
                .await?;
                ctx.metrics.record_play_event(
                    dnd_telemetry::GameModeLabel::D20,
                    dnd_telemetry::PartySizeLabel::Solo,
                    dnd_telemetry::InputSourceLabel::Callback,
                    dnd_telemetry::PlayEventLabel::LobbyOpened,
                );
            }
        }
        return Ok(());
    }

    let storage = &ctx.coordinator.storage;
    let now = now_ms();
    let cb = match storage.get_ui_callback(token, now).await {
        Ok(Some(cb)) if cb.user_id == SHARED_BUTTON_USER || cb.user_id == user => {
            let _ = observe_tg(
                &ctx.metrics,
                "answerCallbackQuery",
                bot.answer_callback_query(q.id.clone()).send(),
            )
            .await;
            cb
        }
        Ok(Some(_)) => {
            let _ = observe_tg(
                &ctx.metrics,
                "answerCallbackQuery",
                bot.answer_callback_query(q.id.clone())
                    .text("Эта кнопка принадлежит другому игроку.")
                    .send(),
            )
            .await;
            return Ok(());
        }
        Ok(None) => {
            let _ = observe_tg(
                &ctx.metrics,
                "answerCallbackQuery",
                bot.answer_callback_query(q.id.clone())
                    .text("Кнопка устарела.")
                    .send(),
            )
            .await;
            return Ok(());
        }
        Err(err) => {
            tracing::warn!("get_ui_callback({token}): {err}");
            let _ = observe_tg(
                &ctx.metrics,
                "answerCallbackQuery",
                bot.answer_callback_query(q.id.clone()).send(),
            )
            .await;
            return Ok(());
        }
    };

    let Some(campaign) = storage.get_campaign(&cb.campaign_id).await.ok().flatten() else {
        return Ok(());
    };
    let target = callback_target.unwrap_or_else(|| {
        ChatTarget::from_db(campaign.telegram_chat_id, campaign.telegram_thread_id)
    });
    let chat = target.chat_id;

    if cancel_token.is_some() && cb.action_kind != "replace_oneshot" {
        return Ok(());
    }
    match cb.action_kind.as_str() {
        "replace_oneshot" => {
            if let Some(msg_id) = callback_msg_id {
                ctx.cleanup.cancel(chat, msg_id, &ctx.metrics).await;
            }
            let Some(callback_target) = callback_target else {
                return Ok(());
            };
            let requested_thread = cb.payload.get("thread_id").and_then(Value::as_i64);
            let Some(window_id) = cb.payload.get("window_id").and_then(Value::as_str) else {
                return Ok(());
            };
            if cb.user_id != user
                || callback_target.chat_id.0 != campaign.telegram_chat_id
                || callback_target.thread_id_i32().map(i64::from) != requested_thread
            {
                return Ok(());
            }
            if !try_or_report!(
                storage.consume_oneshot_confirmation(token, user, now).await,
                bot,
                target,
                ctx
            ) {
                let sent = send_plain(
                    bot,
                    &ctx.metrics,
                    target,
                    "Подтверждение уже использовано или устарело.",
                )
                .await?;
                schedule_error_cleanup(bot, ctx, chat, sent.id).await;
                return Ok(());
            }
            if let Some(msg_id) = callback_msg_id {
                clear_inline_buttons(bot, &ctx.metrics, chat, msg_id).await;
            }
            if cancel_token.is_some() {
                let sent =
                    send_plain(bot, &ctx.metrics, target, "Текущая партия продолжается.").await?;
                schedule_service_cleanup(bot, ctx, chat, sent.id).await;
                return Ok(());
            }
            let window_id = WindowId(window_id.to_owned());
            let requested_arg = cb
                .payload
                .get("arg")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if matches!(
                parse_oneshot_mode(&requested_arg),
                OneshotMode::Generated { .. }
            ) {
                let Some(gen_guard) = ctx.try_begin_generation(chat.0) else {
                    let sent = send_plain(
                        bot,
                        &ctx.metrics,
                        target,
                        "Приключение уже генерируется для этого чата, подождите несколько секунд.",
                    )
                    .await?;
                    schedule_error_cleanup(bot, ctx, chat, sent.id).await;
                    return Ok(());
                };
                let bg_bot = bot.clone();
                let bg_ctx = ctx.clone();
                let prev_campaign_id = cb.campaign_id.clone();
                let span = tracing::info_span!(
                    "oneshot.replace_generate",
                    chat_id = redact_chat_id_for_log(chat.0),
                    campaign_id = %prev_campaign_id.0,
                );
                ctx.tasks.spawn(
                    async move {
                        let _gen_guard = gen_guard;
                        let progress =
                            GenerationProgress::start(&bg_bot, bg_ctx.metrics.clone(), target, now)
                                .await;
                        let (tone, theme_rest) = CampaignTone::parse_prefix_ru(&requested_arg);
                        let mode = parse_oneshot_mode(theme_rest);
                        let old_party = bg_ctx
                            .coordinator
                            .storage
                            .get_campaign(&prev_campaign_id)
                            .await
                            .ok()
                            .flatten()
                            .map(|c| dnd_telemetry::PartySizeLabel::from_count(c.members.len()));
                        let replace_res =
                            Box::pin(bg_ctx.coordinator.replace_oneshot_with_mode_and_tone(
                                chat.0,
                                target.thread_id_i32(),
                                user,
                                &prev_campaign_id,
                                &window_id,
                                mode,
                                tone,
                                now_ms(),
                            ))
                            .await;
                        if let Some(p) = progress {
                            p.finish(&bg_ctx).await;
                        }
                        match replace_res {
                            Ok((campaign, window)) => {
                                if let Some(prev_party) = old_party {
                                    crate::delivery::record_campaign_abandoned_once(
                                        &bg_ctx.coordinator.storage,
                                        &bg_ctx.metrics,
                                        &prev_campaign_id,
                                        prev_party,
                                        dnd_telemetry::InputSourceLabel::Callback,
                                    )
                                    .await;
                                }
                                bg_ctx.metrics.record_play_event(
                                    dnd_telemetry::GameModeLabel::D20,
                                    dnd_telemetry::PartySizeLabel::from_count(window.slots.len()),
                                    dnd_telemetry::InputSourceLabel::System,
                                    dnd_telemetry::PlayEventLabel::CampaignStarted,
                                );
                                if let Err(err) = send_started_oneshot(
                                    &bg_bot,
                                    target,
                                    &bg_ctx,
                                    &campaign,
                                    &window,
                                    is_private_cb,
                                    now_ms(),
                                )
                                .await
                                {
                                    tracing::warn!(
                                        chat_id = redact_chat_id_for_log(chat.0),
                                        campaign_id = %campaign.id.0,
                                        error = %err,
                                        "send_started_oneshot after replace failed; retrying once"
                                    );
                                    tokio::time::sleep(Duration::from_secs(2)).await;
                                    if let Err(err2) = send_started_oneshot(
                                        &bg_bot,
                                        target,
                                        &bg_ctx,
                                        &campaign,
                                        &window,
                                        is_private_cb,
                                        now_ms(),
                                    )
                                    .await
                                    {
                                        tracing::error!(
                                            chat_id = redact_chat_id_for_log(chat.0),
                                            campaign_id = %campaign.id.0,
                                            error = %err2,
                                            "send_started_oneshot after replace retry failed"
                                        );
                                    }
                                }
                            }
                            Err(err) => {
                                let _ = report_error_with_ctx(&bg_bot, target, &bg_ctx, err).await;
                            }
                        }
                    }
                    .instrument(span),
                );
                return Ok(());
            }
            let (tone, theme_rest) = CampaignTone::parse_prefix_ru(&requested_arg);
            let mode = parse_oneshot_mode(theme_rest);
            let old_party = ctx
                .coordinator
                .storage
                .get_campaign(&cb.campaign_id)
                .await
                .ok()
                .flatten()
                .map(|c| dnd_telemetry::PartySizeLabel::from_count(c.members.len()));
            let (campaign, window) = try_or_report!(
                Box::pin(ctx.coordinator.replace_oneshot_with_mode_and_tone(
                    chat.0,
                    target.thread_id_i32(),
                    user,
                    &cb.campaign_id,
                    &window_id,
                    mode,
                    tone,
                    now,
                ))
                .await,
                bot,
                target,
                ctx
            );
            if let Some(prev_party) = old_party {
                crate::delivery::record_campaign_abandoned_once(
                    &ctx.coordinator.storage,
                    &ctx.metrics,
                    &cb.campaign_id,
                    prev_party,
                    dnd_telemetry::InputSourceLabel::Callback,
                )
                .await;
            }
            ctx.metrics.record_play_event(
                dnd_telemetry::GameModeLabel::D20,
                dnd_telemetry::PartySizeLabel::from_count(window.slots.len()),
                dnd_telemetry::InputSourceLabel::System,
                dnd_telemetry::PlayEventLabel::CampaignStarted,
            );
            send_started_oneshot(bot, target, ctx, &campaign, &window, is_private_cb, now).await?;
        }
        "roll_now" => {
            if let Some(msg_id) = callback_msg_id {
                ctx.cleanup.cancel(chat, msg_id, &ctx.metrics).await;
            }
            let expected_window_id = cb
                .payload
                .get("window_id")
                .and_then(Value::as_str)
                .map(|s| WindowId(s.to_owned()));
            let expected_rev = cb
                .payload
                .get("action_rev")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok());
            let reply_to = cb
                .payload
                .get("reply_to")
                .and_then(Value::as_i64)
                .and_then(|v| i32::try_from(v).ok())
                .map(MessageId);

            if let Some(ref exp_win) = expected_window_id {
                match storage.get_open_window(&cb.campaign_id).await {
                    Ok(Some(open)) if &open.id == exp_win => {}
                    Ok(_) => {
                        if let Some(msg_id) = callback_msg_id {
                            clear_inline_buttons(bot, &ctx.metrics, chat, msg_id).await;
                        }
                        let sent = send_plain(
                            bot,
                            &ctx.metrics,
                            target,
                            "Эта карточка ставок относится к прошлому ходу.",
                        )
                        .await?;
                        schedule_error_cleanup(bot, ctx, chat, sent.id).await;
                        return Ok(());
                    }
                    Err(_) => {}
                }
            }

            let locked = try_or_report!(
                ctx.coordinator
                    .lock_roll_or_ready(
                        &cb.campaign_id,
                        user,
                        expected_window_id.as_ref(),
                        expected_rev,
                        now,
                    )
                    .await,
                bot,
                target,
                ctx
            );

            ctx.stakes_messages.lock().await.remove(&(
                cb.campaign_id.clone(),
                user,
                locked.window_id.clone(),
            ));

            if let Some(msg_id) = callback_msg_id {
                let badge = match (&locked.roll, locked.outcome) {
                    (Some(r), Some(out)) => format!("🎲 {} · {}", r.total, out.label_ru()),
                    (Some(r), None) => format!("🎲 {}", r.total),
                    (None, _) => "✅ Подтверждено".to_owned(),
                };
                set_disabled_result_button(bot, &ctx.metrics, chat, msg_id, &badge).await;
                schedule_service_cleanup(bot, ctx, chat, msg_id).await;
            }

            // Spawn resolution BEFORE replying so a transient Telegram send failure never stalls the turn.
            if locked.ready_to_resolve {
                spawn_window_resolution(
                    bot.clone(),
                    target,
                    ctx.clone(),
                    cb.campaign_id.clone(),
                    locked.window_id.clone(),
                    None,
                    "resolved",
                );
            }

            if locked.already_locked {
                return Ok(());
            }
            ctx.metrics.record_play_event(
                dnd_telemetry::GameModeLabel::D20,
                dnd_telemetry::PartySizeLabel::from_count(campaign.members.len()),
                dnd_telemetry::InputSourceLabel::Callback,
                dnd_telemetry::PlayEventLabel::SlotConfirmed,
            );
            ctx.metrics.record_play_stage_duration(
                dnd_telemetry::GameModeLabel::D20,
                dnd_telemetry::PartySizeLabel::from_count(campaign.members.len()),
                dnd_telemetry::PlayStageLabel::UiReply,
                ui_t0.elapsed().as_secs_f64(),
            );

            if let Some(r) = &locked.roll {
                ctx.metrics.record_roll(extract_natural_d20(r));
                let _ = storage
                    .increment_chat_activity(campaign.telegram_chat_id, 0, 1, 0, now)
                    .await;
                log_biz_event(
                    "dice_roll",
                    campaign.telegram_chat_id,
                    cb_chat_title,
                    Some(&campaign.id.0),
                    &r.to_string(),
                );
            }
            if locked.ready_to_resolve && callback_msg_id.is_some() {
                return Ok(());
            }

            let names = load_player_names(ctx, &campaign.id).await;
            let hero_prefix = names
                .get(&user)
                .map(|n| format!("<b>{}</b> · ", escape_html(n)))
                .unwrap_or_default();

            let mut text = match (&locked.roll, locked.outcome) {
                (Some(r), out) => {
                    if let Some(verdict) = out {
                        format!(
                            "{hero_prefix}Бросок: <code>{}</code> ({})",
                            escape_html(&r.to_string()),
                            verdict.label_ru()
                        )
                    } else {
                        format!(
                            "{hero_prefix}Бросок: <code>{}</code>",
                            escape_html(&r.to_string())
                        )
                    }
                }
                (None, _) => format!("{hero_prefix}Действие зафиксировано."),
            };

            if !locked.ready_to_resolve
                && let Ok(Some(open_window)) = storage.get_open_window(&campaign.id).await
                && open_window.id == locked.window_id
            {
                let waiting = format_waiting_summary(&open_window, &names, !is_private_cb);
                if !waiting.is_empty() {
                    let _ = write!(text, "\n{waiting}");
                }
            }
            match send_text_html_reply(bot, &ctx.metrics, target, &text, None, reply_to).await {
                Ok(sent) if !locked.ready_to_resolve => {
                    schedule_service_cleanup(bot, ctx, chat, sent.id).await;
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(
                        chat_id = redact_chat_id_for_log(chat.0),
                        error = %err,
                        "failed to send roll confirmation message"
                    );
                }
            }
        }
        "safe_fallback" => {
            if let Some(msg_id) = callback_msg_id {
                ctx.cleanup.cancel(chat, msg_id, &ctx.metrics).await;
            }
            let expected_window_id = cb
                .payload
                .get("window_id")
                .and_then(Value::as_str)
                .map(|s| WindowId(s.to_owned()));
            let expected_rev = cb
                .payload
                .get("action_rev")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok());
            let reply_to = cb
                .payload
                .get("reply_to")
                .and_then(Value::as_i64)
                .and_then(|v| i32::try_from(v).ok())
                .map(MessageId);

            if let Some(ref exp_win) = expected_window_id {
                match storage.get_open_window(&cb.campaign_id).await {
                    Ok(Some(open)) if &open.id == exp_win => {}
                    Ok(_) => {
                        if let Some(msg_id) = callback_msg_id {
                            clear_inline_buttons(bot, &ctx.metrics, chat, msg_id).await;
                        }
                        let sent = send_plain(
                            bot,
                            &ctx.metrics,
                            target,
                            "Эта карточка ставок относится к прошлому ходу.",
                        )
                        .await?;
                        schedule_error_cleanup(bot, ctx, chat, sent.id).await;
                        return Ok(());
                    }
                    Err(_) => {}
                }
            }

            let locked = try_or_report!(
                ctx.coordinator
                    .lock_safe_fallback(
                        &cb.campaign_id,
                        user,
                        expected_window_id.as_ref(),
                        expected_rev,
                    )
                    .await,
                bot,
                target,
                ctx
            );

            ctx.stakes_messages.lock().await.remove(&(
                cb.campaign_id.clone(),
                user,
                locked.window_id.clone(),
            ));

            if let Some(msg_id) = callback_msg_id {
                set_disabled_result_button(bot, &ctx.metrics, chat, msg_id, "🛡 Безопасный вариант")
                    .await;
                schedule_service_cleanup(bot, ctx, chat, msg_id).await;
            }

            ctx.metrics.record_play_event(
                dnd_telemetry::GameModeLabel::D20,
                dnd_telemetry::PartySizeLabel::from_count(campaign.members.len()),
                dnd_telemetry::InputSourceLabel::Callback,
                dnd_telemetry::PlayEventLabel::SlotConfirmed,
            );
            ctx.metrics.record_play_stage_duration(
                dnd_telemetry::GameModeLabel::D20,
                dnd_telemetry::PartySizeLabel::from_count(campaign.members.len()),
                dnd_telemetry::PlayStageLabel::UiReply,
                ui_t0.elapsed().as_secs_f64(),
            );

            // Spawn resolution BEFORE replying so a transient Telegram send failure never stalls the turn.
            if locked.ready_to_resolve {
                spawn_window_resolution(
                    bot.clone(),
                    target,
                    ctx.clone(),
                    cb.campaign_id.clone(),
                    locked.window_id.clone(),
                    None,
                    "resolved_safe_fallback",
                );
                if callback_msg_id.is_some() {
                    return Ok(());
                }
            }

            let names = load_player_names(ctx, &campaign.id).await;
            let hero_prefix = names
                .get(&user)
                .map(|n| format!("<b>{}</b> · ", escape_html(n)))
                .unwrap_or_default();
            let mut text = format!("{hero_prefix}Выбран безопасный вариант (без броска)");
            if cb.payload["private_stakes"] != true {
                let _ = write!(text, ": {}", escape_html(&locked.fallback_text));
            }
            if !locked.ready_to_resolve
                && let Ok(Some(open_window)) = storage.get_open_window(&campaign.id).await
                && open_window.id == locked.window_id
            {
                let waiting = format_waiting_summary(&open_window, &names, !is_private_cb);
                if !waiting.is_empty() {
                    let _ = write!(text, "\n{waiting}");
                }
            }
            match send_text_html_reply(bot, &ctx.metrics, target, &text, None, reply_to).await {
                Ok(sent) if !locked.ready_to_resolve => {
                    schedule_service_cleanup(bot, ctx, chat, sent.id).await;
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(
                        chat_id = redact_chat_id_for_log(chat.0),
                        error = %err,
                        "failed to send safe-fallback confirmation message"
                    );
                }
            }
        }
        "join_fighter" | "join_rogue" | "join_cleric" | "join_wizard" => {
            // Verify this join button still belongs to the chat's active campaign.
            match storage.get_campaign_by_chat(chat.0).await {
                Ok(Some(active)) if active.id == cb.campaign_id => {}
                Ok(_) => {
                    if let Some(msg_id) = callback_msg_id {
                        clear_inline_buttons(bot, &ctx.metrics, chat, msg_id).await;
                    }
                    let sent = send_plain(
                        bot,
                        &ctx.metrics,
                        target,
                        "Эта кнопка относится к прошлой партии. Чтобы вступить в текущую, введите /join.",
                    )
                    .await?;
                    schedule_error_cleanup(bot, ctx, chat, sent.id).await;
                    return Ok(());
                }
                Err(err) => return report_error_with_ctx(bot, target, ctx, err).await,
            }
            let archetype = match cb.action_kind.as_str() {
                "join_fighter" => PregenArchetype::Fighter,
                "join_rogue" => PregenArchetype::Rogue,
                "join_cleric" => PregenArchetype::Cleric,
                _ => PregenArchetype::Wizard,
            };
            let sheet = try_or_report!(
                ctx.coordinator
                    .join_with_pregen(&cb.campaign_id, user, archetype)
                    .await,
                bot,
                target,
                ctx
            );
            send_text_html(bot, &ctx.metrics, target, &format_hero_card(&sheet), None).await?;
        }
        "pause" => {
            let ready_window = try_or_report!(
                ctx.coordinator.pause_player(&cb.campaign_id, user).await,
                bot,
                target,
                ctx
            );
            let sent = send_plain(
                bot,
                &ctx.metrics,
                target,
                "Ваш герой на паузе. Вернуться: /resume.",
            )
            .await?;
            schedule_service_cleanup(bot, ctx, chat, sent.id).await;
            if let Some(ready_window_id) = ready_window {
                spawn_window_resolution(
                    bot.clone(),
                    target,
                    ctx.clone(),
                    cb.campaign_id.clone(),
                    ready_window_id,
                    None,
                    "resolved_after_pause",
                );
            }
        }
        "vote" => {
            if let Some(msg_id) = callback_msg_id {
                ctx.cleanup.cancel(chat, msg_id, &ctx.metrics).await;
            }
            let Some(option_id) = cb.payload.get("option_id").and_then(Value::as_str) else {
                return Ok(());
            };
            let expected_window_id = cb
                .payload
                .get("window_id")
                .and_then(Value::as_str)
                .map(|s| WindowId(s.to_owned()));
            let locked = try_or_report!(
                ctx.coordinator
                    .lock_vote(
                        &cb.campaign_id,
                        user,
                        expected_window_id.as_ref(),
                        option_id
                    )
                    .await,
                bot,
                target,
                ctx
            );
            ctx.metrics.record_vote_cast();
            if !locked.already_voted {
                let party_size = storage
                    .get_campaign(&cb.campaign_id)
                    .await
                    .ok()
                    .flatten()
                    .map_or(1, |c| c.members.len());
                ctx.metrics.record_play_event(
                    dnd_telemetry::GameModeLabel::D20,
                    dnd_telemetry::PartySizeLabel::from_count(party_size),
                    dnd_telemetry::InputSourceLabel::Callback,
                    dnd_telemetry::PlayEventLabel::ProposalSelected,
                );
                ctx.metrics.record_play_event(
                    dnd_telemetry::GameModeLabel::D20,
                    dnd_telemetry::PartySizeLabel::from_count(party_size),
                    dnd_telemetry::InputSourceLabel::Callback,
                    dnd_telemetry::PlayEventLabel::SlotConfirmed,
                );
                ctx.metrics.record_play_stage_duration(
                    dnd_telemetry::GameModeLabel::D20,
                    dnd_telemetry::PartySizeLabel::from_count(party_size),
                    dnd_telemetry::PlayStageLabel::UiReply,
                    ui_t0.elapsed().as_secs_f64(),
                );
            }
            if locked.ready_to_resolve {
                if let Some(msg_id) = callback_msg_id {
                    set_disabled_result_button(
                        bot,
                        &ctx.metrics,
                        chat,
                        msg_id,
                        "⏳ Подводим итог голосования...",
                    )
                    .await;
                }
                spawn_window_resolution(
                    bot.clone(),
                    target,
                    ctx.clone(),
                    cb.campaign_id.clone(),
                    locked.window_id.clone(),
                    callback_msg_id,
                    "resolved_vote",
                );
            } else {
                let names = load_player_names(ctx, &campaign.id).await;
                let hero_prefix = names
                    .get(&user)
                    .map(|n| format!("<b>{}</b>: ", escape_html(n)))
                    .unwrap_or_default();
                let mut text = format!("{hero_prefix}голос учтен.");
                if let Ok(Some(open_window)) = storage.get_open_window(&campaign.id).await
                    && open_window.id == locked.window_id
                {
                    let waiting = format_waiting_summary(&open_window, &names, !is_private_cb);
                    if !waiting.is_empty() {
                        let _ = write!(text, "\n{waiting}");
                    }
                }
                let sent = send_text_html(bot, &ctx.metrics, target, &text, None).await?;
                schedule_service_cleanup(bot, ctx, chat, sent.id).await;
            }
        }
        other => tracing::warn!("unknown callback action: {other}"),
    }
    Ok(())
}

pub fn handle_my_chat_member(
    bot: TgBot,
    update: ChatMemberUpdated,
    ctx: Arc<BotContext>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ResponseResult<()>> + Send>> {
    Box::pin(handle_my_chat_member_inner(bot, update, ctx))
}

#[tracing::instrument(skip_all, fields(chat_id = redact_chat_id_for_log(update.chat.id.0)))]
async fn handle_my_chat_member_inner(
    bot: TgBot,
    update: ChatMemberUpdated,
    ctx: Arc<BotContext>,
) -> ResponseResult<()> {
    let was_present = update.old_chat_member.is_present();
    let is_present = update.new_chat_member.is_present();
    let (chat_type_lbl, chat_type_str, chat_title) = chat_meta(&update.chat);
    let now = now_ms();
    ctx.metrics
        .record_update(UpdateKind::MyChatMember, chat_type_lbl.clone());

    if !was_present && is_present {
        ctx.metrics
            .record_membership(MembershipEventLabel::Added, chat_type_lbl);
        let _ = ctx
            .coordinator
            .storage
            .upsert_bot_chat(update.chat.id.0, chat_type_str, chat_title, "active", now)
            .await;
        let _ = ctx
            .coordinator
            .storage
            .mark_chat_changelog_announced(update.chat.id.0, CURRENT_VERSION)
            .await;
        log_biz_event(
            "bot_added_to_chat",
            update.chat.id.0,
            chat_title,
            None,
            chat_type_str,
        );
        // Only send the group welcome message when added to a group or supergroup (never DM/channel).
        if (update.chat.is_group() || update.chat.is_supergroup())
            && let Err(err) = send_text_html(
                &bot,
                &ctx.metrics,
                ChatTarget::from_db(update.chat.id.0, None),
                GROUP_JOIN_WELCOME,
                Some(welcome_keyboard(ctx.donate_url.as_deref())),
            )
            .await
        {
            tracing::debug!(
                chat_id = redact_chat_id_for_log(update.chat.id.0),
                error = %err,
                "could not post group-join welcome (e.g. locked General topic)"
            );
        }
    } else if was_present && !is_present {
        ctx.metrics
            .record_membership(MembershipEventLabel::Removed, chat_type_lbl);
        let _ = ctx
            .coordinator
            .storage
            .upsert_bot_chat(update.chat.id.0, chat_type_str, chat_title, "left", now)
            .await;
        crate::delivery::abandon_chat_and_mark_left(
            &ctx.coordinator.storage,
            &ctx.metrics,
            update.chat.id.0,
        )
        .await;
        log_biz_event(
            "bot_removed_from_chat",
            update.chat.id.0,
            chat_title,
            None,
            chat_type_str,
        );
    }
    Ok(())
}

async fn register_scoped_commands(bot: &TgBot, metrics: &Metrics) {
    let all = Command::bot_commands();
    let private_cmds: Vec<BotCommand> = all
        .iter()
        .filter(|c| {
            !matches!(
                c.command.as_str(),
                "/topic" | "/cleanup" | "/changelog_post"
            )
        })
        .cloned()
        .collect();
    let group_cmds: Vec<BotCommand> = all
        .iter()
        .filter(|c| !matches!(c.command.as_str(), "/cleanup" | "/changelog_post"))
        .cloned()
        .collect();

    for (scope, cmds) in [
        (BotCommandScope::AllPrivateChats, private_cmds),
        (BotCommandScope::AllGroupChats, group_cmds),
        (BotCommandScope::AllChatAdministrators, all),
    ] {
        crate::v012::register_commands_ephemeral_fallback(bot, metrics, scope, cmds).await;
    }
}

async fn handle_pre_checkout_query(
    bot: TgBot,
    q: teloxide::types::PreCheckoutQuery,
    ctx: Arc<BotContext>,
) -> ResponseResult<()> {
    crate::v012::handle_pre_checkout_query_impl(bot, q, ctx.monetization.stars_payments_enabled)
        .await
}

fn handle_successful_payment(
    bot: TgBot,
    msg: Message,
    ctx: Arc<BotContext>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ResponseResult<()>> + Send>> {
    Box::pin(async move {
        crate::v012::handle_successful_payment_impl(
            &bot,
            &ctx.metrics,
            &ctx.coordinator.storage,
            &msg,
            now_ms(),
        )
        .await
    })
}

struct LoggingPollingErrorHandler {
    metrics: Arc<Metrics>,
}

impl teloxide::error_handlers::ErrorHandler<teloxide::RequestError> for LoggingPollingErrorHandler {
    fn handle_error(
        self: Arc<Self>,
        err: teloxide::RequestError,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(async move {
            let kind = classify_polling_error(&err);
            let consecutive = self.metrics.record_polling_error();
            tracing::warn!(
                target: "ironscribe::tg",
                event = "polling_error",
                kind = kind,
                consecutive = consecutive,
                "Telegram polling error"
            );
        })
    }
}

fn classify_polling_error(err: &teloxide::RequestError) -> &'static str {
    match err {
        teloxide::RequestError::RetryAfter(_) => "retry_after",
        teloxide::RequestError::Api(_) => "api",
        teloxide::RequestError::Network(net) if net.is_timeout() => "network_timeout",
        teloxide::RequestError::Network(net) if net.is_connect() => "network_connect",
        teloxide::RequestError::Network(_) => "network",
        teloxide::RequestError::InvalidJson { .. } => "invalid_json",
        teloxide::RequestError::Io(_) => "io",
        teloxide::RequestError::MigrateToChatId(_) => "migrate_to_chat_id",
    }
}

#[allow(clippy::too_many_lines)]
pub async fn run_polling(bot: TgBot, ctx: Arc<BotContext>, cancel: CancellationToken) {
    {
        use tg_raw::BotApi10Ext as _;
        let t0 = std::time::Instant::now();
        let res = bot
            .get_me_full_info()
            .timeout(Duration::from_secs(10))
            .unobserved()
            .await;
        let elapsed = t0.elapsed().as_secs_f64();
        match res {
            Ok(me) => {
                ctx.metrics.record_tg_api("getMe", true, elapsed, false);
                ctx.set_bot_id(me.id);
                if let Some(uname) = me.username.as_deref() {
                    ctx.set_bot_username(uname.to_owned());
                }
                tracing::info!(
                    bot_id = me.id.0,
                    username = ?me.username,
                    can_join_groups = me.can_join_groups,
                    can_read_all_group_messages = me.can_read_all_group_messages,
                    has_topics_enabled = me.has_topics_enabled,
                    "authenticated Telegram bot (BotFullInfo)"
                );
                if me.can_read_all_group_messages {
                    tracing::warn!(
                        "BotFullInfo reports can_read_all_group_messages=true (Group Privacy is DISABLED in @BotFather); Ironscribe is designed for Group Privacy ON, re-enable it in @BotFather and re-add the bot to groups if unintended"
                    );
                }
            }
            Err(err) => {
                let is_429 = matches!(err.request_error, teloxide::RequestError::RetryAfter(_));
                ctx.metrics.record_tg_api("getMe", false, elapsed, is_429);
                tracing::warn!(
                    error = %err.request_error,
                    "get_me_full_info failed on startup; falling back to teloxide getMe"
                );
                match observe_tg(&ctx.metrics, "getMe", bot.get_me().send()).await {
                    Ok(me) => {
                        ctx.set_bot_id(me.id);
                        ctx.set_bot_username(me.username().to_owned());
                        tracing::info!(
                            bot_id = me.id.0,
                            username = ?me.username(),
                            "authenticated Telegram bot (fallback getMe)"
                        );
                    }
                    Err(fb_err) => {
                        tracing::warn!("fallback get_me failed on startup: {fb_err}");
                    }
                }
            }
        }
    }

    register_scoped_commands(&bot, &ctx.metrics).await;
    let sweeper_handle = tokio::spawn(deadline_sweeper(bot.clone(), ctx.clone(), cancel.clone()));
    let announce_handle = tokio::spawn(announce_current_release(
        bot.clone(),
        ctx.coordinator.storage.clone(),
        ctx.metrics.clone(),
        cancel.clone(),
    ));

    let handler = dptree::entry()
        .branch(Update::filter_pre_checkout_query().endpoint(handle_pre_checkout_query))
        .branch(
            Update::filter_message()
                .filter(|msg: Message| msg.successful_payment().is_some())
                .endpoint(handle_successful_payment),
        )
        .branch(Update::filter_my_chat_member().endpoint(handle_my_chat_member))
        .branch(
            Update::filter_message()
                .filter(|msg: Message| {
                    msg.migrate_to_chat_id().is_some() || msg.migrate_from_chat_id().is_some()
                })
                .endpoint(handle_chat_migration),
        )
        .branch(
            Update::filter_message()
                .filter_command::<Command>()
                .endpoint(handle_command),
        )
        .branch(Update::filter_message().endpoint(handle_reply_action))
        .branch(Update::filter_edited_message().endpoint(handle_edited_action))
        .branch(Update::filter_callback_query().endpoint(handle_callback));

    let polling_bot = bot.clone();
    let mut dispatcher = Dispatcher::builder(bot, handler)
        .dependencies(dptree::deps![ctx.clone()])
        .build();
    let shutdown_token = dispatcher.shutdown_token();
    let cancel_watch = cancel.clone();
    let tasks_cancel = ctx.tasks.cancel_token();
    tokio::spawn(async move {
        cancel_watch.cancelled().await;
        tasks_cancel.cancel();
        tracing::info!("shutting down Telegram dispatcher");
        if let Ok(fut) = shutdown_token.shutdown() {
            let _ = tokio::time::timeout(Duration::from_secs(15), fut).await;
        }
    });

    if cancel.is_cancelled() {
        tracing::info!("shutdown requested before Telegram dispatcher started");
    } else {
        let poll_metrics = ctx.metrics.clone();
        let listener = teloxide::update_listeners::polling_default(polling_bot).await;
        let error_handler = LoggingPollingErrorHandler {
            metrics: poll_metrics,
        };
        dispatcher
            .dispatch_with_listener(listener, Arc::new(error_handler))
            .await;
    }
    ctx.tasks.close_and_wait(Duration::from_secs(15)).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), sweeper_handle).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), announce_handle).await;
}

#[cfg(test)]
#[path = "bot_tests.rs"]
mod tests;
