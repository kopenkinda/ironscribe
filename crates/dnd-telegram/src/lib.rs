//! Telegram adapter: teloxide handlers, callback token registry,
//! HTML escaping/chunking, deadline sweeper, and Bot API 10.5 styling via `tg-raw`.

pub mod bot;
pub mod cleanup;
pub(crate) mod delivery;
mod illustrations;
pub mod private_delivery;
pub mod releases;
pub(crate) mod render;
pub mod scene_controls;
pub mod short_post;
pub mod target;
pub mod v012;

use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use dnd_telemetry::Metrics;
use serde_json::Value;
use teloxide::adaptors::Throttle;
use teloxide::adaptors::throttle::Limits;
use teloxide::prelude::RequesterExt as _;
use teloxide::{Bot, RequestError, requests::ResponseResult};
use tg_raw::{ButtonAppearance, ButtonPolicy, ButtonStyle, RawObserver, StyledBot, TgRaw};

/// Primary Telegram bot type: `teloxide` rate-limiting `Throttle` wrapping
/// `tg-raw::StyledBot` for Bot API 10.5 styled and disabled inline buttons.
pub type TgBot = Throttle<StyledBot>;

/// Active (non-paused) party size for telemetry across all stages.
#[must_use]
pub(crate) fn active_party_size(
    window: &dnd_domain::window::ActionWindow,
) -> dnd_telemetry::PartySizeLabel {
    let active = window
        .slots
        .values()
        .filter(|s| !matches!(s, dnd_domain::window::PlayerSlotState::Paused { .. }))
        .count();
    dnd_telemetry::PartySizeLabel::from_count(active.max(1))
}

/// Callback data prefixes used by [`IronscribeButtonPolicy`] to assign Bot API 10.5 styles.
pub const CB_PREFIX_ROLL: &str = "r:";
pub const CB_PREFIX_SAFE: &str = "sf:";
pub const CB_PREFIX_JOIN: &str = "jc:";
pub const CB_PREFIX_VOTE: &str = "v:";
pub const CB_PREFIX_RESTART_OK: &str = "ro:";
pub const CB_PREFIX_RESTART_CANCEL: &str = "rc:";
pub const CB_PREFIX_ABILITY: &str = "ab:";
pub const CB_PREFIX_AID: &str = "aid:";
pub const CB_PREFIX_REVIVE: &str = "rev:";
pub const CB_PREFIX_REST: &str = "rst:";
pub const CB_PREFIX_PERK: &str = "prk:";
pub const CB_PREFIX_SECRET: &str = "sec:";
pub const CB_PREFIX_SHARE_HERO: &str = "sh:";
pub const CB_PREFIX_FORMAT: &str = "fmt:";
pub const CB_PREFIX_TONE: &str = "tone:";
pub const CB_PREFIX_INSPIRATION: &str = "ins:";
pub const CB_PREFIX_PAY: &str = "pay:";
pub const CB_PREFIX_DETAILS: &str = "dt:";
pub const CB_PREFIX_DETAILS_PAGE: &str = "dp:";
pub const CB_PREFIX_SCENE_ACT: &str = "sa:";
pub const CB_PREFIX_SCENE_FREE: &str = "sfm:";
pub const CB_PREFIX_SCENE_MORE: &str = "sm:";
pub const CB_PREFIX_SCENE_PLAN: &str = "sp:";
pub const CB_PREFIX_SCENE_BACK: &str = "sb:";
pub const CB_PREFIX_SLOT_EDIT: &str = "se:";
pub const CB_PREFIX_SLOT_CANCEL: &str = "sx:";
pub const CB_NOOP_DISABLED: &str = "noop";

/// Maps Ironscribe inline button `callback_data` prefixes to Bot API 10.5 styles/disabled state.
#[derive(Debug, Default)]
pub struct IronscribeButtonPolicy;

impl ButtonPolicy for IronscribeButtonPolicy {
    fn button_appearance(&self, button: &Value, _is_group: bool) -> ButtonAppearance {
        let Some(data) = button.get("callback_data").and_then(Value::as_str) else {
            return ButtonAppearance::default();
        };
        if data == CB_NOOP_DISABLED {
            return ButtonAppearance {
                style: None,
                icon_custom_emoji_id: None,
                disabled: true,
            };
        }
        let style = if data.starts_with(CB_PREFIX_ROLL)
            || data.starts_with(CB_PREFIX_VOTE)
            || data.starts_with(CB_PREFIX_ABILITY)
            || data.starts_with(CB_PREFIX_REST)
            || data.starts_with(CB_PREFIX_SECRET)
            || data.starts_with(CB_PREFIX_FORMAT)
            || data.starts_with(CB_PREFIX_INSPIRATION)
            || data.starts_with(CB_PREFIX_PAY)
            || data.starts_with(CB_PREFIX_SCENE_ACT)
        {
            Some(ButtonStyle::Primary)
        } else if data.starts_with(CB_PREFIX_SAFE)
            || data.starts_with(CB_PREFIX_JOIN)
            || data.starts_with(CB_PREFIX_AID)
            || data.starts_with(CB_PREFIX_REVIVE)
            || data.starts_with(CB_PREFIX_PERK)
            || data.starts_with(CB_PREFIX_SHARE_HERO)
            || data.starts_with(CB_PREFIX_SCENE_FREE)
        {
            Some(ButtonStyle::Success)
        } else if data.starts_with(CB_PREFIX_RESTART_OK) || data.starts_with(CB_PREFIX_SLOT_CANCEL)
        {
            Some(ButtonStyle::Danger)
        } else {
            // CB_PREFIX_TONE ("tone:") и прочие: нейтральный стиль по умолчанию.
            // Выбранный тон отмечается префиксом "✓ " в тексте кнопки.
            None
        };
        ButtonAppearance {
            style,
            icon_custom_emoji_id: None,
            disabled: false,
        }
    }
}

struct MetricsRawObserver {
    metrics: Arc<Metrics>,
}

impl RawObserver for MetricsRawObserver {
    fn on_error(&self, method: &str, err: &RequestError) {
        let is_429 = matches!(err, RequestError::RetryAfter(_));
        let static_method = match method {
            "sendMessage" => "sendMessage",
            "editMessageText" => "editMessageText",
            "editMessageReplyMarkup" => "editMessageReplyMarkup",
            "deleteMessage" => "deleteMessage",
            "deleteMessages" => "deleteMessages",
            "setMessageReaction" => "setMessageReaction",
            "sendEphemeralMessage" => "sendEphemeralMessage",
            "editEphemeralMessageText" => "editEphemeralMessageText",
            "editEphemeralMessageCaption" => "editEphemeralMessageCaption",
            "editEphemeralMessageReplyMarkup" => "editEphemeralMessageReplyMarkup",
            "deleteEphemeralMessage" => "deleteEphemeralMessage",
            "setChatMemberTag" => "setChatMemberTag",
            "getChatMember" => "getChatMember",
            "setMyCommands" => "setMyCommands",
            "getMe" => "getMe",
            "setMySettings" => "setMySettings",
            "answerGuestQuery" => "answerGuestQuery",
            "sendPoll" => "sendPoll",
            "sendRichMessage" => "sendRichMessage",
            _ => "raw_other",
        };
        self.metrics
            .record_tg_api(static_method, false, 0.0, is_429);
    }
}

/// Observe any outgoing Telegram Bot API call, recording latency, outcome, and 429 rate limits.
pub async fn observe_tg<T>(
    metrics: &Metrics,
    method: &'static str,
    fut: impl Future<Output = ResponseResult<T>>,
) -> ResponseResult<T> {
    use tracing::Instrument as _;
    let span = tracing::info_span!("tg.api", method = method);
    let t0 = Instant::now();
    let res = fut.instrument(span).await;
    let elapsed = t0.elapsed().as_secs_f64();
    let is_429 = matches!(&res, Err(RequestError::RetryAfter(_)));
    metrics.record_tg_api(method, res.is_ok(), elapsed, is_429);
    res
}

/// Build the throttled, styled `TgBot` sharing one `reqwest::Client` between `teloxide::Bot` and `TgRaw`.
///
/// Must be called inside a Tokio runtime (spawns `teloxide::adaptors::Throttle` worker).
#[must_use]
pub fn build_styled_bot(
    bot_token: String,
    http_client: reqwest::Client,
    metrics: Arc<Metrics>,
) -> TgBot {
    let raw = TgRaw::new(
        http_client.clone(),
        "https://api.telegram.org",
        bot_token.clone(),
        Arc::new(MetricsRawObserver { metrics }),
    );
    let inner = Bot::with_client(bot_token, http_client);
    StyledBot::new(inner, raw, Arc::new(IronscribeButtonPolicy)).throttle(Limits::default())
}
