//! v0.12.0 Telegram adapter helpers:
//! - Bot API 10.5 ephemeral `/hero` & private DM secrets (strict non-leak DM deep-link fallback)
//! - Bot API 10.5 `setMyCommands` with `is_ephemeral: true` fallback
//! - Opt-in Bot API 9.5+/10.5 role tags (`/tags on|off` + restore original tag on finish)
//! - Interactive keyboards: class abilities, Aid/Revive, `/rest`, level-up perks, adventure format
//! - Disabled-by-default Telegram Stars (`XTR`) payments (`sendInvoice`, `pre_checkout_query`,
//!   idempotent `successful_payment`, `/paysupport`, `/terms`, `/refund`) and private-DM `/byok`.

use std::fmt::Write as _;
use std::sync::Arc;

use dnd_ai::crypto::KeyCipher;
use dnd_ai::openai::validate_base_url;
use dnd_domain::model::{CampaignMode, CampaignTone, CharacterSheet, PartySecret, UserId};
use dnd_rules::combat::{class_abilities_for, level_up_perks};
use dnd_storage::{ChatByokRecord, ChatMemberTagRecord, StarPaymentRecord, Storage};
use dnd_telemetry::Metrics;
use secrecy::SecretString;
use teloxide::payloads::{AnswerPreCheckoutQuerySetters as _, SendInvoiceSetters as _};
use teloxide::prelude::*;
use teloxide::types::{
    BotCommand, BotCommandScope, ChatId, InlineKeyboardButton, InlineKeyboardMarkup, LabeledPrice,
    MessageId, ParseMode, PreCheckoutQuery, TelegramTransactionId,
};
use tg_raw::{
    BotApi10Ext as _, BotCommandExt, EphemeralMessageParameters, SendEphemeralMessageSetters as _,
    SetChatMemberTagSetters as _, SetMyCommandsExtSetters as _,
};

use crate::private_delivery::{
    PrivateHtml, PublicFallbackHtml, send_ephemeral_with_public_fallback,
};
use crate::target::{ChatTarget, send_plain, send_text_html};
use crate::{
    CB_PREFIX_ABILITY, CB_PREFIX_AID, CB_PREFIX_FORMAT, CB_PREFIX_PAY, CB_PREFIX_PERK,
    CB_PREFIX_REST, CB_PREFIX_REVIVE, CB_PREFIX_SECRET, CB_PREFIX_SHARE_HERO, CB_PREFIX_TONE,
    TgBot, observe_tg,
};

/// Monetization & BYOK feature flags (ALL fail-closed / disabled by default).
#[derive(Clone, Default)]
pub struct MonetizationConfig {
    pub stars_payments_enabled: bool,
    pub byok_enabled: bool,
    pub byok_cipher: Option<Arc<KeyCipher>>,
    pub free_weekly_generated_oneshots: u32,
    pub global_daily_budget_usd_micros: i64,
    pub admin_owner_chat_id: Option<i64>,
}

/// Telegram Stars (`XTR`) product catalog entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StarsProduct {
    pub id: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub price_label: &'static str,
    pub amount_xtr: u32,
}

pub const STARS_CATALOG: &[StarsProduct] = &[
    StarsProduct {
        id: "tip_50",
        title: "Угостить мастера (50 ★)",
        description: "Добровольная поддержка работы ИИ-ведущего Ironscribe.",
        price_label: "Поддержка мастера",
        amount_xtr: 50,
    },
    StarsProduct {
        id: "tip_100",
        title: "Угостить мастера (100 ★)",
        description: "Добровольная поддержка работы ИИ-ведущего Ironscribe.",
        price_label: "Поддержка мастера",
        amount_xtr: 100,
    },
    StarsProduct {
        id: "tip_250",
        title: "Угостить мастера (250 ★)",
        description: "Щедрая поддержка работы ИИ-ведущего Ironscribe.",
        price_label: "Поддержка мастера",
        amount_xtr: 250,
    },
    StarsProduct {
        id: "evening_1",
        title: "Вечер: 2 акта",
        description: "1 кредит на приключение формата «Вечер» (2 акта, прокачка до 2 ур.).",
        price_label: "1 Вечер",
        amount_xtr: 25,
    },
    StarsProduct {
        id: "evening_5",
        title: "Пакет: 5 Вечеров",
        description: "5 кредитов на приключения формата «Вечер» для этого чата.",
        price_label: "5 Вечеров",
        amount_xtr: 100,
    },
    StarsProduct {
        id: "saga_1",
        title: "Сага: 3 акта",
        description: "1 кредит на большую Сагу (3 акта, боссы, прокачка до 3 ур.).",
        price_label: "1 Сага",
        amount_xtr: 75,
    },
];

#[must_use]
pub fn find_stars_product(id: &str) -> Option<StarsProduct> {
    STARS_CATALOG.iter().copied().find(|p| p.id == id)
}

pub const PAYSUPPORT_TEXT: &str = concat!(
    "<b>Поддержка по оплате Telegram Stars</b>\n\n",
    "Если звезды списались, но кредит на приключение не появился, или произошел сбой: ",
    "пришлите идентификатор платежа (charge_id) администратору бота или откройте issue в репозитории проекта.\n",
    "Кредиты и добровольные чаевые возвращаются при технических ошибках на стороне бота через refundStarPayment.",
);

pub const TERMS_TEXT: &str = concat!(
    "<b>Условия использования Ironscribe</b>\n\n",
    "1. Бесплатный стартовый ваншот доступен всегда без оплаты.\n",
    "2. Telegram Stars (XTR) используются только для добровольной поддержки и опциональных длинных форматов.\n",
    "3. Ключи /byok шифруются алгоритмом XChaCha20-Poly1305 и никогда не пишутся в логи.\n",
    "4. Вы всегда можете выгрузить историю партии командой /export.",
);

/// Build a v0.12 Russian hero card with Level, Perks, Spell Slots (`●●○`), Class Abilities, and Inspiration.
#[must_use]
pub fn render_v012_hero_extra(sheet: &CharacterSheet) -> String {
    let mut out = String::new();
    if sheet.level > 1 || !sheet.perks.is_empty() {
        let _ = writeln!(out, "Уровень: <b>{}</b>", sheet.level);
    }
    if sheet.inspiration {
        out.push_str("Вдохновение: <b>⭐ есть</b> (можно потратить на преимущество)\n");
    }
    if !sheet.spell_slots.is_empty() {
        out.push_str("Ячейки заклинаний: ");
        let parts: Vec<String> = sheet
            .spell_slots
            .iter()
            .map(|t| {
                let clamped_used = t.used.min(t.total);
                let avail = usize::from(t.total.saturating_sub(clamped_used));
                let spent = usize::from(clamped_used);
                format!(
                    "{} круг {}{}",
                    t.level,
                    "●".repeat(avail),
                    "○".repeat(spent)
                )
            })
            .collect();
        out.push_str(&parts.join(", "));
        out.push('\n');
    }
    let arch = sheet.archetype.as_deref().unwrap_or("fighter");
    let abilities = class_abilities_for(arch);
    if !abilities.is_empty() {
        out.push_str("Способности: ");
        let parts: Vec<String> = abilities
            .iter()
            .map(|def| {
                if def.max_uses == 0 {
                    format!("{} (ячейка)", def.name_ru)
                } else {
                    let max_uses = dnd_engine::v012::effective_max_uses(sheet, def);
                    let rem = sheet
                        .class_ability_uses
                        .get(def.id)
                        .copied()
                        .unwrap_or(max_uses);
                    format!("{} ({}/{})", def.name_ru, rem, max_uses)
                }
            })
            .collect();
        out.push_str(&parts.join(", "));
        out.push('\n');
    }
    out
}

/// Build inline buttons for `/hero`: class abilities (`ab:`) + «Показать отряду» (`sh:`).
#[must_use]
pub fn hero_card_keyboard(sheet: &CharacterSheet, is_group: bool) -> InlineKeyboardMarkup {
    let arch = sheet.archetype.as_deref().unwrap_or("fighter");
    let mut rows = Vec::new();
    let mut ab_row = Vec::new();
    for def in class_abilities_for(arch) {
        ab_row.push(InlineKeyboardButton::callback(
            def.name_ru,
            format!("{CB_PREFIX_ABILITY}{}", def.id),
        ));
    }
    if !ab_row.is_empty() {
        rows.push(ab_row);
    }
    if is_group {
        rows.push(vec![InlineKeyboardButton::callback(
            "Показать отряду",
            format!("{CB_PREFIX_SHARE_HERO}{}", sheet.owner.0),
        )]);
    }
    InlineKeyboardMarkup::new(rows)
}

/// Truncate a string cleanly to at most `max_bytes` UTF-8 bytes without splitting a char.
#[must_use]
pub fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Telegram hard limit for `callback_data`.
const CALLBACK_DATA_MAX_BYTES: usize = 64;

const ALL_TONES: [CampaignTone; 3] = [
    CampaignTone::Classic,
    CampaignTone::Grim,
    CampaignTone::Brutal,
];

/// Build `head[:theme]` so the WHOLE string is at most 64 UTF-8 bytes (theme cut on a char boundary).
fn callback_with_theme(head: &str, theme: &str) -> String {
    let theme = theme.trim();
    let room = CALLBACK_DATA_MAX_BYTES.saturating_sub(head.len() + 1);
    let short = truncate_utf8_bytes(theme, room).trim_end();
    if short.is_empty() {
        head.to_owned()
    } else {
        format!("{head}:{short}")
    }
}

fn tone_from_code(code: &str) -> Option<CampaignTone> {
    if code.len() == 1 {
        CampaignTone::from_code(code)
    } else {
        None
    }
}

/// Build the adventure format selector (Classic tone preselected).
#[must_use]
pub fn adventure_format_keyboard(theme: &str) -> InlineKeyboardMarkup {
    adventure_format_keyboard_with_tone(theme, CampaignTone::Classic)
}

/// Build the 2-row picker: tone row (`tone:<c|g|b>[:theme]`) and format row
/// (`fmt:<1|2|3>:<c|g|b>[:theme]`). Every `callback_data` is at most 64 bytes.
#[must_use]
pub fn adventure_format_keyboard_with_tone(
    theme: &str,
    selected_tone: CampaignTone,
) -> InlineKeyboardMarkup {
    let tone_row: Vec<InlineKeyboardButton> = ALL_TONES
        .iter()
        .map(|&tone| {
            let label = if tone == selected_tone {
                format!("✓ {}", tone.label_ru())
            } else {
                tone.label_ru().to_owned()
            };
            InlineKeyboardButton::callback(
                label,
                callback_with_theme(&format!("{CB_PREFIX_TONE}{}", tone.code()), theme),
            )
        })
        .collect();
    let code = selected_tone.code();
    let fmt_button = |label: &str, n: u8| {
        InlineKeyboardButton::callback(
            label.to_owned(),
            callback_with_theme(&format!("{CB_PREFIX_FORMAT}{n}:{code}"), theme),
        )
    };
    let mut rows = vec![
        tone_row,
        vec![
            fmt_button("Вылазка · 1 акт", 1),
            fmt_button("Вечер · 2 акта", 2),
            fmt_button("Сага · 3 акта", 3),
        ],
    ];
    if theme.trim().is_empty() {
        rows.push(vec![InlineKeyboardButton::callback(
            "⚡ Готовый ваншот (без ожидания)",
            format!("{CB_PREFIX_FORMAT}0:{code}"),
        )]);
    }
    InlineKeyboardMarkup::new(rows)
}

/// Format choice decoded from `fmt:` callback data (`0` = instant bundled starter).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatChoice {
    Starter,
    Generated(CampaignMode),
}

/// Parse `fmt:` callback data into [`FormatChoice`], tone, and optional theme.
#[must_use]
pub fn parse_format_callback_choice(fmt_arg: &str) -> (FormatChoice, CampaignTone, Option<&str>) {
    let (code, rest) = fmt_arg
        .split_once(':')
        .map_or((fmt_arg, None), |(c, r)| (c, Some(r)));
    let choice = match code {
        "0" => FormatChoice::Starter,
        "2" => FormatChoice::Generated(CampaignMode::Evening),
        "3" => FormatChoice::Generated(CampaignMode::Saga),
        _ => FormatChoice::Generated(CampaignMode::Oneshot),
    };
    let Some(rest) = rest else {
        return (choice, CampaignTone::Classic, None);
    };
    let (head, tail) = rest
        .split_once(':')
        .map_or((rest, None), |(h, t)| (h, Some(t)));
    match tone_from_code(head) {
        Some(tone) => (choice, tone, tail.filter(|t| !t.is_empty())),
        None => (
            choice,
            CampaignTone::Classic,
            (!rest.is_empty()).then_some(rest),
        ),
    }
}

/// Parse the payload after `fmt:`: `<n>`, `<n>:<theme>` (legacy, Classic) or `<n>:<c|g|b>[:<theme>]`.
#[must_use]
pub fn parse_format_callback(fmt_arg: &str) -> (CampaignMode, CampaignTone, Option<&str>) {
    let (code, rest) = fmt_arg
        .split_once(':')
        .map_or((fmt_arg, None), |(c, r)| (c, Some(r)));
    let mode = match code {
        "2" => CampaignMode::Evening,
        "3" => CampaignMode::Saga,
        _ => CampaignMode::Oneshot,
    };
    let Some(rest) = rest else {
        return (mode, CampaignTone::Classic, None);
    };
    let (head, tail) = rest
        .split_once(':')
        .map_or((rest, None), |(h, t)| (h, Some(t)));
    match tone_from_code(head) {
        Some(tone) => (mode, tone, tail.filter(|t| !t.is_empty())),
        None => (
            mode,
            CampaignTone::Classic,
            (!rest.is_empty()).then_some(rest),
        ),
    }
}

/// Parse the payload after `tone:`: `<c|g|b>` or `<c|g|b>:<theme>`.
#[must_use]
pub fn parse_tone_callback(tone_arg: &str) -> (CampaignTone, Option<&str>) {
    let (code, theme) = tone_arg
        .split_once(':')
        .map_or((tone_arg, None), |(c, t)| (c, Some(t)));
    let tone = tone_from_code(code).unwrap_or(CampaignTone::Classic);
    (tone, theme.filter(|t| !t.is_empty()))
}

/// HTML text of the `/new_oneshot` picker (formats + consequence tones).
#[must_use]
pub const fn format_picker_text() -> &'static str {
    concat!(
        "<b>Выберите формат приключения:</b>\n",
        "• <b>Вылазка</b>: 1 акт, быстрая игра на час.\n",
        "• <b>Вечер</b>: 2 акта, прокачка до 2 уровня.\n",
        "• <b>Сага</b>: 3 акта, боссы и прокачка до 3 уровня.\n\n",
        "<b>Тон последствий:</b>\n",
        "• <b>Классика</b>: привычный героический тон, финал чаще светлый.\n",
        "• <b>Мрачный</b>: победы стоят дороже, финал может быть горьким.\n",
        "• <b>Без пощады</b>: провалы бьют всерьез, возможна гибель отряда.\n\n",
        "<i>Сразу с темой и тоном: /new_oneshot мрачный детектив на дирижабле\n",
        "Готовый стартовый ваншот без генерации: /new_oneshot старт</i>",
    )
}

/// Build `/rest` short vs long rest keyboard.
#[must_use]
pub fn rest_keyboard() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![
        InlineKeyboardButton::callback("☕ Короткий привал", format!("{CB_PREFIX_REST}short")),
        InlineKeyboardButton::callback("⛺ Долгий (+1 к угрозе)", format!("{CB_PREFIX_REST}long")),
    ]])
}

/// Build level-up perk choice keyboard for a hero.
#[must_use]
pub fn level_perk_keyboard(sheet: &CharacterSheet) -> InlineKeyboardMarkup {
    let arch = sheet.archetype.as_deref().unwrap_or("fighter");
    let target_level = (sheet.level + 1).min(3);
    let rows: Vec<Vec<InlineKeyboardButton>> = level_up_perks(arch, target_level)
        .into_iter()
        .map(|p| {
            vec![InlineKeyboardButton::callback(
                p.name_ru,
                format!("{CB_PREFIX_PERK}{}:{}", sheet.owner.0, p.id),
            )]
        })
        .collect();
    InlineKeyboardMarkup::new(rows)
}

/// Build Aid/Revive buttons for party interaction under scene/resolution cards.
#[must_use]
pub fn party_support_keyboard(chars: &[CharacterSheet]) -> Option<InlineKeyboardMarkup> {
    let mut rows = Vec::new();
    for ch in chars {
        if ch.is_unconscious() {
            rows.push(vec![InlineKeyboardButton::callback(
                format!("❤️ Поднять {}", ch.name),
                format!("{CB_PREFIX_REVIVE}{}", ch.owner.0),
            )]);
        }
    }
    if chars.len() >= 2 && rows.is_empty() {
        let aid_row: Vec<InlineKeyboardButton> = chars
            .iter()
            .take(3)
            .map(|ch| {
                InlineKeyboardButton::callback(
                    format!("🤝 Помочь {}", ch.name),
                    format!("{CB_PREFIX_AID}{}", ch.owner.0),
                )
            })
            .collect();
        if !aid_row.is_empty() {
            rows.push(aid_row);
        }
    }
    (!rows.is_empty()).then_some(InlineKeyboardMarkup::new(rows))
}

/// Build `/donate` Stars keyboard when `STARS_PAYMENTS_ENABLED=true`.
#[must_use]
pub fn stars_donate_keyboard() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![
            InlineKeyboardButton::callback("50 ★", format!("{CB_PREFIX_PAY}tip_50")),
            InlineKeyboardButton::callback("100 ★", format!("{CB_PREFIX_PAY}tip_100")),
            InlineKeyboardButton::callback("250 ★", format!("{CB_PREFIX_PAY}tip_250")),
        ],
        vec![
            InlineKeyboardButton::callback("Вечер (25 ★)", format!("{CB_PREFIX_PAY}evening_1")),
            InlineKeyboardButton::callback(
                "5 Вечеров (100 ★)",
                format!("{CB_PREFIX_PAY}evening_5"),
            ),
        ],
        vec![InlineKeyboardButton::callback(
            "Сага (75 ★)",
            format!("{CB_PREFIX_PAY}saga_1"),
        )],
    ])
}

/// Send an ephemeral Bot API 10.5 `/hero` card in a group; falls back to an approved public sheet card.
pub async fn send_ephemeral_hero(
    bot: &TgBot,
    metrics: &Metrics,
    target: ChatTarget,
    receiver_uid: u64,
    private_html: &PrivateHtml,
    public_fallback: &PublicFallbackHtml,
    kb: InlineKeyboardMarkup,
) -> Option<MessageId> {
    send_ephemeral_with_public_fallback(
        bot,
        metrics,
        target,
        receiver_uid,
        private_html,
        public_fallback,
        kb.clone(),
        kb,
    )
    .await
}

const EPHEMERAL_COMMAND_NAMES: &[&str] = &["hero", "status", "rules"];

/// Register Bot API 10.5 commands with `is_ephemeral: true` on `/hero`, `/status`, `/rules`,
/// using `tg-raw`'s `send_with_ephemeral_fallback` (retries without `is_ephemeral` ONLY on API 400).
pub async fn register_commands_ephemeral_fallback(
    bot: &TgBot,
    metrics: &Metrics,
    scope: BotCommandScope,
    cmds: Vec<BotCommand>,
) {
    let ext_cmds: Vec<BotCommandExt> = cmds
        .iter()
        .map(|c| {
            let name = c.command.trim_start_matches('/');
            BotCommandExt::new(name, c.description.clone())
                .ephemeral(EPHEMERAL_COMMAND_NAMES.contains(&name))
        })
        .collect();
    let t0 = std::time::Instant::now();
    let res = bot
        .set_my_commands_ext(ext_cmds)
        .scope(scope)
        .unobserved()
        .send_with_ephemeral_fallback()
        .await;
    let elapsed = t0.elapsed().as_secs_f64();
    match res {
        Ok(_) => {
            metrics.record_tg_api("setMyCommands", true, elapsed, false);
        }
        Err(err) => {
            let is_429 = matches!(err.request_error, teloxide::RequestError::RetryAfter(_));
            metrics.record_tg_api("setMyCommands", false, elapsed, is_429);
            tracing::warn!(error = %err.request_error, "set_my_commands_ext failed");
        }
    }
}

/// Post teaser buttons for personal DM secrets delivered during a turn.
/// Security invariant: NEVER includes `secret.body` in the group message.
pub async fn send_secret_teasers(
    bot: &TgBot,
    metrics: &Metrics,
    target: ChatTarget,
    stubs: &[dnd_engine::SecretStub],
) {
    for stub in stubs {
        let html = format!(
            "🔍 <b>{}</b> замечает кое-что личное.",
            crate::bot::escape_html(&stub.recipient_name),
        );
        let kb = InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
            "Прочитать тайно",
            format!("{CB_PREFIX_SECRET}{}", stub.id),
        )]]);
        let _ = send_text_html(bot, metrics, target, &html, Some(kb)).await;
    }
}

fn compact_secret(title: &str, body: &str) -> Option<String> {
    let html = format!(
        "🔒 <b>Личная тайна: {}</b>\n\n{}",
        crate::bot::escape_html(title),
        crate::bot::escape_html(body),
    );
    (html.encode_utf16().count() <= 3_800).then_some(html)
}

async fn secret_private_link(
    bot: &TgBot,
    q: &CallbackQuery,
    secret_id: &str,
    username: Option<&str>,
) {
    let text = username.map_or_else(
        || "Откройте личный чат с ботом, чтобы прочитать тайну.".to_owned(),
        |name| format!("Откройте в личке: https://t.me/{name}?start=secret_{secret_id}"),
    );
    let _ = bot
        .answer_callback_query(q.id.clone())
        .text(text)
        .show_alert(true)
        .send()
        .await;
}

/// Deliver a secret via Bot API 10.5 ephemeral callback reply, NEVER leaking it to the group.
/// If Telegram rejects ephemeral (e.g. old client), replies ONLY with a private DM deep link.
pub async fn deliver_secret_ephemeral_or_deeplink(
    bot: &TgBot,
    metrics: &Metrics,
    storage: &Arc<dyn Storage>,
    q: &CallbackQuery,
    secret_id: &str,
    bot_username: Option<&str>,
) {
    let caller = UserId(i64::try_from(q.from.id.0).unwrap_or(0));
    let secret: Option<PartySecret> = storage.get_party_secret(secret_id).await.ok().flatten();
    let Some(secret) = secret else {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Эта тайна больше не найдена.")
            .show_alert(true)
            .send()
            .await;
        return;
    };
    if secret.recipient_user_id != caller {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Эта тайна предназначена другому герою.")
            .show_alert(true)
            .send()
            .await;
        return;
    }
    let Some(chat_id) = q.message.as_ref().map(|m| m.chat().id) else {
        let _ = bot.answer_callback_query(q.id.clone()).send().await;
        return;
    };
    let Some(html) = compact_secret(&secret.title, &secret.body) else {
        secret_private_link(bot, q, secret_id, bot_username).await;
        return;
    };
    let params = EphemeralMessageParameters::for_callback_query(q.id.clone());
    let started = std::time::Instant::now();
    let res = bot
        .send_ephemeral_message(params, html)
        .chat_id(chat_id)
        .parse_mode(ParseMode::Html)
        .unobserved()
        .send()
        .await;
    let elapsed = started.elapsed().as_secs_f64();
    match res {
        Ok(sent) if sent.is_ephemeral() => {
            metrics.record_tg_api("sendEphemeralMessage", true, elapsed, false);
            return;
        }
        Ok(non_eph) => {
            // Defense-in-depth: if a server/proxy ignored ephemeral_message_parameters and returned
            // a real group message, delete it immediately!
            if non_eph.message_id.0 > 0
                && let Err(del_err) = observe_tg(
                    metrics,
                    "deleteMessage",
                    bot.delete_message(chat_id, non_eph.message_id).send(),
                )
                .await
            {
                tracing::warn!(error = %del_err, "failed to delete unexpected non-ephemeral secret message");
            }
            metrics.record_tg_api("sendEphemeralMessage", false, elapsed, false);
        }
        Err(err) => {
            let is_429 = matches!(err.request_error, teloxide::RequestError::RetryAfter(_));
            metrics.record_tg_api("sendEphemeralMessage", false, elapsed, is_429);
        }
    }
    // Strict non-leak fallback: DM deep link only, NEVER post body into group!
    secret_private_link(bot, q, secret_id, bot_username).await;
}

/// Sanitize a hero role tag for Telegram `setChatMemberTag` (max 16 chars, no emoji/control chars).
#[must_use]
pub fn sanitize_member_tag(archetype: Option<&str>, hero_name: &str) -> String {
    let class_ru = match archetype.unwrap_or("fighter") {
        "rogue" => "Плут",
        "cleric" => "Жрец",
        "wizard" => "Маг",
        _ => "Воин",
    };
    let clean_name: String = hero_name
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == ' ' || *c == '-')
        .collect();
    let candidate = format!("{class_ru} {}", clean_name.trim());
    candidate
        .chars()
        .take(16)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Apply an opt-in role tag if `/tags on` is active and bot has `can_manage_tags`.
#[allow(clippy::too_many_arguments)]
pub async fn maybe_apply_role_tag(
    bot: &TgBot,
    storage: &Arc<dyn Storage>,
    chat_id: i64,
    user_id: i64,
    bot_id: Option<teloxide::types::UserId>,
    archetype: Option<&str>,
    hero_name: &str,
    now_ms: u64,
) {
    if chat_id > 0 {
        return;
    }
    let Ok(settings) = storage.get_chat_settings(chat_id).await else {
        return;
    };
    if !settings.tags_enabled {
        return;
    }
    let Some(bid) = bot_id else {
        return;
    };
    let Ok(bot_member) = bot.get_chat_member_ext(ChatId(chat_id), bid).await else {
        return;
    };
    if !bot_member.can_manage_tags() {
        return;
    }
    let Ok(uid) = u64::try_from(user_id) else {
        return;
    };
    let tg_uid = teloxide::types::UserId(uid);
    let existing = storage
        .list_chat_member_tags(chat_id)
        .await
        .ok()
        .and_then(|rows| rows.into_iter().find(|r| r.user_id == user_id));
    let original_tag = if let Some(prev) = existing {
        prev.original_tag
    } else {
        bot.get_chat_member_ext(ChatId(chat_id), tg_uid)
            .await
            .ok()
            .and_then(|m| m.tag().map(str::to_owned))
    };
    let role_tag = sanitize_member_tag(archetype, hero_name);
    if bot
        .set_chat_member_tag(ChatId(chat_id), tg_uid)
        .tag(role_tag.clone())
        .send()
        .await
        .is_ok()
    {
        let _ = storage
            .upsert_chat_member_tag(&ChatMemberTagRecord {
                chat_id,
                user_id,
                original_tag,
                active_role_tag: Some(role_tag),
                updated_at_ms: now_ms,
            })
            .await;
    }
}

/// Restore every saved original member tag for `chat_id` (called on `/tags off` and campaign end).
pub async fn restore_all_member_tags(bot: &TgBot, storage: &Arc<dyn Storage>, chat_id: i64) {
    let Ok(rows) = storage.list_chat_member_tags(chat_id).await else {
        return;
    };
    for row in rows {
        if let Ok(uid) = u64::try_from(row.user_id) {
            let restore = row.original_tag.unwrap_or_default();
            let _ = bot
                .set_chat_member_tag(ChatId(chat_id), teloxide::types::UserId(uid))
                .tag(restore)
                .send()
                .await;
        }
        let _ = storage.delete_chat_member_tag(chat_id, row.user_id).await;
    }
}

/// Send a Telegram Stars (`XTR`) invoice for `product_id`.
pub async fn send_stars_invoice(
    bot: &TgBot,
    metrics: &Metrics,
    chat_id: ChatId,
    user_id: i64,
    product_id: &str,
) -> Result<(), String> {
    let product = find_stars_product(product_id).ok_or_else(|| "неизвестный пакет".to_owned())?;
    let payload = format!("v1:{product_id}:{}:{user_id}", chat_id.0);
    let prices = vec![LabeledPrice::new(product.price_label, product.amount_xtr)];
    observe_tg(
        metrics,
        "sendInvoice",
        bot.send_invoice(
            chat_id,
            product.title,
            product.description,
            payload,
            "XTR",
            prices,
        )
        .provider_token("")
        .send(),
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Parse Stars invoice payload `v1:<product_id>:<chat_id>:<user_id>`.
#[must_use]
pub fn parse_stars_payload(payload: &str) -> Option<(&str, i64, i64)> {
    let mut parts = payload.split(':');
    if parts.next()? != "v1" {
        return None;
    }
    let product_id = parts.next()?;
    let chat_id: i64 = parts.next()?.parse().ok()?;
    let user_id: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((product_id, chat_id, user_id))
}

/// Handle `pre_checkout_query` immediately (`<=10s` Telegram limit).
pub async fn handle_pre_checkout_query_impl(
    bot: TgBot,
    q: PreCheckoutQuery,
    stars_enabled: bool,
) -> ResponseResult<()> {
    let valid = stars_enabled
        && q.currency == "XTR"
        && parse_stars_payload(&q.invoice_payload).is_some_and(|(pid, _, _)| {
            find_stars_product(pid).is_some_and(|p| p.amount_xtr == q.total_amount)
        });
    if valid {
        let _ = bot.answer_pre_checkout_query(q.id, true).send().await;
    } else {
        let _ = bot
            .answer_pre_checkout_query(q.id, false)
            .error_message("Платеж не прошел проверку. Попробуйте еще раз.")
            .send()
            .await;
    }
    Ok(())
}

/// Handle `successful_payment` idempotently using `telegram_payment_charge_id` as PK.
#[allow(clippy::too_many_lines)]
pub async fn handle_successful_payment_impl(
    bot: &TgBot,
    metrics: &Metrics,
    storage: &Arc<dyn Storage>,
    msg: &Message,
    now_ms: u64,
) -> ResponseResult<()> {
    let Some(payment) = msg.successful_payment() else {
        return Ok(());
    };
    let Some((product_id, target_chat_id, payer_uid)) =
        parse_stars_payload(&payment.invoice_payload)
    else {
        tracing::error!(
            charge_id = %payment.telegram_payment_charge_id.0,
            payload = %payment.invoice_payload,
            "received successful_payment with unparseable payload"
        );
        let target = ChatTarget::from_message(msg);
        let _ = send_plain(
            bot,
            metrics,
            target,
            &format!(
                "Оплата получена, но возникла ошибка обработки (charge_id: {}). Обратитесь в /paysupport.",
                payment.telegram_payment_charge_id.0
            ),
        )
        .await;
        return Ok(());
    };
    if payment.currency != "XTR"
        || find_stars_product(product_id).is_none_or(|p| p.amount_xtr != payment.total_amount)
    {
        tracing::error!(
            charge_id = %payment.telegram_payment_charge_id.0,
            product_id,
            currency = %payment.currency,
            total = payment.total_amount,
            "rejected mismatched successful_payment"
        );
        let target = ChatTarget::from_message(msg);
        let _ = send_plain(
            bot,
            metrics,
            target,
            &format!(
                "Сумма или пакет оплаты не совпали с каталогом (charge_id: {}). Обратитесь в /paysupport для возврата.",
                payment.telegram_payment_charge_id.0
            ),
        )
        .await;
        return Ok(());
    }
    let charge_id = payment.telegram_payment_charge_id.0.clone();
    let rec = StarPaymentRecord {
        telegram_payment_charge_id: charge_id,
        user_id: msg
            .from
            .as_ref()
            .map_or(payer_uid, |u| i64::try_from(u.id.0).unwrap_or(payer_uid)),
        chat_id: target_chat_id,
        product_kind: product_id.to_owned(),
        amount_xtr: i32::try_from(payment.total_amount).unwrap_or(0),
        payload: payment.invoice_payload.clone(),
        refunded: false,
        created_at_ms: now_ms,
    };
    let target = ChatTarget::from_message(msg);
    match storage.record_star_payment_idempotent(&rec).await {
        Ok(true) => {
            let label = find_stars_product(product_id).map_or(product_id, |p| p.title);
            let body = if product_id.starts_with("tip_") {
                format!(
                    "Спасибо за поддержку «{}» ({} ★)! Это помогает оплачивать работу ИИ-мастера.",
                    crate::bot::escape_html(label),
                    payment.total_amount
                )
            } else {
                format!(
                    "Спасибо за оплату «{}» ({} ★)! Кредиты начислены.",
                    crate::bot::escape_html(label),
                    payment.total_amount
                )
            };
            let _ = send_text_html(bot, metrics, target, &body, None).await;
        }
        Ok(false) => {}
        Err(err) => {
            tracing::error!(
                error = %err,
                charge_id = %rec.telegram_payment_charge_id,
                "failed to persist star payment"
            );
            let _ = send_plain(
                bot,
                metrics,
                target,
                &format!(
                    "Платеж прошел в Telegram, но база временно недоступна (charge_id: {}). Напишите в /paysupport, чтобы мы проверили начисление.",
                    rec.telegram_payment_charge_id
                ),
            )
            .await;
        }
    }
    Ok(())
}

/// Admin-only `/refund <user_id> <charge_id>`.
pub async fn handle_refund_command(
    bot: &TgBot,
    metrics: &Metrics,
    storage: &Arc<dyn Storage>,
    target: ChatTarget,
    caller_chat_id: i64,
    admin_owner_chat_id: Option<i64>,
    raw_args: &str,
) -> ResponseResult<()> {
    if admin_owner_chat_id != Some(caller_chat_id) {
        let _ = send_plain(
            bot,
            metrics,
            target,
            "Команда /refund доступна только администратору бота.",
        )
        .await;
        return Ok(());
    }
    let mut parts = raw_args.split_whitespace();
    let (Some(uid_str), Some(charge_id)) = (parts.next(), parts.next()) else {
        let _ = send_plain(
            bot,
            metrics,
            target,
            "Формат: /refund <user_id> <charge_id>",
        )
        .await;
        return Ok(());
    };
    let Ok(uid) = uid_str.parse::<u64>() else {
        let _ = send_plain(bot, metrics, target, "Неверный user_id.").await;
        return Ok(());
    };
    match bot
        .refund_star_payment(
            teloxide::types::UserId(uid),
            TelegramTransactionId(charge_id.to_owned()),
        )
        .send()
        .await
    {
        Ok(_) => match storage.mark_star_payment_refunded(charge_id).await {
            Ok(()) => {
                let _ = send_plain(bot, metrics, target, "Возврат Telegram Stars выполнен.").await;
            }
            Err(err) => {
                tracing::error!(error = %err, charge_id, "refund succeeded in Telegram but DB update failed");
                let _ = send_plain(
                    bot,
                    metrics,
                    target,
                    &format!("Возврат в Telegram выполнен, но ошибка обновления БД: {err}"),
                )
                .await;
            }
        },
        Err(err) => {
            let _ = send_plain(bot, metrics, target, &format!("Ошибка возврата: {err}")).await;
        }
    }
    Ok(())
}

async fn handle_byok_clear(
    bot: &TgBot,
    metrics: &Metrics,
    storage: &Arc<dyn Storage>,
    target: ChatTarget,
    caller_uid: i64,
    parts: &[&str],
) -> ResponseResult<()> {
    let target_chat: i64 = if let Some(raw_cid) = parts.get(1) {
        let Ok(parsed) = raw_cid.parse::<i64>() else {
            let _ = send_plain(bot, metrics, target, "Неверный chat_id для /byok clear.").await;
            return Ok(());
        };
        parsed
    } else {
        caller_uid
    };
    if target_chat != caller_uid {
        let Ok(uid_u64) = u64::try_from(caller_uid) else {
            return Ok(());
        };
        let is_admin = bot
            .get_chat_member(ChatId(target_chat), teloxide::types::UserId(uid_u64))
            .send()
            .await
            .is_ok_and(|m| m.is_privileged());
        if !is_admin {
            let _ = send_plain(
                bot,
                metrics,
                target,
                "Очищать BYOK может только администратор чата.",
            )
            .await;
            return Ok(());
        }
    }
    let _ = storage.delete_chat_byok(target_chat).await;
    let _ = send_plain(bot, metrics, target, "BYOK-ключ удален.").await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_byok_set(
    bot: &TgBot,
    metrics: &Metrics,
    storage: &Arc<dyn Storage>,
    cipher: &KeyCipher,
    msg: &Message,
    target: ChatTarget,
    caller_uid: i64,
    parts: &[&str],
    now_ms: u64,
) -> ResponseResult<()> {
    let deleted = bot.delete_message(msg.chat.id, msg.id).send().await.is_ok();
    if parts.len() < 5 {
        let _ = send_plain(
            bot,
            metrics,
            target,
            "Формат: /byok set <chat_id> <https_base_url> <model_dm> <api_key>",
        )
        .await;
        return Ok(());
    }
    let Ok(target_chat) = parts[1].parse::<i64>() else {
        let _ = send_plain(bot, metrics, target, "Неверный chat_id.").await;
        return Ok(());
    };
    if target_chat != caller_uid {
        let Ok(uid_u64) = u64::try_from(caller_uid) else {
            return Ok(());
        };
        let is_admin = bot
            .get_chat_member(ChatId(target_chat), teloxide::types::UserId(uid_u64))
            .send()
            .await
            .is_ok_and(|m| m.is_privileged());
        if !is_admin {
            let _ = send_plain(
                bot,
                metrics,
                target,
                "Устанавливать BYOK может только администратор этого чата.",
            )
            .await;
            return Ok(());
        }
    }
    let base_url = parts[2];
    if validate_base_url(base_url, false).is_err() {
        let _ = send_plain(
            bot,
            metrics,
            target,
            "Недопустимый base_url (нужен публичный HTTPS без приватных IP).",
        )
        .await;
        return Ok(());
    }
    let model_dm = parts[3];
    let api_key = SecretString::from(parts[4].to_owned());
    let aad = format!("chat:{target_chat}|url:{base_url}|byok|v2");
    let Ok(encrypted_api_key) = cipher.encrypt(&api_key, aad.as_bytes()) else {
        let _ = send_plain(bot, metrics, target, "Ошибка шифрования ключа.").await;
        return Ok(());
    };
    if let Err(err) = storage
        .upsert_chat_byok(&ChatByokRecord {
            chat_id: target_chat,
            aad_chat_id: target_chat,
            owner_user_id: caller_uid,
            base_url: base_url.to_owned(),
            model_dm: model_dm.to_owned(),
            model_router: None,
            encrypted_api_key,
            updated_at_ms: now_ms,
        })
        .await
    {
        tracing::error!(error = %err, "failed to save BYOK record");
        let _ = send_plain(
            bot,
            metrics,
            target,
            "Не удалось сохранить BYOK-ключ в базе данных.",
        )
        .await;
        return Ok(());
    }
    let del_note = if deleted {
        "Ваше сообщение с ключом удалено."
    } else {
        "Удалите ваше сообщение с ключом вручную."
    };
    let _ = send_plain(
        bot,
        metrics,
        target,
        &format!("BYOK-ключ зашифрован (XChaCha20-Poly1305) и сохранен. {del_note}"),
    )
    .await;
    Ok(())
}

/// Handle private-DM `/byok` command with strict URL validation, best-effort message deletion,
/// and XChaCha20-Poly1305 encryption via `dnd_ai::crypto::KeyCipher`.
#[allow(clippy::too_many_arguments)]
pub async fn handle_byok_command(
    bot: &TgBot,
    metrics: &Metrics,
    storage: &Arc<dyn Storage>,
    monetization: &MonetizationConfig,
    msg: &Message,
    target: ChatTarget,
    is_private: bool,
    caller_uid: i64,
    raw_args: &str,
    now_ms: u64,
) -> ResponseResult<()> {
    if !is_private {
        // Best-effort delete user's message immediately so an accidentally pasted key does not linger!
        let deleted = bot.delete_message(msg.chat.id, msg.id).send().await.is_ok();
        let text = if deleted {
            "Настраивайте /byok только в личных сообщениях с ботом (ваше сообщение удалено). Если вы вставляли ключ, лучше перевыпустить его."
        } else {
            "Настраивайте /byok только в личных сообщениях с ботом! Удалите свое сообщение вручную и перевыпустите ключ."
        };
        let _ = send_plain(bot, metrics, target, text).await;
        return Ok(());
    }
    let Some(cipher) = monetization
        .byok_cipher
        .as_ref()
        .filter(|_| monetization.byok_enabled)
    else {
        let _ = send_plain(
            bot,
            metrics,
            target,
            "Режим /byok сейчас выключен на этом сервере.",
        )
        .await;
        return Ok(());
    };
    let parts: Vec<&str> = raw_args.split_whitespace().collect();
    match parts.first().copied().unwrap_or("status") {
        "status" => {
            let rec = storage.get_chat_byok(caller_uid).await.ok().flatten();
            let text = match rec {
                Some(r) => format!(
                    "BYOK активен для личного чата.\nURL: {}\nМодель: {}",
                    r.base_url, r.model_dm
                ),
                None => "BYOK не настроен. Формат: /byok set <chat_id> <https_base_url> <model_dm> <api_key>\nОчистить: /byok clear <chat_id>".to_owned(),
            };
            let _ = send_plain(bot, metrics, target, &text).await;
        }
        "clear" => {
            Box::pin(handle_byok_clear(
                bot, metrics, storage, target, caller_uid, &parts,
            ))
            .await?;
        }
        "set" => {
            Box::pin(handle_byok_set(
                bot, metrics, storage, cipher, msg, target, caller_uid, &parts, now_ms,
            ))
            .await?;
        }
        _ => {
            let _ = send_plain(
                bot,
                metrics,
                target,
                "Формат:\n/byok status\n/byok set <chat_id> <https_base_url> <model_dm> <api_key>\n/byok clear <chat_id>",
            )
            .await;
        }
    }
    Ok(())
}

/// Read-only quota check before launching a generated adventure.
/// Does NOT consume a paid credit (consumption happens only after `start_oneshot_with_length` succeeds).
/// Disabled (`Ok(())`) when `free_weekly_generated_oneshots == 0` AND `!stars_payments_enabled`.
pub async fn check_generation_quota(
    storage: &Arc<dyn Storage>,
    monetization: &MonetizationConfig,
    chat_id: i64,
    campaign_mode: CampaignMode,
    now_ms: u64,
) -> Result<(), String> {
    if matches!(campaign_mode, CampaignMode::Evening | CampaignMode::Saga)
        && monetization.stars_payments_enabled
    {
        let ent = storage.get_chat_entitlements(chat_id).await.map_err(|_| {
            "Не удалось проверить баланс кредитов. Попробуйте чуть позже.".to_owned()
        })?;
        let has_credit = match campaign_mode {
            CampaignMode::Evening => ent.evening_credits > 0,
            CampaignMode::Saga => ent.saga_credits > 0,
            CampaignMode::Oneshot => true,
        };
        if !has_credit {
            return Err(format!(
                "Для запуска формата «{}» нужен кредит. Пополнить через /donate.",
                campaign_mode.label_ru()
            ));
        }
        return Ok(());
    }
    if monetization.free_weekly_generated_oneshots > 0 {
        let week_ms = 7 * 24 * 60 * 60 * 1_000_u64;
        let since = now_ms.saturating_sub(week_ms);
        let used = storage
            .count_chat_generated_oneshots_since(chat_id, since)
            .await
            .unwrap_or(0);
        if used >= i64::from(monetization.free_weekly_generated_oneshots) {
            return Err(
                "Недельный лимит генерации исчерпан. Стартовый ваншот (/new_oneshot старт) всегда бесплатный!"
                    .to_owned(),
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_member_tag_strips_emoji_and_truncates_to_16() {
        let tag = sanitize_member_tag(Some("fighter"), "Торин ⚔️ Железный");
        assert!(tag.chars().count() <= 16);
        assert!(tag.starts_with("Воин Торин"));
        assert!(!tag.contains('⚔'));
    }

    #[test]
    fn stars_payload_roundtrips_and_rejects_malformed() {
        assert_eq!(
            parse_stars_payload("v1:evening_1:-100123:42"),
            Some(("evening_1", -100_123, 42))
        );
        assert!(parse_stars_payload("v1:evening_1:notint:42").is_none());
        assert!(parse_stars_payload("v2:evening_1:-100123:42").is_none());
        assert!(parse_stars_payload("v1:evening_1:-100123:42:extra").is_none());
    }

    use teloxide::types::InlineKeyboardButtonKind;

    fn buttons(kb: &InlineKeyboardMarkup) -> Vec<(String, String)> {
        kb.inline_keyboard
            .iter()
            .flatten()
            .filter_map(|b| match &b.kind {
                InlineKeyboardButtonKind::CallbackData(d) => Some((b.text.clone(), d.clone())),
                _ => None,
            })
            .collect()
    }

    fn assert_clean_ru(text: &str) {
        assert!(!text.contains('ё') && !text.contains('Ё'), "yo in: {text}");
        assert!(!text.contains('—'), "em dash in: {text}");
        assert!(!text.contains('\u{202f}'), "U+202F in: {text}");
    }

    #[test]
    fn format_keyboard_callbacks_fit_64_bytes_with_multibyte_themes() {
        let themes = [
            String::new(),
            "детектив".to_owned(),
            "ночной детектив про пропавший дирижабль ".repeat(8),
            "я".repeat(100),
            "🐉".repeat(30),
        ];
        for tone in [
            CampaignTone::Classic,
            CampaignTone::Grim,
            CampaignTone::Brutal,
        ] {
            for theme in &themes {
                let kb = adventure_format_keyboard_with_tone(theme, tone);
                let expected_rows = if theme.trim().is_empty() { 3 } else { 2 };
                assert_eq!(kb.inline_keyboard.len(), expected_rows);
                assert_eq!(kb.inline_keyboard[0].len(), 3);
                assert_eq!(kb.inline_keyboard[1].len(), 3);
                for (text, data) in buttons(&kb) {
                    assert!(data.len() <= 64, "{} bytes: {data}", data.len());
                    assert_clean_ru(&text);
                }
                let checked = kb.inline_keyboard[0]
                    .iter()
                    .filter(|b| b.text.starts_with("✓ "))
                    .count();
                assert_eq!(checked, 1);
            }
        }
    }

    #[test]
    fn format_keyboard_roundtrips_through_parsers() {
        let kb = adventure_format_keyboard_with_tone("ночной детектив", CampaignTone::Grim);
        let all = buttons(&kb);
        let (_, fmt2) = &all[4];
        let (mode, tone, theme) = parse_format_callback(fmt2.strip_prefix("fmt:").unwrap());
        assert!(matches!(mode, CampaignMode::Evening));
        assert_eq!(tone, CampaignTone::Grim);
        assert_eq!(theme, Some("ночной детектив"));
        let (_, tone_btn) = &all[2];
        let (t, th) = parse_tone_callback(tone_btn.strip_prefix("tone:").unwrap());
        assert_eq!(t, CampaignTone::Brutal);
        assert_eq!(th, Some("ночной детектив"));
    }

    #[test]
    fn parse_format_callback_new_and_legacy() {
        let (m, t, th) = parse_format_callback("1:g:тема");
        assert!(matches!(m, CampaignMode::Oneshot));
        assert_eq!((t, th), (CampaignTone::Grim, Some("тема")));
        let (m, t, th) = parse_format_callback("2:b");
        assert!(matches!(m, CampaignMode::Evening));
        assert_eq!((t, th), (CampaignTone::Brutal, None));
        let (m, t, th) = parse_format_callback("3:c:тема: с двоеточием");
        assert!(matches!(m, CampaignMode::Saga));
        assert_eq!((t, th), (CampaignTone::Classic, Some("тема: с двоеточием")));
        let (m, t, th) = parse_format_callback("1");
        assert!(matches!(m, CampaignMode::Oneshot));
        assert_eq!((t, th), (CampaignTone::Classic, None));
        let (m, t, th) = parse_format_callback("2:тема");
        assert!(matches!(m, CampaignMode::Evening));
        assert_eq!((t, th), (CampaignTone::Classic, Some("тема")));
        let (_, t, th) = parse_format_callback("1:детектив: ночь");
        assert_eq!((t, th), (CampaignTone::Classic, Some("детектив: ночь")));
    }

    #[test]
    fn parse_format_choice_and_starter_row_fit_callback_limit() {
        assert_eq!(
            parse_format_callback_choice("0:c"),
            (FormatChoice::Starter, CampaignTone::Classic, None)
        );
        assert_eq!(
            parse_format_callback_choice("0:b"),
            (FormatChoice::Starter, CampaignTone::Brutal, None)
        );
        assert_eq!(
            parse_format_callback_choice("1:g:маяк"),
            (
                FormatChoice::Generated(CampaignMode::Oneshot),
                CampaignTone::Grim,
                Some("маяк"),
            )
        );
        assert_eq!(
            parse_format_callback_choice("2:c"),
            (
                FormatChoice::Generated(CampaignMode::Evening),
                CampaignTone::Classic,
                None
            )
        );
        assert_eq!(
            parse_format_callback_choice("3:b"),
            (
                FormatChoice::Generated(CampaignMode::Saga),
                CampaignTone::Brutal,
                None
            )
        );

        let kb_empty = adventure_format_keyboard_with_tone("", CampaignTone::Grim);
        assert_eq!(kb_empty.inline_keyboard.len(), 3);
        let starter_btn = &kb_empty.inline_keyboard[2][0];
        if let teloxide::types::InlineKeyboardButtonKind::CallbackData(data) = &starter_btn.kind {
            assert_eq!(data, "fmt:0:g");
            assert!(data.len() <= 64);
        } else {
            panic!("expected callback button for starter row");
        }
        let kb_themed = adventure_format_keyboard_with_tone("пираты", CampaignTone::Classic);
        assert_eq!(kb_themed.inline_keyboard.len(), 2);

        let welcome = crate::render::welcome_keyboard(None);
        assert_eq!(welcome.inline_keyboard[0].len(), 2);
        assert!(matches!(
            &welcome.inline_keyboard[0][0].kind,
            teloxide::types::InlineKeyboardButtonKind::CallbackData(d) if d == "fmt:0:c"
        ));
        assert!(matches!(
            &welcome.inline_keyboard[0][1].kind,
            teloxide::types::InlineKeyboardButtonKind::CallbackData(d) if d == crate::render::INFO_NEW_PICKER_CALLBACK
        ));
    }

    #[test]
    fn parse_format_callback_documents_single_letter_theme_collision() {
        // Known and accepted rare collision: a bare one-letter legacy theme equal to a tone code
        // is read as a tone code.
        let (m, t, th) = parse_format_callback("1:c");
        assert!(matches!(m, CampaignMode::Oneshot));
        assert_eq!((t, th), (CampaignTone::Classic, None));
        let (m, t, th) = parse_format_callback("1:кот");
        assert!(matches!(m, CampaignMode::Oneshot));
        assert_eq!((t, th), (CampaignTone::Classic, Some("кот")));
    }

    #[test]
    fn parse_tone_callback_codes_with_and_without_theme() {
        assert_eq!(parse_tone_callback("c"), (CampaignTone::Classic, None));
        assert_eq!(parse_tone_callback("g"), (CampaignTone::Grim, None));
        assert_eq!(parse_tone_callback("b"), (CampaignTone::Brutal, None));
        assert_eq!(
            parse_tone_callback("g:тема"),
            (CampaignTone::Grim, Some("тема"))
        );
        assert_eq!(
            parse_tone_callback("b:а:б"),
            (CampaignTone::Brutal, Some("а:б"))
        );
        assert_eq!(parse_tone_callback("zzz"), (CampaignTone::Classic, None));
    }

    #[test]
    fn picker_text_is_clean_and_mentions_tones() {
        let text = format_picker_text();
        assert_clean_ru(text);
        for needle in [
            "Классика",
            "Мрачный",
            "Без пощады",
            "/new_oneshot мрачный детектив на дирижабле",
            "/new_oneshot старт",
        ] {
            assert!(text.contains(needle), "missing {needle}");
        }
    }
}
