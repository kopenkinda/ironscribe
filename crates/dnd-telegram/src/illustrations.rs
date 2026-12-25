//! Reviewed local illustrations for compact opening and scene-entry posts.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use dnd_domain::window::WindowStatus;
use dnd_engine::WindowResolution;
use teloxide::prelude::*;
use teloxide::types::{
    FileId, InlineKeyboardMarkup, InputFile, InputMedia, InputMediaPhoto, ParseMode,
};
use teloxide::{ApiError, RequestError};

use crate::bot::BotContext;
use crate::short_post::RenderedShortPost;
use crate::{TgBot, observe_tg};

const COVER_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_CAMPAIGN_ILLUSTRATIONS: u32 = 4;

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

#[derive(Default)]
pub(crate) struct IllustrationCatalog {
    pub(crate) chats: HashSet<i64>,
    // Telegram scopes a file_id to one bot. The asset version is fixed for this process.
    files: Mutex<HashMap<(u64, Cover), FileId>>,
}

impl IllustrationCatalog {
    async fn apply<F, Fut>(&self, bot: u64, cover: Cover, mut edit: F) -> CoverOutcome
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
        match tokio::time::timeout(COVER_TIMEOUT, attempt).await {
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

/// Effective illustration setting for a chat: explicit DB override applies to
/// both groups and private chats; `None` falls back to the legacy
/// `ILLUSTRATED_CHAT_IDS` allowlist in groups only. A storage error fails
/// closed so an explicit `off` is never bypassed.
pub(crate) async fn chat_illustrations_enabled(
    ctx: &BotContext,
    chat_id: i64,
    is_private: bool,
) -> bool {
    match ctx.coordinator.storage.get_chat_settings(chat_id).await {
        Ok(settings) => match settings.illustrations_enabled {
            Some(enabled) => enabled,
            None => !is_private && ctx.illustrations.chats.contains(&chat_id),
        },
        Err(err) => {
            tracing::warn!(error = %err, chat_id, "failed to load chat illustration setting");
            false
        }
    }
}

pub(crate) async fn decorate_opening(
    ctx: &BotContext,
    bot: &TgBot,
    sent: &Message,
    post: &RenderedShortPost,
    keyboard: InlineKeyboardMarkup,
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
    decorate_for_window(
        ctx,
        bot,
        sent,
        caption,
        keyboard,
        Cover::for_opening(public_intro),
        window,
        &slot_key,
        None,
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
    let Some((cover, is_milestone)) = scene_entry_cover(resolution) else {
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
    if !chat_illustrations_enabled(ctx, sent.chat.id.0, sent.chat.is_private()).await {
        return;
    }
    let slot_key = format!("window:{}", next.id.0);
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
    let Ok(active) = ctx
        .coordinator
        .storage
        .get_open_window(&window.campaign_id)
        .await
    else {
        tracing::warn!(outcome = "storage_error", "window cover lookup failed");
        return;
    };
    if !active
        .as_ref()
        .is_some_and(|a| a.id == window.id && a.status == WindowStatus::Open)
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
    let outcome = decorate(ctx, bot, sent, caption, keyboard, cover).await;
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
    let Ok(active) = ctx
        .coordinator
        .storage
        .get_open_window(&window.campaign_id)
        .await
    else {
        tracing::warn!(outcome = "storage_error", "window cover recheck failed");
        return;
    };
    let still_open = active
        .as_ref()
        .is_some_and(|a| a.id == window.id && a.status == WindowStatus::Open);
    if still_open {
        return;
    }
    let closed_kb = if let Some(rec_id) = turn_record_id {
        InlineKeyboardMarkup::new(vec![vec![crate::short_post::details_button(rec_id)]])
    } else {
        InlineKeyboardMarkup::default()
    };
    let cleared = observe_tg(
        &ctx.metrics,
        "editMessageReplyMarkup",
        bot.edit_message_reply_markup(sent.chat.id, sent.id)
            .reply_markup(closed_kb)
            .send(),
    )
    .await;
    if cleared.is_err() {
        tracing::warn!(
            outcome = "clear_markup_failed",
            "failed to update closed scene cover buttons"
        );
    }
}

async fn decorate(
    ctx: &BotContext,
    bot: &TgBot,
    sent: &Message,
    caption: &str,
    keyboard: InlineKeyboardMarkup,
    cover: Cover,
) -> Option<CoverOutcome> {
    let bot_id = ctx.bot_id()?;
    let outcome = ctx
        .illustrations
        .apply(bot_id.0, cover, |file| {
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
    if outcome != CoverOutcome::Applied {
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
            catalog.apply(bot, Cover::HarborTavern, &mut edit).await;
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
        catalog.apply(1, Cover::HarborTavern, &mut edit).await;
        catalog.apply(1, Cover::HarborTavern, &mut edit).await;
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
}
