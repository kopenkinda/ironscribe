//! Reviewed local illustrations for compact opening and scene-entry posts.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dnd_ai::provider::{ImageGenRequest, ImageGenerator, build_public_cover_prompt};
use dnd_domain::window::WindowStatus;
use dnd_engine::WindowResolution;
use dnd_storage::Storage;
use dnd_telemetry::Metrics;
use teloxide::prelude::*;
use teloxide::types::{
    ChatId, FileId, InlineKeyboardMarkup, InputFile, InputMedia, InputMediaPhoto, MessageId,
    ParseMode,
};
use teloxide::{ApiError, RequestError};
use tokio_util::sync::CancellationToken;

use crate::bot::BotContext;
use crate::short_post::RenderedShortPost;
use crate::{TgBot, observe_tg};

const INLINE_COVER_TIMEOUT: Duration = Duration::from_secs(2);
const LIVE_UPLOAD_TIMEOUT: Duration = Duration::from_secs(12);
const STYLE_RESTORE_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_RETRY_AFTER_WAIT: Duration = Duration::from_secs(5);
const MAX_CAMPAIGN_ILLUSTRATIONS: u32 = 4;
const LIVE_GENERATION_CONCURRENCY: usize = 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum WindowView {
    Live,
    Gone,
    Unknown,
}

async fn inspect_window(
    storage: &Arc<dyn Storage>,
    campaign_id: &dnd_domain::CampaignId,
    window_id: &dnd_domain::WindowId,
) -> WindowView {
    match storage.get_open_window(campaign_id).await {
        Ok(Some(active)) if active.id == *window_id => match active.status {
            WindowStatus::Open => WindowView::Live,
            WindowStatus::Closing => WindowView::Unknown,
            WindowStatus::Closed => WindowView::Gone,
        },
        Ok(_) => WindowView::Gone,
        Err(err) => {
            tracing::warn!(error = %err, outcome = "storage_error", "window cover lookup failed");
            WindowView::Unknown
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CoverOutcome {
    Applied,
    Timeout,
    ApiError,
    NetworkError,
}

impl CoverOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Timeout => "timeout",
            Self::ApiError => "api_error",
            Self::NetworkError => "network_error",
        }
    }
}

const fn should_release_slot(
    claim: dnd_storage::IllustrationClaim,
    outcome: Option<CoverOutcome>,
) -> bool {
    matches!(claim, dnd_storage::IllustrationClaim::Inserted)
        && matches!(outcome, None | Some(CoverOutcome::ApiError))
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Cover {
    HarborTavern,
    FantasyRoad,
    StoneArch,
    AtticSanctum,
    ChapterThreshold,
}

impl Cover {
    pub(crate) const fn key(self) -> &'static str {
        match self {
            Self::HarborTavern => "harbor-tavern-v1",
            Self::FantasyRoad => "fantasy-road-v1",
            Self::StoneArch => "stone-arch-fork-v1",
            Self::AtticSanctum => "attic-sanctum-v1",
            Self::ChapterThreshold => "chapter-threshold-v1",
        }
    }

    pub(crate) fn for_boss_entry(public_intro: &str) -> Self {
        let intro = public_intro.to_lowercase().replace('\u{0451}', "е");
        let has_attic_word = intro
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .any(|word| {
                word.starts_with("чердак")
                    || word.starts_with("чердач")
                    || matches!(
                        word,
                        "крыша"
                            | "крыши"
                            | "крыше"
                            | "крышу"
                            | "крышей"
                            | "крышею"
                            | "крыш"
                            | "крышам"
                            | "крышами"
                            | "крышах"
                    )
                    || word.starts_with("стропил")
                    || matches!(
                        word,
                        "балка"
                            | "балки"
                            | "балке"
                            | "балку"
                            | "балкой"
                            | "балкою"
                            | "балок"
                            | "балкам"
                            | "балками"
                            | "балках"
                    )
                    || word.starts_with("мансард")
            });
        if has_attic_word {
            Self::AtticSanctum
        } else {
            Self::ChapterThreshold
        }
    }

    // Only the reviewed, observable introduction reaches the selector.
    fn for_opening(public_intro: &str) -> Self {
        let intro = public_intro.to_lowercase();
        let has_harbor_word = intro
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .any(|word| {
                matches!(word, "порт" | "порта" | "порту" | "портом" | "порте")
                    || word.starts_with("портов")
                    || word.starts_with("гаван")
            });
        let has_venue_word = intro
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .any(|word| word.starts_with("таверн") || word.starts_with("трактир"));
        if intro.contains("за окном ливень. у камина") || (has_harbor_word && has_venue_word)
        {
            Self::HarborTavern
        } else {
            Self::FantasyRoad
        }
    }

    #[allow(clippy::too_many_lines)]
    fn for_scene_intro(public_intro: &str) -> Option<Self> {
        fn is_arch(t: &str) -> bool {
            matches!(
                t,
                "арка"
                    | "арки"
                    | "арке"
                    | "арку"
                    | "аркой"
                    | "аркою"
                    | "арок"
                    | "аркам"
                    | "арками"
                    | "арках"
            ) || t.starts_with("ароч")
        }
        fn is_fork(t: &str) -> bool {
            t.starts_with("развилк")
        }
        fn is_dark(t: &str) -> bool {
            matches!(
                t,
                "темный"
                    | "темного"
                    | "темному"
                    | "темным"
                    | "темном"
                    | "темная"
                    | "темной"
                    | "темную"
                    | "темное"
                    | "темные"
                    | "темных"
                    | "темными"
            )
        }
        fn is_passage(t: &str) -> bool {
            matches!(
                t,
                "ход"
                    | "хода"
                    | "ходу"
                    | "ходом"
                    | "ходе"
                    | "ходы"
                    | "проход"
                    | "прохода"
                    | "проходу"
                    | "проходом"
                    | "проходе"
                    | "проходы"
            )
        }
        fn is_bridge(t: &str) -> bool {
            matches!(
                t,
                "мост"
                    | "моста"
                    | "мосту"
                    | "мостом"
                    | "мосте"
                    | "мосты"
                    | "мостик"
                    | "мостика"
                    | "мостику"
                    | "мостиком"
                    | "мостике"
            )
        }
        fn is_left(t: &str) -> bool {
            matches!(t, "слева" | "налево" | "влево") || t.starts_with("лев")
        }
        fn is_right(t: &str) -> bool {
            matches!(t, "справа" | "направо" | "вправо") || t.starts_with("прав")
        }
        fn token_words(s: &str) -> Vec<&str> {
            s.split(|c: char| !c.is_alphanumeric())
                .filter(|w| !w.is_empty())
                .collect()
        }
        let intro: String = public_intro
            .to_lowercase()
            .replace('\u{0451}', "е")
            .chars()
            .filter(|c| *c != '\u{0308}')
            .collect();
        let tokens = token_words(&intro);
        if !tokens.iter().any(|t| is_arch(t))
            || !tokens.iter().any(|t| is_fork(t))
            || !tokens.iter().any(|t| is_dark(t))
            || !tokens.iter().any(|t| is_passage(t))
            || !tokens.iter().any(|t| is_bridge(t))
        {
            return None;
        }
        let clauses: Vec<&str> = intro
            .split(['.', ',', ';', ':', '!', '?', '\u{2014}'])
            .collect();
        let dark_passage_together = clauses.iter().any(|clause| {
            let words = token_words(clause);
            words.iter().any(|w| is_dark(w)) && words.iter().any(|w| is_passage(w))
        });
        if !dark_passage_together {
            return None;
        }
        let negated = intro.split(['.', ';', '!', '?']).any(|sentence| {
            let words = token_words(sentence);
            let has_subject = words
                .iter()
                .any(|w| is_arch(w) || is_fork(w) || is_passage(w) || is_bridge(w));
            let has_negation = words.iter().any(|w| {
                matches!(
                    *w,
                    "нет" | "нету" | "без" | "ни" | "разрушен" | "обрушился" | "сломан"
                )
            }) || words.windows(2).any(|w| {
                w[0] == "не"
                    && (is_arch(w[1]) || is_fork(w[1]) || is_passage(w[1]) || is_bridge(w[1]))
            });
            has_subject && has_negation
        });
        if negated {
            return None;
        }
        let misoriented = clauses.iter().any(|clause| {
            let words = token_words(clause);
            (words.iter().any(|w| is_left(w)) && words.iter().any(|w| is_bridge(w)))
                || (words.iter().any(|w| is_right(w)) && words.iter().any(|w| is_passage(w)))
        });
        if misoriented {
            return None;
        }
        Some(Self::StoneArch)
    }

    fn upload(self) -> InputFile {
        let (name, bytes): (_, &'static [u8]) = match self {
            Self::HarborTavern => (
                "harbor-tavern-v1.jpg",
                include_bytes!("../assets/illustrations/harbor-tavern-v1.jpg"),
            ),
            Self::FantasyRoad => (
                "fantasy-road-v1.jpg",
                include_bytes!("../assets/illustrations/fantasy-road-v1.jpg"),
            ),
            Self::StoneArch => (
                "stone-arch-fork-v1.jpg",
                include_bytes!("../assets/illustrations/stone-arch-fork-v1.jpg"),
            ),
            Self::AtticSanctum => (
                "attic-sanctum-v1.jpg",
                include_bytes!("../assets/illustrations/attic-sanctum-v1.jpg"),
            ),
            Self::ChapterThreshold => (
                "chapter-threshold-v1.jpg",
                include_bytes!("../assets/illustrations/chapter-threshold-v1.jpg"),
            ),
        };
        InputFile::memory(bytes).file_name(name)
    }
}

pub(crate) struct IllustrationCatalog {
    pub(crate) chats: HashSet<i64>,
    pub(crate) live_chats: HashSet<i64>,
    pub(crate) image_generator: Option<(Arc<dyn ImageGenerator>, String)>,
    live_sem: tokio::sync::Semaphore,
    // Telegram scopes a file_id to one bot. The asset version is fixed for this process.
    files: Mutex<HashMap<(u64, Cover), FileId>>,
}

impl Default for IllustrationCatalog {
    fn default() -> Self {
        Self {
            chats: HashSet::new(),
            live_chats: HashSet::new(),
            image_generator: None,
            live_sem: tokio::sync::Semaphore::new(LIVE_GENERATION_CONCURRENCY),
            files: Mutex::new(HashMap::new()),
        }
    }
}

impl IllustrationCatalog {
    pub(crate) fn is_live_chat(&self, chat_id: i64) -> bool {
        self.live_chats.contains(&chat_id) && self.image_generator.is_some()
    }
    async fn apply<F, Fut>(
        &self,
        bot: u64,
        cover: Cover,
        timeout: Duration,
        mut edit: F,
    ) -> CoverOutcome
    where
        F: FnMut(InputFile) -> Fut,
        Fut: Future<Output = ResponseResult<Message>>,
    {
        let key = (bot, cover);
        let cached = self
            .files
            .lock()
            .ok()
            .and_then(|files| files.get(&key).cloned());
        let attempt = async {
            if let Some(id) = cached {
                match edit(InputFile::file_id(id.clone())).await {
                    Ok(sent) => return Ok(sent),
                    Err(RequestError::Api(err)) => {
                        if matches!(
                            &err,
                            ApiError::MessageNotModified
                                | ApiError::MessageToEditNotFound
                                | ApiError::MessageCantBeEdited
                                | ApiError::ChatNotFound
                                | ApiError::BotKicked
                        ) {
                            return Err(RequestError::Api(err));
                        }
                        if let Ok(mut files) = self.files.lock()
                            && files.get(&key) == Some(&id)
                        {
                            files.remove(&key);
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
            edit(cover.upload()).await
        };
        match tokio::time::timeout(timeout, attempt).await {
            Err(_elapsed) => CoverOutcome::Timeout,
            Ok(Ok(sent)) => {
                if let Some(size) = sent.photo().and_then(|sizes| sizes.last())
                    && let Ok(mut files) = self.files.lock()
                {
                    files.insert(key, size.file.id.clone());
                }
                CoverOutcome::Applied
            }
            Ok(Err(RequestError::Api(_))) => CoverOutcome::ApiError,
            Ok(Err(_)) => CoverOutcome::NetworkError,
        }
    }
}

#[derive(Clone)]
struct CoverRuntime {
    storage: Arc<dyn Storage>,
    metrics: Arc<Metrics>,
    illustrations: Arc<IllustrationCatalog>,
    bot_id: u64,
    cancel: CancellationToken,
}

impl CoverRuntime {
    fn from_ctx(ctx: &BotContext) -> Option<Self> {
        Some(Self {
            storage: ctx.coordinator.storage.clone(),
            metrics: ctx.metrics.clone(),
            illustrations: ctx.illustrations.clone(),
            bot_id: ctx.bot_id()?.0,
            cancel: ctx.tasks.cancel_token(),
        })
    }
}

/// Effective illustration setting for a chat: explicit DB override applies to
/// both groups and private chats; `None` falls back to `LIVE_ILLUSTRATED_CHAT_IDS`
/// (groups or DMs) or the legacy `ILLUSTRATED_CHAT_IDS` allowlist (groups only).
/// A storage error fails closed so an explicit `off` is never bypassed.
pub(crate) async fn chat_illustrations_enabled(
    ctx: &BotContext,
    chat_id: i64,
    is_private: bool,
) -> bool {
    match ctx.coordinator.storage.get_chat_settings(chat_id).await {
        Ok(settings) => match settings.illustrations_enabled {
            Some(enabled) => enabled,
            None => {
                ctx.illustrations.live_chats.contains(&chat_id)
                    || (!is_private && ctx.illustrations.chats.contains(&chat_id))
            }
        },
        Err(err) => {
            tracing::warn!(error = %err, chat_id, "failed to load chat illustration setting");
            false
        }
    }
}

#[cfg(test)]
pub(crate) async fn live_illustrations_active(
    ctx: &BotContext,
    chat_id: i64,
    is_private: bool,
) -> bool {
    ctx.illustrations.is_live_chat(chat_id)
        && chat_illustrations_enabled(ctx, chat_id, is_private).await
}

fn closed_keyboard(turn_record_id: Option<&str>) -> InlineKeyboardMarkup {
    if let Some(rec_id) = turn_record_id {
        InlineKeyboardMarkup::new(vec![vec![crate::short_post::details_button(rec_id)]])
    } else {
        InlineKeyboardMarkup::default()
    }
}

async fn restore_button_styles(
    metrics: &Metrics,
    bot: &TgBot,
    chat_id: ChatId,
    message_id: MessageId,
    keyboard: &InlineKeyboardMarkup,
) {
    if keyboard.inline_keyboard.is_empty() {
        return;
    }
    let fut = observe_tg(
        metrics,
        "editMessageReplyMarkup",
        bot.edit_message_reply_markup(chat_id, message_id)
            .reply_markup(keyboard.clone())
            .send(),
    );
    match tokio::time::timeout(STYLE_RESTORE_TIMEOUT, fut).await {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => {
            tracing::debug!(error = %err, "failed to restore button styles after cover upload");
        }
        Err(_elapsed) => {
            tracing::debug!("timed out restoring button styles after cover upload");
        }
    }
}

async fn set_closed_keyboard(
    metrics: &Metrics,
    bot: &TgBot,
    chat_id: ChatId,
    message_id: MessageId,
    turn_record_id: Option<&str>,
) {
    let closed_kb = closed_keyboard(turn_record_id);
    let fut = observe_tg(
        metrics,
        "editMessageReplyMarkup",
        bot.edit_message_reply_markup(chat_id, message_id)
            .reply_markup(closed_kb)
            .send(),
    );
    match tokio::time::timeout(STYLE_RESTORE_TIMEOUT, fut).await {
        Ok(Ok(_)) => {}
        Ok(Err(_)) | Err(_) => {
            tracing::warn!(
                outcome = "clear_markup_failed",
                "failed to update closed scene cover buttons"
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn decorate_opening(
    ctx: &BotContext,
    bot: &TgBot,
    sent: &Message,
    post: &RenderedShortPost,
    keyboard: InlineKeyboardMarkup,
    campaign_name: &str,
    public_intro: &str,
    window: &dnd_domain::window::ActionWindow,
) {
    if !chat_illustrations_enabled(ctx, sent.chat.id.0, sent.chat.is_private()).await {
        return;
    }
    let Some(caption) = post.opening_caption() else {
        return;
    };
    let slot_key = format!("opening:{}", window.id.0);
    let fallback = Cover::for_opening(public_intro);
    if ctx.illustrations.is_live_chat(sent.chat.id.0)
        && let Some(runtime) = CoverRuntime::from_ctx(ctx)
    {
        let bot = bot.clone();
        let chat_id = sent.chat.id;
        let message_id = sent.id;
        let caption = caption.to_owned();
        let campaign_name = campaign_name.to_owned();
        let public_text = public_intro.to_owned();
        let window = window.clone();
        ctx.tasks.spawn(async move {
            run_live_cover(
                runtime,
                bot,
                chat_id,
                message_id,
                caption,
                keyboard,
                campaign_name,
                public_text,
                true,
                MAX_CAMPAIGN_ILLUSTRATIONS.saturating_sub(1),
                Some(fallback),
                window,
                slot_key,
                None,
            )
            .await;
        });
        return;
    }
    decorate_for_window(
        ctx, bot, sent, caption, keyboard, fallback, window, &slot_key, None,
    )
    .await;
}

fn scene_entry_cover(resolution: &WindowResolution) -> Option<(Cover, bool)> {
    if resolution.next_scene_kind == Some(dnd_domain::scenario::SceneKind::BossFinale)
        && let Some(intro) = resolution
            .next_scene_intro
            .as_deref()
            .filter(|s| !s.trim().is_empty())
    {
        return Some((Cover::for_boss_entry(intro), true));
    }
    if resolution.advanced_to_act.is_some() {
        return Some((Cover::ChapterThreshold, true));
    }
    resolution
        .next_scene_intro
        .as_deref()
        .and_then(Cover::for_scene_intro)
        .map(|cover| (cover, false))
}

#[allow(clippy::too_many_lines)]
pub(crate) async fn decorate_scene_entry(
    ctx: &BotContext,
    bot: &TgBot,
    sent: &Message,
    post: &RenderedShortPost,
    keyboard: InlineKeyboardMarkup,
    resolution: &WindowResolution,
) {
    if resolution.is_campaign_finished {
        return;
    }
    let Some(next) = &resolution.next_window else {
        return;
    };
    if !chat_illustrations_enabled(ctx, sent.chat.id.0, sent.chat.is_private()).await {
        return;
    }
    let fallback_pair = scene_entry_cover(resolution);
    let slot_key = format!("window:{}", next.id.0);
    if ctx.illustrations.is_live_chat(sent.chat.id.0)
        && let Some(runtime) = CoverRuntime::from_ctx(ctx)
    {
        let has_intro = resolution
            .next_scene_intro
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        // Require `has_intro` on `BossFinale` because `next_scene_kind` stays `BossFinale`
        // across every combat round inside the boss room (not just initial entry).
        let is_milestone = (resolution.next_scene_kind
            == Some(dnd_domain::scenario::SceneKind::BossFinale)
            && has_intro)
            || resolution.advanced_to_act.is_some();
        if !is_milestone && !has_intro {
            return;
        }
        let caption = if is_milestone {
            post.milestone_caption()
        } else {
            post.scene_caption().or_else(|| post.milestone_caption())
        };
        let Some(caption) = caption else {
            return;
        };
        let slot_cap = if is_milestone {
            MAX_CAMPAIGN_ILLUSTRATIONS
        } else {
            MAX_CAMPAIGN_ILLUSTRATIONS.saturating_sub(1)
        };
        let public_text = resolution
            .next_scene_intro
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&post.main_html)
            .to_owned();
        let bot = bot.clone();
        let chat_id = sent.chat.id;
        let message_id = sent.id;
        let caption = caption.to_owned();
        let window = next.clone();
        let fallback = fallback_pair.map(|(c, _)| c);
        let turn_record_id = resolution.turn_record_id.clone();
        ctx.tasks.spawn(async move {
            let campaign_name = runtime
                .storage
                .get_campaign(&window.campaign_id)
                .await
                .ok()
                .flatten()
                .map(|c| c.name)
                .unwrap_or_default();
            run_live_cover(
                runtime,
                bot,
                chat_id,
                message_id,
                caption,
                keyboard,
                campaign_name,
                public_text,
                is_milestone,
                slot_cap,
                fallback,
                window,
                slot_key,
                turn_record_id,
            )
            .await;
        });
        return;
    }
    let Some((cover, is_milestone)) = fallback_pair else {
        return;
    };
    let caption = if is_milestone {
        post.milestone_caption()
    } else {
        post.scene_caption()
    };
    let Some(caption) = caption else {
        return;
    };
    decorate_for_window(
        ctx,
        bot,
        sent,
        caption,
        keyboard,
        cover,
        next,
        &slot_key,
        resolution.turn_record_id.as_deref(),
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn apply_uploaded_photo(
    metrics: &Metrics,
    bot: &TgBot,
    chat_id: ChatId,
    message_id: MessageId,
    caption: &str,
    keyboard: &InlineKeyboardMarkup,
    bytes: &[u8],
    file_name: &'static str,
    cancel: &CancellationToken,
) -> CoverOutcome {
    for attempt in 0..2 {
        let photo = InputMediaPhoto::new(InputFile::memory(bytes.to_vec()).file_name(file_name))
            .caption(caption)
            .parse_mode(ParseMode::Html)
            .show_caption_above_media(true);
        let fut = observe_tg(
            metrics,
            "editMessageMedia",
            bot.edit_message_media(chat_id, message_id, InputMedia::Photo(photo))
                .reply_markup(keyboard.clone())
                .send(),
        );
        match tokio::time::timeout(LIVE_UPLOAD_TIMEOUT, fut).await {
            Err(_elapsed) => return CoverOutcome::Timeout,
            Ok(Ok(_)) => {
                restore_button_styles(metrics, bot, chat_id, message_id, keyboard).await;
                return CoverOutcome::Applied;
            }
            Ok(Err(RequestError::RetryAfter(delay)))
                if attempt == 0
                    && delay.duration() <= MAX_RETRY_AFTER_WAIT
                    && !cancel.is_cancelled() =>
            {
                tokio::select! {
                    () = cancel.cancelled() => return CoverOutcome::NetworkError,
                    () = tokio::time::sleep(delay.duration()) => {}
                }
            }
            Ok(Err(RequestError::Api(_))) => return CoverOutcome::ApiError,
            Ok(Err(_)) => return CoverOutcome::NetworkError,
        }
    }
    CoverOutcome::NetworkError
}

fn photo_outcome_label(outcome: CoverOutcome) -> dnd_telemetry::PhotoOutcomeLabel {
    match outcome {
        CoverOutcome::Applied => dnd_telemetry::PhotoOutcomeLabel::Applied,
        CoverOutcome::ApiError => dnd_telemetry::PhotoOutcomeLabel::ApiError,
        CoverOutcome::NetworkError => dnd_telemetry::PhotoOutcomeLabel::NetworkError,
        CoverOutcome::Timeout => dnd_telemetry::PhotoOutcomeLabel::Timeout,
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn run_live_cover(
    runtime: CoverRuntime,
    bot: TgBot,
    chat_id: ChatId,
    message_id: MessageId,
    caption: String,
    keyboard: InlineKeyboardMarkup,
    campaign_name: String,
    public_text: String,
    is_milestone: bool,
    slot_cap: u32,
    fallback: Option<Cover>,
    window: dnd_domain::window::ActionWindow,
    slot_key: String,
    turn_record_id: Option<String>,
) {
    let Some((generator, model)) = runtime.illustrations.image_generator.clone() else {
        return;
    };
    let _permit = tokio::select! {
        () = runtime.cancel.cancelled() => return,
        res = runtime.illustrations.live_sem.acquire() => match res {
            Ok(p) => p,
            Err(_) => return,
        }
    };
    if inspect_window(&runtime.storage, &window.campaign_id, &window.id).await != WindowView::Live {
        return;
    }
    if runtime.cancel.is_cancelled() {
        return;
    }
    let claimed = runtime
        .storage
        .try_claim_campaign_illustration(
            &window.campaign_id,
            &slot_key,
            "live-ai-v1",
            slot_cap,
            crate::bot::now_ms(),
        )
        .await;
    match claimed {
        Ok(dnd_storage::IllustrationClaim::Inserted) => {}
        Ok(dnd_storage::IllustrationClaim::AlreadyClaimed) => {
            return;
        }
        Ok(dnd_storage::IllustrationClaim::CapReached) => {
            runtime.metrics.record_photo_outcome(
                dnd_telemetry::GameModeLabel::D20,
                dnd_telemetry::PhotoSourceLabel::LiveAi,
                dnd_telemetry::PhotoOutcomeLabel::CapReached,
            );
            return;
        }
        Err(err) => {
            tracing::warn!(error = %err, "failed to claim live illustration slot");
            return;
        }
    }
    let prompt = build_public_cover_prompt(&campaign_name, &public_text, is_milestone);
    match generator
        .generate_image(ImageGenRequest {
            model,
            prompt,
            chat_id: Some(chat_id.0),
        })
        .await
    {
        Ok(img) => {
            let before_view =
                inspect_window(&runtime.storage, &window.campaign_id, &window.id).await;
            let target_kb = if before_view == WindowView::Gone {
                closed_keyboard(turn_record_id.as_deref())
            } else {
                keyboard
            };
            let outcome = apply_uploaded_photo(
                &runtime.metrics,
                &bot,
                chat_id,
                message_id,
                &caption,
                &target_kb,
                &img.bytes,
                img.file_name,
                &runtime.cancel,
            )
            .await;
            runtime.metrics.record_photo_outcome(
                dnd_telemetry::GameModeLabel::D20,
                dnd_telemetry::PhotoSourceLabel::LiveAi,
                photo_outcome_label(outcome),
            );
            // Never release the slot after `generate_image` returned `Ok(img)`:
            // otherwise Telegram API errors on upload would burn paid calls without bound.
            if before_view != WindowView::Gone
                && matches!(
                    outcome,
                    CoverOutcome::Applied | CoverOutcome::Timeout | CoverOutcome::NetworkError
                )
            {
                let after_view =
                    inspect_window(&runtime.storage, &window.campaign_id, &window.id).await;
                if after_view == WindowView::Gone {
                    set_closed_keyboard(
                        &runtime.metrics,
                        &bot,
                        chat_id,
                        message_id,
                        turn_record_id.as_deref(),
                    )
                    .await;
                } else if matches!(outcome, CoverOutcome::Timeout | CoverOutcome::NetworkError) {
                    restore_button_styles(&runtime.metrics, &bot, chat_id, message_id, &target_kb)
                        .await;
                }
            }
        }
        Err(err) => {
            let unbilled = err.is_definitely_unbilled();
            tracing::warn!(
                error = %err,
                unbilled,
                campaign_id = %window.campaign_id.0,
                "live illustration generation failed"
            );
            runtime.metrics.record_photo_outcome(
                dnd_telemetry::GameModeLabel::D20,
                dnd_telemetry::PhotoSourceLabel::LiveAi,
                dnd_telemetry::PhotoOutcomeLabel::GenerationError,
            );
            if let Some(cover) = fallback {
                let before_view =
                    inspect_window(&runtime.storage, &window.campaign_id, &window.id).await;
                let target_kb = if before_view == WindowView::Gone {
                    closed_keyboard(turn_record_id.as_deref())
                } else {
                    keyboard
                };
                let outcome = runtime
                    .illustrations
                    .apply(runtime.bot_id, cover, LIVE_UPLOAD_TIMEOUT, |file| {
                        let photo = InputMediaPhoto::new(file)
                            .caption(&caption)
                            .parse_mode(ParseMode::Html)
                            .show_caption_above_media(true);
                        observe_tg(
                            &runtime.metrics,
                            "editMessageMedia",
                            bot.edit_message_media(chat_id, message_id, InputMedia::Photo(photo))
                                .reply_markup(target_kb.clone())
                                .send(),
                        )
                    })
                    .await;
                if outcome == CoverOutcome::Applied {
                    restore_button_styles(&runtime.metrics, &bot, chat_id, message_id, &target_kb)
                        .await;
                }
                runtime.metrics.record_photo_outcome(
                    dnd_telemetry::GameModeLabel::D20,
                    dnd_telemetry::PhotoSourceLabel::Catalog,
                    photo_outcome_label(outcome),
                );
                if unbilled
                    && should_release_slot(dnd_storage::IllustrationClaim::Inserted, Some(outcome))
                    && let Err(release_err) = runtime
                        .storage
                        .release_campaign_illustration(&window.campaign_id, &slot_key)
                        .await
                {
                    tracing::warn!(
                        error = %release_err,
                        campaign_id = %window.campaign_id.0,
                        "failed to release fallback illustration slot"
                    );
                }
                if before_view != WindowView::Gone
                    && matches!(
                        outcome,
                        CoverOutcome::Applied | CoverOutcome::Timeout | CoverOutcome::NetworkError
                    )
                {
                    let after_view =
                        inspect_window(&runtime.storage, &window.campaign_id, &window.id).await;
                    if after_view == WindowView::Gone {
                        set_closed_keyboard(
                            &runtime.metrics,
                            &bot,
                            chat_id,
                            message_id,
                            turn_record_id.as_deref(),
                        )
                        .await;
                    } else if matches!(outcome, CoverOutcome::Timeout | CoverOutcome::NetworkError)
                    {
                        restore_button_styles(
                            &runtime.metrics,
                            &bot,
                            chat_id,
                            message_id,
                            &target_kb,
                        )
                        .await;
                    }
                }
            } else if unbilled
                && let Err(release_err) = runtime
                    .storage
                    .release_campaign_illustration(&window.campaign_id, &slot_key)
                    .await
            {
                tracing::warn!(
                    error = %release_err,
                    campaign_id = %window.campaign_id.0,
                    "failed to release unused live illustration slot"
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn decorate_for_window(
    ctx: &BotContext,
    bot: &TgBot,
    sent: &Message,
    caption: &str,
    keyboard: InlineKeyboardMarkup,
    cover: Cover,
    window: &dnd_domain::window::ActionWindow,
    slot_key: &str,
    turn_record_id: Option<&str>,
) {
    if inspect_window(&ctx.coordinator.storage, &window.campaign_id, &window.id).await
        != WindowView::Live
    {
        return;
    }
    if ctx.bot_id().is_none() {
        return;
    }
    let claimed = ctx
        .coordinator
        .storage
        .try_claim_campaign_illustration(
            &window.campaign_id,
            slot_key,
            cover.key(),
            MAX_CAMPAIGN_ILLUSTRATIONS,
            crate::bot::now_ms(),
        )
        .await;
    let claim = match claimed {
        Ok(
            claim @ (dnd_storage::IllustrationClaim::Inserted
            | dnd_storage::IllustrationClaim::AlreadyClaimed),
        ) => claim,
        Ok(dnd_storage::IllustrationClaim::CapReached) => {
            ctx.metrics.record_photo_outcome(
                dnd_telemetry::GameModeLabel::D20,
                dnd_telemetry::PhotoSourceLabel::Catalog,
                dnd_telemetry::PhotoOutcomeLabel::CapReached,
            );
            tracing::debug!(
                campaign_id = %window.campaign_id.0,
                "campaign illustration cap reached; keeping text post"
            );
            return;
        }
        Err(err) => {
            tracing::warn!(error = %err, "failed to claim campaign illustration slot");
            return;
        }
    };
    let outcome = decorate(ctx, bot, sent, caption, &keyboard, cover).await;
    let photo_outcome = match outcome {
        Some(CoverOutcome::Applied) => Some(dnd_telemetry::PhotoOutcomeLabel::Applied),
        Some(CoverOutcome::ApiError) => Some(dnd_telemetry::PhotoOutcomeLabel::ApiError),
        Some(CoverOutcome::NetworkError) => Some(dnd_telemetry::PhotoOutcomeLabel::NetworkError),
        Some(CoverOutcome::Timeout) => Some(dnd_telemetry::PhotoOutcomeLabel::Timeout),
        None => None,
    };
    if let Some(reason) = photo_outcome {
        ctx.metrics.record_photo_outcome(
            dnd_telemetry::GameModeLabel::D20,
            dnd_telemetry::PhotoSourceLabel::Catalog,
            reason,
        );
    }
    if should_release_slot(claim, outcome)
        && let Err(err) = ctx
            .coordinator
            .storage
            .release_campaign_illustration(&window.campaign_id, slot_key)
            .await
    {
        tracing::warn!(
            error = %err,
            campaign_id = %window.campaign_id.0,
            "failed to release campaign illustration slot"
        );
    }
    if !matches!(
        outcome,
        Some(CoverOutcome::Applied | CoverOutcome::Timeout | CoverOutcome::NetworkError)
    ) {
        return;
    }
    let after_view =
        inspect_window(&ctx.coordinator.storage, &window.campaign_id, &window.id).await;
    if after_view == WindowView::Gone {
        set_closed_keyboard(&ctx.metrics, bot, sent.chat.id, sent.id, turn_record_id).await;
    } else if matches!(
        outcome,
        Some(CoverOutcome::Timeout | CoverOutcome::NetworkError)
    ) {
        restore_button_styles(&ctx.metrics, bot, sent.chat.id, sent.id, &keyboard).await;
    }
}

async fn decorate(
    ctx: &BotContext,
    bot: &TgBot,
    sent: &Message,
    caption: &str,
    keyboard: &InlineKeyboardMarkup,
    cover: Cover,
) -> Option<CoverOutcome> {
    let bot_id = ctx.bot_id()?;
    let outcome = ctx
        .illustrations
        .apply(bot_id.0, cover, INLINE_COVER_TIMEOUT, |file| {
            let photo = InputMediaPhoto::new(file)
                .caption(caption)
                .parse_mode(ParseMode::Html)
                .show_caption_above_media(true);
            observe_tg(
                &ctx.metrics,
                "editMessageMedia",
                bot.edit_message_media(sent.chat.id, sent.id, InputMedia::Photo(photo))
                    .reply_markup(keyboard.clone())
                    .send(),
            )
        })
        .await;
    if outcome == CoverOutcome::Applied {
        restore_button_styles(&ctx.metrics, bot, sent.chat.id, sent.id, keyboard).await;
    } else {
        tracing::warn!(
            cover = ?cover,
            outcome = outcome.as_str(),
            "illustration cover was not applied"
        );
    }
    Some(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::short_post::render_short_start;
    use serde_json::json;
    use std::{collections::VecDeque, future::ready};

    #[test]
    fn a_fork_illustration_matches_only_public_features() {
        let scenario = dnd_domain::scenario::starter_oneshot_ashen_dawn();
        let scene = &scenario.scenes[&dnd_domain::scenario::SceneId("west-arch".into())];
        assert_eq!(
            Cover::for_scene_intro(&scene.player_intro),
            Some(Cover::StoneArch)
        );
        assert_eq!(
            Cover::for_scene_intro("Под каменной аркой развилка. Внизу темный ход, справа мост."),
            Some(Cover::StoneArch),
        );
        assert_eq!(
            Cover::for_scene_intro(
                "Под каменной аркой развилка. Внизу те\u{0308}мный ход, справа мост."
            ),
            Some(Cover::StoneArch),
        );
        assert_eq!(
            Cover::for_scene_intro("За ярмаркой развилка. Стемнело, вы выходите на мостовую."),
            None
        );
        assert_eq!(
            Cover::for_scene_intro("У развилки под аркой темный ход, но моста больше нет."),
            None
        );
        assert_eq!(
            Cover::for_scene_intro(
                "Развилка: слева каменный мост через поток, справа под аркой темный проход."
            ),
            None
        );
        assert_eq!(Cover::for_scene_intro("Герои увидели мост в долине."), None);
        assert_eq!(Cover::for_scene_intro(""), None);
    }

    #[test]
    fn scene_intro_rejects_orientation_conflicts_and_negation() {
        for intro in [
            "Под аркой развилка: мост слева, темный ход справа.",
            "Под аркой развилка. Слева мост, внизу темный ход.",
            "Под аркой развилка. Налево мост, направо темный ход.",
            "Через арку проходит караван. На развилке темнеет, у моста стража.",
            "Под аркой развилка. Слева темный ход, а моста, увы, нет.",
            "Арка и развилка, слева темный ход, справа мост, но развилки здесь нет.",
        ] {
            assert_eq!(Cover::for_scene_intro(intro), None);
        }
    }

    #[test]
    fn cover_and_caption_use_only_the_rendered_opening() {
        let intro = "За окном ливень. У камина спорят о пропавших учениках.";
        assert_eq!(Cover::for_opening(intro), Cover::HarborTavern);
        assert_eq!(
            Cover::for_opening("На перевале сильный ветер."),
            Cover::FantasyRoad
        );
        assert_eq!(
            Cover::for_opening("В таверне висит портрет."),
            Cover::FantasyRoad
        );
        assert_eq!(
            Cover::for_opening("В трактире открылся портал."),
            Cover::FantasyRoad
        );
        let mut post = render_short_start("Гавань & мост", intro, 1_000, false);
        assert!(post.opening_caption().is_some());
        assert!(post.main_html.contains("Ответьте на этот пост."));
        post.main_html = "<b>".to_owned() + &"🎲".repeat(513) + "</b>";
        assert!(post.opening_caption().is_none());
    }

    #[tokio::test]
    async fn cache_uses_current_bot_and_reuploads_a_rejected_id_once() {
        let catalog = IllustrationCatalog::default();
        let mut requests = Vec::new();
        let photo = |id: &str| {
            serde_json::from_value(json!({
                "message_id": 1, "date": 1, "chat": {"id": 9, "type": "private", "first_name": "A"},
                "photo": [{"file_id": id, "file_unique_id": "unique", "width": 10, "height": 10}]
            }))
            .unwrap()
        };
        let mut responses = VecDeque::from([
            Ok(photo("first")),
            Err(RequestError::Api(ApiError::FileIdInvalid)),
            Ok(photo("second")),
            Err(RequestError::Api(ApiError::MessageNotModified)),
            Ok(photo("other-bot")),
        ]);
        let mut edit = |file: InputFile| {
            requests.push(serde_json::to_value(file).unwrap());
            ready(responses.pop_front().unwrap())
        };
        for bot in [1, 1, 1, 2] {
            catalog
                .apply(bot, Cover::HarborTavern, INLINE_COVER_TIMEOUT, &mut edit)
                .await;
        }
        assert_eq!(requests.len(), 5);
        assert_eq!(requests[1], "first");
        assert_eq!(requests[3], "second");
        for index in [0, 2, 4] {
            assert!(requests[index].as_str().unwrap().starts_with("attach://"));
        }
    }

    #[tokio::test]
    async fn unknown_api_error_evicts_cache_and_reuploads_once() {
        let catalog = IllustrationCatalog::default();
        let mut requests = Vec::new();
        let photo = |id: &str| {
            serde_json::from_value(json!({
                "message_id": 1, "date": 1, "chat": {"id": 9, "type": "private", "first_name": "A"},
                "photo": [{"file_id": id, "file_unique_id": "unique", "width": 10, "height": 10}]
            }))
            .unwrap()
        };
        let mut responses = VecDeque::from([
            Ok(photo("cached")),
            Err(RequestError::Api(ApiError::Unknown(
                "wrong remote file identifier specified".into(),
            ))),
            Ok(photo("fresh")),
        ]);
        let mut edit = |file: InputFile| {
            requests.push(serde_json::to_value(file).unwrap());
            ready(responses.pop_front().unwrap())
        };
        catalog
            .apply(1, Cover::HarborTavern, INLINE_COVER_TIMEOUT, &mut edit)
            .await;
        catalog
            .apply(1, Cover::HarborTavern, INLINE_COVER_TIMEOUT, &mut edit)
            .await;
        assert_eq!(requests.len(), 3);
        assert!(requests[0].as_str().unwrap().starts_with("attach://"));
        assert_eq!(requests[1], "cached");
        assert!(requests[2].as_str().unwrap().starts_with("attach://"));
    }

    fn jpeg_dimensions(bytes: &[u8]) -> Option<(u16, u16)> {
        let mut i = 2usize;
        while i + 9 < bytes.len() {
            if bytes[i] != 0xFF {
                i += 1;
                continue;
            }
            let marker = bytes[i + 1];
            if marker == 0xD9 || marker == 0xDA {
                break;
            }
            if marker == 0x00 || marker == 0xFF {
                i += 1;
                continue;
            }
            let len = usize::from(u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]));
            if matches!(marker, 0xC0 | 0xC2) && i + 9 <= bytes.len() {
                let h = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]);
                let w = u16::from_be_bytes([bytes[i + 7], bytes[i + 8]]);
                return Some((w, h));
            }
            if len < 2 {
                break;
            }
            i += 2 + len;
        }
        None
    }

    #[test]
    fn embedded_jpegs_use_jpeg_markers_and_stay_under_the_size_budget() {
        let assets: [(&str, &[u8]); 5] = [
            (
                "harbor-tavern-v1.jpg",
                include_bytes!("../assets/illustrations/harbor-tavern-v1.jpg"),
            ),
            (
                "fantasy-road-v1.jpg",
                include_bytes!("../assets/illustrations/fantasy-road-v1.jpg"),
            ),
            (
                "stone-arch-fork-v1.jpg",
                include_bytes!("../assets/illustrations/stone-arch-fork-v1.jpg"),
            ),
            (
                "attic-sanctum-v1.jpg",
                include_bytes!("../assets/illustrations/attic-sanctum-v1.jpg"),
            ),
            (
                "chapter-threshold-v1.jpg",
                include_bytes!("../assets/illustrations/chapter-threshold-v1.jpg"),
            ),
        ];
        for (name, bytes) in assets {
            assert!(bytes.starts_with(&[0xFF, 0xD8]), "{name}");
            assert!(bytes.ends_with(&[0xFF, 0xD9]), "{name}");
            assert_eq!(jpeg_dimensions(bytes), Some((1536, 1024)), "{name}");
            assert!(bytes.len() < 500_000, "{name}: {}", bytes.len());
            assert!(!bytes.windows(6).any(|w| w == b"Exif\0\0"), "{name}");
            assert!(
                !bytes
                    .windows(b"http://ns.adobe.com/xap".len())
                    .any(|w| w == b"http://ns.adobe.com/xap"),
                "{name}"
            );
            assert!(!bytes.windows(4).any(|w| w == b"jumb"), "{name}");
        }
    }

    #[test]
    fn boss_entry_cover_selects_attic_only_from_public_intro() {
        assert_eq!(
            Cover::for_boss_entry("Вы поднимаетесь на чердак. Сквозь крышу пробивается свет."),
            Cover::AtticSanctum
        );
        assert_eq!(
            Cover::for_boss_entry("Древняя каменная башня открывает ворота."),
            Cover::ChapterThreshold
        );
        assert_eq!(
            Cover::for_boss_entry("На балконе вас ждет засада."),
            Cover::ChapterThreshold
        );
        assert_eq!(
            Cover::for_boss_entry("Крышка саркофага со скрежетом сдвигается."),
            Cover::ChapterThreshold
        );
    }

    fn test_resolution(
        advanced_to_act: Option<u8>,
        next_scene_kind: Option<dnd_domain::scenario::SceneKind>,
        next_scene_intro: Option<&str>,
    ) -> WindowResolution {
        let mut resolution: WindowResolution = serde_json::from_value(json!({
            "window_id": "window-1",
            "campaign_id": "campaign-1",
            "narration": "Нарратив.",
            "roll_summaries": [],
            "next_scene_id": "scene-1",
            "next_window": null,
            "is_campaign_finished": false,
            "state_changes": [],
            "next_scene_intro": next_scene_intro,
            "turn_record_id": null,
            "summary": null,
        }))
        .unwrap();
        resolution.advanced_to_act = advanced_to_act;
        resolution.next_scene_kind = next_scene_kind;
        resolution
    }

    #[test]
    fn scene_entry_cover_selects_only_milestones_and_matching_scenes() {
        let chapter = test_resolution(Some(2), None, None);
        assert_eq!(
            scene_entry_cover(&chapter),
            Some((Cover::ChapterThreshold, true))
        );

        let attic = test_resolution(
            None,
            Some(dnd_domain::scenario::SceneKind::BossFinale),
            Some("Вы поднимаетесь на чердак. Балки скрипят."),
        );
        assert_eq!(scene_entry_cover(&attic), Some((Cover::AtticSanctum, true)));

        let boss_chapter = test_resolution(
            Some(2),
            Some(dnd_domain::scenario::SceneKind::BossFinale),
            Some("Вы поднимаетесь на чердак."),
        );
        assert_eq!(
            scene_entry_cover(&boss_chapter),
            Some((Cover::AtticSanctum, true))
        );

        let gate = test_resolution(
            None,
            Some(dnd_domain::scenario::SceneKind::BossFinale),
            Some("Каменные врата зала открываются."),
        );
        assert_eq!(
            scene_entry_cover(&gate),
            Some((Cover::ChapterThreshold, true))
        );

        let combat_round = test_resolution(
            None,
            Some(dnd_domain::scenario::SceneKind::BossFinale),
            None,
        );
        assert_eq!(scene_entry_cover(&combat_round), None);

        let ordinary = test_resolution(None, None, Some("Вы стоите на площади."));
        assert_eq!(scene_entry_cover(&ordinary), None);

        let arch = test_resolution(
            None,
            None,
            Some("Под каменной аркой развилка. Внизу темный ход, справа мост."),
        );
        assert_eq!(scene_entry_cover(&arch), Some((Cover::StoneArch, false)));
    }

    #[test]
    fn should_release_slot_only_on_api_error_or_missing_bot() {
        use dnd_storage::IllustrationClaim;
        assert!(should_release_slot(
            IllustrationClaim::Inserted,
            Some(CoverOutcome::ApiError)
        ));
        assert!(should_release_slot(IllustrationClaim::Inserted, None));
        assert!(!should_release_slot(
            IllustrationClaim::AlreadyClaimed,
            Some(CoverOutcome::ApiError)
        ));
        assert!(!should_release_slot(
            IllustrationClaim::Inserted,
            Some(CoverOutcome::NetworkError)
        ));
        assert!(!should_release_slot(
            IllustrationClaim::Inserted,
            Some(CoverOutcome::Timeout)
        ));
        assert!(!should_release_slot(
            IllustrationClaim::Inserted,
            Some(CoverOutcome::Applied)
        ));
    }

    #[tokio::test]
    async fn chat_illustrations_opt_in_overrides_env_allowlist_and_private_default() {
        use dnd_storage::Storage as _;

        let storage = std::sync::Arc::new(
            dnd_storage::sqlite::SqliteStorage::new("sqlite::memory:")
                .await
                .unwrap(),
        );
        storage.migrate().await.unwrap();
        let llm = std::sync::Arc::new(dnd_ai::mock::MockLlmProvider::new(Vec::new()));
        let coordinator = std::sync::Arc::new(dnd_engine::coordinator::TurnCoordinator::new(
            storage.clone(),
            llm,
            "mock".into(),
            dnd_domain::scenario::starter_oneshot_ashen_dawn(),
        ));
        let metrics = std::sync::Arc::new(dnd_telemetry::Metrics::new("0.16.0", "sqlite"));
        let ctx = BotContext::new(coordinator, metrics).with_illustrated_chats(vec![-1001]);

        assert!(chat_illustrations_enabled(&ctx, -1001, false).await);
        assert!(!chat_illustrations_enabled(&ctx, -1002, false).await);
        assert!(!chat_illustrations_enabled(&ctx, 777, true).await);

        storage
            .set_chat_illustrations_enabled(-1001, Some(false))
            .await
            .unwrap();
        assert!(!chat_illustrations_enabled(&ctx, -1001, false).await);

        storage
            .set_chat_illustrations_enabled(-1002, Some(true))
            .await
            .unwrap();
        assert!(chat_illustrations_enabled(&ctx, -1002, false).await);

        storage
            .set_chat_illustrations_enabled(777, Some(true))
            .await
            .unwrap();
        assert!(chat_illustrations_enabled(&ctx, 777, true).await);

        storage
            .set_chat_illustrations_enabled(-1001, None)
            .await
            .unwrap();
        assert!(chat_illustrations_enabled(&ctx, -1001, false).await);
    }

    async fn spawn_tg_stub() -> (
        TgBot,
        tokio::sync::mpsc::UnboundedReceiver<(String, String)>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut req = Vec::new();
                let mut buf = [0u8; 8192];
                let mut header_end = None;
                let mut content_len = 0usize;
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                    if header_end.is_none()
                        && let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&req[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && req.len() >= end + content_len
                    {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&req[..header_end.unwrap_or(req.len())]);
                let path = head
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("")
                    .to_owned();
                let body_str =
                    String::from_utf8_lossy(&req[header_end.unwrap_or(req.len())..]).into_owned();
                let _ = tx.send((path, body_str));
                let resp_json = json!({
                    "ok": true,
                    "result": {
                        "message_id": 42,
                        "date": 1,
                        "chat": {"id": -1001, "type": "supergroup", "title": "Test"},
                        "photo": [{"file_id": "fid-1", "file_unique_id": "uid-1", "width": 10, "height": 10}]
                    }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{resp_json}",
                    resp_json.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let inner = teloxide::Bot::with_client("123:test", client.clone())
            .set_api_url(url.parse().unwrap());
        let raw = tg_raw::TgRaw::new(
            client,
            &url,
            "123:test",
            Arc::new(crate::MetricsRawObserver {
                metrics: Arc::new(Metrics::new("test", "sqlite")),
            }),
        );
        let bot = tg_raw::StyledBot::new(inner, raw, Arc::new(crate::IronscribeButtonPolicy))
            .throttle(teloxide::adaptors::throttle::Limits::default());
        (bot, rx, server)
    }

    #[tokio::test]
    async fn live_cover_applies_generated_image_and_restores_button_styles() {
        use dnd_storage::Storage as _;
        let storage = Arc::new(
            dnd_storage::sqlite::SqliteStorage::new("sqlite::memory:")
                .await
                .unwrap(),
        );
        storage.migrate().await.unwrap();
        let llm = Arc::new(dnd_ai::mock::MockLlmProvider::new(Vec::new()));
        llm.push_image_ok(dnd_ai::provider::GeneratedImage {
            bytes: vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n', 1, 2, 3],
            mime_type: "image/png",
            file_name: "scene-cover.png",
        });
        let coordinator = Arc::new(dnd_engine::coordinator::TurnCoordinator::new(
            storage.clone(),
            llm.clone(),
            "mock".into(),
            dnd_domain::scenario::starter_oneshot_ashen_dawn(),
        ));
        let (_, window) = coordinator
            .start_oneshot(
                -1001,
                None,
                dnd_domain::model::UserId(1),
                dnd_domain::window::WindowPreset::Fast2h,
                1_000,
            )
            .await
            .unwrap();
        let metrics = Arc::new(Metrics::new("0.17.0", "sqlite"));
        let ctx = BotContext::new(coordinator, metrics.clone())
            .with_live_illustrated_chats(vec![-1001])
            .with_image_generator(llm.clone(), "fixture-image".into());
        assert!(live_illustrations_active(&ctx, -1001, false).await);
        storage
            .set_chat_illustrations_enabled(-1001, Some(false))
            .await
            .unwrap();
        assert!(!live_illustrations_active(&ctx, -1001, false).await);
        storage
            .set_chat_illustrations_enabled(-1001, Some(true))
            .await
            .unwrap();

        let (bot, mut rx, server) = spawn_tg_stub().await;
        let runtime = CoverRuntime {
            storage: storage.clone(),
            metrics,
            illustrations: ctx.illustrations.clone(),
            bot_id: 123,
            cancel: CancellationToken::new(),
        };
        let kb =
            InlineKeyboardMarkup::new(vec![vec![teloxide::types::InlineKeyboardButton::callback(
                "Атака",
                "sa:0:0",
            )]]);
        run_live_cover(
            runtime,
            bot,
            ChatId(-1001),
            MessageId(42),
            "<b>Таверна</b>".into(),
            kb,
            "Пепельный рассвет".into(),
            "В таверне гаснут свечи.".into(),
            true,
            MAX_CAMPAIGN_ILLUSTRATIONS,
            Some(Cover::HarborTavern),
            window.clone(),
            format!("opening:{}", window.id.0),
            None,
        )
        .await;
        let (p1, _) = rx.recv().await.unwrap();
        let (p2, b2) = rx.recv().await.unwrap();
        assert!(
            p1.to_ascii_lowercase().ends_with("/editmessagemedia"),
            "{p1}"
        );
        assert!(
            p2.to_ascii_lowercase().ends_with("/editmessagereplymarkup"),
            "{p2}"
        );
        assert!(b2.contains("primary"), "{b2}");
        assert_eq!(llm.recorded_image_requests().len(), 1);
        assert_eq!(
            storage
                .count_campaign_illustrations(&window.campaign_id)
                .await
                .unwrap(),
            1
        );
        server.abort();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn live_cover_generation_error_falls_back_or_releases_slot() {
        use dnd_storage::Storage as _;
        struct UnbilledRejectGen;
        #[async_trait::async_trait]
        impl ImageGenerator for UnbilledRejectGen {
            async fn generate_image(
                &self,
                _req: ImageGenRequest,
            ) -> Result<dnd_ai::provider::GeneratedImage, dnd_ai::provider::LlmError> {
                Err(dnd_ai::provider::LlmError::ImageRejected {
                    status: 400,
                    message: "bad prompt".into(),
                })
            }
        }
        let storage = Arc::new(
            dnd_storage::sqlite::SqliteStorage::new("sqlite::memory:")
                .await
                .unwrap(),
        );
        storage.migrate().await.unwrap();
        let llm = Arc::new(dnd_ai::mock::MockLlmProvider::new(Vec::new()));
        llm.push_image_err("boom-1");
        llm.push_image_err("boom-2");
        let coordinator = Arc::new(dnd_engine::coordinator::TurnCoordinator::new(
            storage.clone(),
            llm.clone(),
            "mock".into(),
            dnd_domain::scenario::starter_oneshot_ashen_dawn(),
        ));
        let (_, window) = coordinator
            .start_oneshot(
                -1001,
                None,
                dnd_domain::model::UserId(1),
                dnd_domain::window::WindowPreset::Fast2h,
                1_000,
            )
            .await
            .unwrap();
        let metrics = Arc::new(Metrics::new("0.17.0", "sqlite"));
        let llm = Arc::new(UnbilledRejectGen);
        let ctx = BotContext::new(coordinator, metrics.clone())
            .with_live_illustrated_chats(vec![-1001])
            .with_image_generator(llm, "fixture-image".into());
        let (bot, mut rx, server) = spawn_tg_stub().await;
        let runtime = CoverRuntime {
            storage: storage.clone(),
            metrics,
            illustrations: ctx.illustrations.clone(),
            bot_id: 123,
            cancel: CancellationToken::new(),
        };
        // Case 1: unbilled reject with no fallback -> releases slot so cap is not burned.
        run_live_cover(
            runtime.clone(),
            bot.clone(),
            ChatId(-1001),
            MessageId(42),
            "<b>Сцена</b>".into(),
            InlineKeyboardMarkup::default(),
            "Кампания".into(),
            "Улицы пусты.".into(),
            false,
            MAX_CAMPAIGN_ILLUSTRATIONS.saturating_sub(1),
            None,
            window.clone(),
            "window:no-fallback".into(),
            None,
        )
        .await;
        assert_eq!(
            storage
                .count_campaign_illustrations(&window.campaign_id)
                .await
                .unwrap(),
            0
        );
        // Case 2: catalog fallback -> applies static cover and keeps slot.
        run_live_cover(
            runtime,
            bot,
            ChatId(-1001),
            MessageId(42),
            "<b>Старт</b>".into(),
            InlineKeyboardMarkup::default(),
            "Кампания".into(),
            "За окном ливень. У камина спорят.".into(),
            true,
            MAX_CAMPAIGN_ILLUSTRATIONS,
            Some(Cover::HarborTavern),
            window.clone(),
            "opening:fallback".into(),
            None,
        )
        .await;
        let (path, _) = rx.recv().await.unwrap();
        assert!(
            path.to_ascii_lowercase().ends_with("/editmessagemedia"),
            "{path}"
        );
        assert_eq!(
            storage
                .count_campaign_illustrations(&window.campaign_id)
                .await
                .unwrap(),
            1
        );
        server.abort();
    }

    #[tokio::test]
    async fn live_cover_window_closed_during_generation_swaps_to_closed_keyboard() {
        use dnd_storage::Storage as _;
        struct ClosingImageGen {
            storage: Arc<dyn Storage>,
            window: dnd_domain::window::ActionWindow,
        }
        #[async_trait::async_trait]
        impl ImageGenerator for ClosingImageGen {
            async fn generate_image(
                &self,
                _req: ImageGenRequest,
            ) -> Result<dnd_ai::provider::GeneratedImage, dnd_ai::provider::LlmError> {
                let mut closed = self.window.clone();
                closed.status = WindowStatus::Closed;
                self.storage.upsert_window(&closed).await.unwrap();
                Ok(dnd_ai::provider::GeneratedImage {
                    bytes: vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n', 1],
                    mime_type: "image/png",
                    file_name: "scene-cover.png",
                })
            }
        }
        let storage = Arc::new(
            dnd_storage::sqlite::SqliteStorage::new("sqlite::memory:")
                .await
                .unwrap(),
        );
        storage.migrate().await.unwrap();
        let llm = Arc::new(dnd_ai::mock::MockLlmProvider::new(Vec::new()));
        let coordinator = Arc::new(dnd_engine::coordinator::TurnCoordinator::new(
            storage.clone(),
            llm.clone(),
            "mock".into(),
            dnd_domain::scenario::starter_oneshot_ashen_dawn(),
        ));
        let (_, mut window) = coordinator
            .start_oneshot(
                -1001,
                None,
                dnd_domain::model::UserId(1),
                dnd_domain::window::WindowPreset::Fast2h,
                1_000,
            )
            .await
            .unwrap();
        let closing_gen = Arc::new(ClosingImageGen {
            storage: storage.clone(),
            window: window.clone(),
        });
        window.status = WindowStatus::Open;
        let metrics = Arc::new(Metrics::new("0.17.0", "sqlite"));
        let ctx = BotContext::new(coordinator, metrics.clone())
            .with_live_illustrated_chats(vec![-1001])
            .with_image_generator(closing_gen, "fixture-image".into());
        let (bot, mut rx, server) = spawn_tg_stub().await;
        let runtime = CoverRuntime {
            storage,
            metrics,
            illustrations: ctx.illustrations.clone(),
            bot_id: 123,
            cancel: CancellationToken::new(),
        };
        let stale_kb =
            InlineKeyboardMarkup::new(vec![vec![teloxide::types::InlineKeyboardButton::callback(
                "Устарело",
                "sa:0:0",
            )]]);
        run_live_cover(
            runtime,
            bot,
            ChatId(-1001),
            MessageId(42),
            "<b>Сцена</b>".into(),
            stale_kb,
            "Кампания".into(),
            "Текст сцены.".into(),
            false,
            MAX_CAMPAIGN_ILLUSTRATIONS.saturating_sub(1),
            None,
            window,
            "window:closed".into(),
            Some("rec-1".into()),
        )
        .await;
        let (p1, b1) = rx.recv().await.unwrap();
        let (p2, b2) = rx.recv().await.unwrap();
        assert!(
            p1.to_ascii_lowercase().ends_with("/editmessagemedia"),
            "{p1}"
        );
        assert!(!b1.contains("sa:0:0"), "{b1}");
        assert!(
            p2.to_ascii_lowercase().ends_with("/editmessagereplymarkup"),
            "{p2}"
        );
        assert!(b2.contains("dt:rec-1"), "{b2}");
        assert!(!b2.contains("sa:0:0"), "{b2}");
        server.abort();
    }

    #[tokio::test]
    async fn live_cover_keeps_buttons_when_window_is_closing_during_upload() {
        use dnd_storage::Storage as _;
        struct ClosingTransitionGen {
            storage: Arc<dyn Storage>,
            window: dnd_domain::window::ActionWindow,
        }
        #[async_trait::async_trait]
        impl ImageGenerator for ClosingTransitionGen {
            async fn generate_image(
                &self,
                _req: ImageGenRequest,
            ) -> Result<dnd_ai::provider::GeneratedImage, dnd_ai::provider::LlmError> {
                let mut closing = self.window.clone();
                closing.status = WindowStatus::Closing;
                self.storage.upsert_window(&closing).await.unwrap();
                Ok(dnd_ai::provider::GeneratedImage {
                    bytes: vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n', 1],
                    mime_type: "image/png",
                    file_name: "scene-cover.png",
                })
            }
        }
        let storage = Arc::new(
            dnd_storage::sqlite::SqliteStorage::new("sqlite::memory:")
                .await
                .unwrap(),
        );
        storage.migrate().await.unwrap();
        let llm = Arc::new(dnd_ai::mock::MockLlmProvider::new(Vec::new()));
        let coordinator = Arc::new(dnd_engine::coordinator::TurnCoordinator::new(
            storage.clone(),
            llm,
            "mock".into(),
            dnd_domain::scenario::starter_oneshot_ashen_dawn(),
        ));
        let (_, window) = coordinator
            .start_oneshot(
                -1001,
                None,
                dnd_domain::model::UserId(1),
                dnd_domain::window::WindowPreset::Fast2h,
                1_000,
            )
            .await
            .unwrap();
        let closing_gen = Arc::new(ClosingTransitionGen {
            storage: storage.clone(),
            window: window.clone(),
        });
        let metrics = Arc::new(Metrics::new("0.17.1", "sqlite"));
        let ctx = BotContext::new(coordinator, metrics.clone())
            .with_live_illustrated_chats(vec![-1001])
            .with_image_generator(closing_gen, "fixture-image".into());
        let (bot, mut rx, server) = spawn_tg_stub().await;
        let runtime = CoverRuntime {
            storage,
            metrics,
            illustrations: ctx.illustrations.clone(),
            bot_id: 123,
            cancel: CancellationToken::new(),
        };
        let active_kb =
            InlineKeyboardMarkup::new(vec![vec![teloxide::types::InlineKeyboardButton::callback(
                "Осмотреть",
                "sa:0:0",
            )]]);
        run_live_cover(
            runtime,
            bot,
            ChatId(-1001),
            MessageId(42),
            "<b>Сцена</b>".into(),
            active_kb,
            "Кампания".into(),
            "Текст сцены.".into(),
            false,
            MAX_CAMPAIGN_ILLUSTRATIONS.saturating_sub(1),
            None,
            window,
            "window:closing".into(),
            Some("rec-1".into()),
        )
        .await;
        let (p1, b1) = rx.recv().await.unwrap();
        let (p2, b2) = rx.recv().await.unwrap();
        assert!(
            p1.to_ascii_lowercase().ends_with("/editmessagemedia"),
            "{p1}"
        );
        assert!(b1.contains("sa:0:0"), "{b1}");
        assert!(
            p2.to_ascii_lowercase().ends_with("/editmessagereplymarkup"),
            "{p2}"
        );
        assert!(b2.contains("sa:0:0"), "{b2}");
        assert!(!b2.contains("dt:rec-1"), "{b2}");
        server.abort();
    }

    async fn spawn_tg_error_stub(
        status: u16,
        body: &'static str,
    ) -> (TgBot, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 {status} Error\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let inner = teloxide::Bot::with_client("123:test", client.clone())
            .set_api_url(url.parse().unwrap());
        let raw = tg_raw::TgRaw::new(
            client,
            &url,
            "123:test",
            Arc::new(crate::MetricsRawObserver {
                metrics: Arc::new(Metrics::new("test", "sqlite")),
            }),
        );
        let bot = tg_raw::StyledBot::new(inner, raw, Arc::new(crate::IronscribeButtonPolicy))
            .throttle(teloxide::adaptors::throttle::Limits::default());
        (bot, server)
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn live_cover_retains_slot_on_telegram_api_error_and_timeout_gen_but_releases_on_unbilled_reject()
     {
        use dnd_storage::Storage as _;
        enum Mode {
            OkImg,
            Timeout,
            Unbilled,
        }
        struct ModeGen(Mode);
        #[async_trait::async_trait]
        impl ImageGenerator for ModeGen {
            async fn generate_image(
                &self,
                _req: ImageGenRequest,
            ) -> Result<dnd_ai::provider::GeneratedImage, dnd_ai::provider::LlmError> {
                match self.0 {
                    Mode::OkImg => Ok(dnd_ai::provider::GeneratedImage {
                        bytes: vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n', 1],
                        mime_type: "image/png",
                        file_name: "scene-cover.png",
                    }),
                    Mode::Timeout => Err(dnd_ai::provider::LlmError::Http {
                        kind: dnd_ai::provider::HttpFailureKind::Timeout,
                        kind_label: "timeout",
                        message: "timed out".into(),
                    }),
                    Mode::Unbilled => Err(dnd_ai::provider::LlmError::ImageRejected {
                        status: 400,
                        message: "invalid".into(),
                    }),
                }
            }
        }
        let storage = Arc::new(
            dnd_storage::sqlite::SqliteStorage::new("sqlite::memory:")
                .await
                .unwrap(),
        );
        storage.migrate().await.unwrap();
        let llm = Arc::new(dnd_ai::mock::MockLlmProvider::new(Vec::new()));
        let coordinator = Arc::new(dnd_engine::coordinator::TurnCoordinator::new(
            storage.clone(),
            llm,
            "mock".into(),
            dnd_domain::scenario::starter_oneshot_ashen_dawn(),
        ));
        let (_, window) = coordinator
            .start_oneshot(
                -1001,
                None,
                dnd_domain::model::UserId(1),
                dnd_domain::window::WindowPreset::Fast2h,
                1_000,
            )
            .await
            .unwrap();
        let metrics = Arc::new(Metrics::new("0.17.1", "sqlite"));
        let (err_bot, server) = spawn_tg_error_stub(
            400,
            r#"{"ok":false,"error_code":400,"description":"Bad Request: not enough rights to send photos"}"#,
        )
        .await;

        // 1. Ok(img) + Telegram 400 ApiError -> slot retained (count == 1).
        let ctx = BotContext::new(coordinator.clone(), metrics.clone())
            .with_live_illustrated_chats(vec![-1001])
            .with_image_generator(Arc::new(ModeGen(Mode::OkImg)), "fixture-image".into());
        let rt = CoverRuntime {
            storage: storage.clone(),
            metrics: metrics.clone(),
            illustrations: ctx.illustrations.clone(),
            bot_id: 123,
            cancel: CancellationToken::new(),
        };
        run_live_cover(
            rt,
            err_bot.clone(),
            ChatId(-1001),
            MessageId(42),
            "<b>Сцена</b>".into(),
            InlineKeyboardMarkup::default(),
            "Кампания".into(),
            "Текст.".into(),
            false,
            MAX_CAMPAIGN_ILLUSTRATIONS,
            None,
            window.clone(),
            "slot:tg-err".into(),
            None,
        )
        .await;
        assert_eq!(
            storage
                .count_campaign_illustrations(&window.campaign_id)
                .await
                .unwrap(),
            1
        );

        // 2. Timeout during generation (no fallback) -> slot retained (count == 2).
        let ctx = BotContext::new(coordinator.clone(), metrics.clone())
            .with_live_illustrated_chats(vec![-1001])
            .with_image_generator(Arc::new(ModeGen(Mode::Timeout)), "fixture-image".into());
        let rt = CoverRuntime {
            storage: storage.clone(),
            metrics: metrics.clone(),
            illustrations: ctx.illustrations.clone(),
            bot_id: 123,
            cancel: CancellationToken::new(),
        };
        run_live_cover(
            rt,
            err_bot.clone(),
            ChatId(-1001),
            MessageId(42),
            "<b>Сцена</b>".into(),
            InlineKeyboardMarkup::default(),
            "Кампания".into(),
            "Текст.".into(),
            false,
            MAX_CAMPAIGN_ILLUSTRATIONS,
            None,
            window.clone(),
            "slot:timeout".into(),
            None,
        )
        .await;
        assert_eq!(
            storage
                .count_campaign_illustrations(&window.campaign_id)
                .await
                .unwrap(),
            2
        );

        // 3. Unbilled 400 reject (no fallback) -> slot released (count stays 2).
        let ctx = BotContext::new(coordinator, metrics.clone())
            .with_live_illustrated_chats(vec![-1001])
            .with_image_generator(Arc::new(ModeGen(Mode::Unbilled)), "fixture-image".into());
        let rt = CoverRuntime {
            storage: storage.clone(),
            metrics,
            illustrations: ctx.illustrations.clone(),
            bot_id: 123,
            cancel: CancellationToken::new(),
        };
        run_live_cover(
            rt,
            err_bot,
            ChatId(-1001),
            MessageId(42),
            "<b>Сцена</b>".into(),
            InlineKeyboardMarkup::default(),
            "Кампания".into(),
            "Текст.".into(),
            false,
            MAX_CAMPAIGN_ILLUSTRATIONS,
            None,
            window.clone(),
            "slot:unbilled".into(),
            None,
        )
        .await;
        assert_eq!(
            storage
                .count_campaign_illustrations(&window.campaign_id)
                .await
                .unwrap(),
            2
        );
        server.abort();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn live_cover_atomic_cap_reserves_fourth_slot_for_milestone() {
        use dnd_storage::Storage as _;
        let storage = Arc::new(
            dnd_storage::sqlite::SqliteStorage::new("sqlite::memory:")
                .await
                .unwrap(),
        );
        storage.migrate().await.unwrap();
        let llm = Arc::new(dnd_ai::mock::MockLlmProvider::new(Vec::new()));
        for _ in 0..4 {
            llm.push_image_ok(dnd_ai::provider::GeneratedImage {
                bytes: vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n', 1],
                mime_type: "image/png",
                file_name: "scene-cover.png",
            });
        }
        let coordinator = Arc::new(dnd_engine::coordinator::TurnCoordinator::new(
            storage.clone(),
            llm.clone(),
            "mock".into(),
            dnd_domain::scenario::starter_oneshot_ashen_dawn(),
        ));
        let (_, window) = coordinator
            .start_oneshot(
                -1001,
                None,
                dnd_domain::model::UserId(1),
                dnd_domain::window::WindowPreset::Fast2h,
                1_000,
            )
            .await
            .unwrap();
        let metrics = Arc::new(Metrics::new("0.17.1", "sqlite"));
        let ctx = BotContext::new(coordinator, metrics.clone())
            .with_live_illustrated_chats(vec![-1001])
            .with_image_generator(llm.clone(), "fixture-image".into());
        let (bot, _rx, server) = spawn_tg_stub().await;
        let rt = CoverRuntime {
            storage: storage.clone(),
            metrics,
            illustrations: ctx.illustrations.clone(),
            bot_id: 123,
            cancel: CancellationToken::new(),
        };

        // 3 non-milestone scenes claim slots 1..=3.
        for i in 1..=3 {
            run_live_cover(
                rt.clone(),
                bot.clone(),
                ChatId(-1001),
                MessageId(42),
                "<b>Сцена</b>".into(),
                InlineKeyboardMarkup::default(),
                "Кампания".into(),
                "Текст.".into(),
                false,
                MAX_CAMPAIGN_ILLUSTRATIONS.saturating_sub(1),
                None,
                window.clone(),
                format!("window:scene-{i}"),
                None,
            )
            .await;
        }
        assert_eq!(
            storage
                .count_campaign_illustrations(&window.campaign_id)
                .await
                .unwrap(),
            3
        );
        assert_eq!(llm.recorded_image_requests().len(), 3);

        // 4th non-milestone scene hits atomic cap 3 without calling the generator.
        run_live_cover(
            rt.clone(),
            bot.clone(),
            ChatId(-1001),
            MessageId(42),
            "<b>Сцена</b>".into(),
            InlineKeyboardMarkup::default(),
            "Кампания".into(),
            "Текст.".into(),
            false,
            MAX_CAMPAIGN_ILLUSTRATIONS.saturating_sub(1),
            None,
            window.clone(),
            "window:scene-4".into(),
            None,
        )
        .await;
        assert_eq!(
            storage
                .count_campaign_illustrations(&window.campaign_id)
                .await
                .unwrap(),
            3
        );
        assert_eq!(llm.recorded_image_requests().len(), 3);

        // Duplicate claim for already-claimed slot also does not call the generator.
        run_live_cover(
            rt.clone(),
            bot.clone(),
            ChatId(-1001),
            MessageId(42),
            "<b>Сцена</b>".into(),
            InlineKeyboardMarkup::default(),
            "Кампания".into(),
            "Текст.".into(),
            true,
            MAX_CAMPAIGN_ILLUSTRATIONS,
            None,
            window.clone(),
            "window:scene-1".into(),
            None,
        )
        .await;
        assert_eq!(llm.recorded_image_requests().len(), 3);

        // Milestone scene claims the reserved 4th slot.
        run_live_cover(
            rt,
            bot,
            ChatId(-1001),
            MessageId(42),
            "<b>Финал</b>".into(),
            InlineKeyboardMarkup::default(),
            "Кампания".into(),
            "Чердак перед боссом.".into(),
            true,
            MAX_CAMPAIGN_ILLUSTRATIONS,
            None,
            window.clone(),
            "window:boss".into(),
            None,
        )
        .await;
        assert_eq!(
            storage
                .count_campaign_illustrations(&window.campaign_id)
                .await
                .unwrap(),
            4
        );
        assert_eq!(llm.recorded_image_requests().len(), 4);
        server.abort();
    }

    #[tokio::test]
    async fn live_cover_aborts_queued_task_when_cancelled() {
        use dnd_storage::Storage as _;
        let storage = Arc::new(
            dnd_storage::sqlite::SqliteStorage::new("sqlite::memory:")
                .await
                .unwrap(),
        );
        storage.migrate().await.unwrap();
        let llm = Arc::new(dnd_ai::mock::MockLlmProvider::new(Vec::new()));
        let coordinator = Arc::new(dnd_engine::coordinator::TurnCoordinator::new(
            storage.clone(),
            llm.clone(),
            "mock".into(),
            dnd_domain::scenario::starter_oneshot_ashen_dawn(),
        ));
        let (_, window) = coordinator
            .start_oneshot(
                -1001,
                None,
                dnd_domain::model::UserId(1),
                dnd_domain::window::WindowPreset::Fast2h,
                1_000,
            )
            .await
            .unwrap();
        let metrics = Arc::new(Metrics::new("0.17.1", "sqlite"));
        let ctx = BotContext::new(coordinator, metrics.clone())
            .with_live_illustrated_chats(vec![-1001])
            .with_image_generator(llm.clone(), "fixture-image".into());
        ctx.tasks.cancel();
        let (bot, _rx, server) = spawn_tg_stub().await;
        let rt = CoverRuntime {
            storage: storage.clone(),
            metrics,
            illustrations: ctx.illustrations.clone(),
            bot_id: 123,
            cancel: ctx.tasks.cancel_token(),
        };
        run_live_cover(
            rt,
            bot,
            ChatId(-1001),
            MessageId(42),
            "<b>Сцена</b>".into(),
            InlineKeyboardMarkup::default(),
            "Кампания".into(),
            "Текст.".into(),
            false,
            MAX_CAMPAIGN_ILLUSTRATIONS,
            None,
            window.clone(),
            "window:cancelled".into(),
            None,
        )
        .await;
        assert_eq!(llm.recorded_image_requests().len(), 0);
        assert_eq!(
            storage
                .count_campaign_illustrations(&window.campaign_id)
                .await
                .unwrap(),
            0
        );
        server.abort();
    }
}
