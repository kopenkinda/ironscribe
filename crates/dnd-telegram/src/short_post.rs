//! Compact v0.13.0 Telegram delivery presenter and "Подробности" pagination (#35, #36, #37).
//!
//! Pure rendering functions operate without `TgBot` so snapshot tests verify word budgets,
//! visible character limits, sentence boundaries, cost preservation, and Russian typography.

use std::sync::Arc;

use dnd_domain::model::{CampaignTone, UserId};
use dnd_domain::window::{ActionWindow, TieBreaker, WindowKind};
use dnd_engine::WindowResolution;
use dnd_engine::post_decision::PrimaryPostKind;
use dnd_storage::{PublicTurnRecord, Storage};
use dnd_telemetry::Metrics;
use teloxide::payloads::{AnswerCallbackQuerySetters as _, EditMessageTextSetters as _};
use teloxide::prelude::*;
use teloxide::types::{CallbackQuery, InlineKeyboardButton, InlineKeyboardMarkup, ParseMode};
use tg_raw::{BotApi10Ext as _, EphemeralMessageParameters, SendEphemeralMessageSetters as _};

use crate::bot::{escape_html, fmt_msk, utf16_len, without_turn_invitation};
use crate::target::{ChatTarget, send_text_html};
use crate::{CB_PREFIX_DETAILS, CB_PREFIX_DETAILS_PAGE, TgBot, observe_tg};

const BUDGET_URGENT_WORDS: usize = dnd_engine::storyteller::prose_words(PrimaryPostKind::Threat);
const BUDGET_URGENT_CHARS: usize = 380;
const BUDGET_TURN_WORDS: usize = dnd_engine::storyteller::prose_words(PrimaryPostKind::Outcome);
const BUDGET_TURN_CHARS: usize = 520;
const BUDGET_LOCATION_WORDS: usize =
    dnd_engine::storyteller::prose_words(PrimaryPostKind::Location);
const BUDGET_START_WORDS: usize = dnd_engine::storyteller::prose_words(PrimaryPostKind::Prologue);
const BUDGET_PAUSE_WORDS: usize = 35;
const BUDGET_PAUSE_CHARS: usize = 380;
const BUDGET_FINALE_WORDS: usize = dnd_engine::storyteller::prose_words(PrimaryPostKind::Finale);
const BUDGET_FINALE_CHARS: usize = 700;
const DETAILS_PAGE_MAX_CHARS: usize = 1_800;
const MAX_JOURNAL_UTF16: usize = 3_900;
const MAX_ALERT_TEXT_CHARS: usize = 200;
const MAX_QUESTION_WORDS: usize = 10;

/// Classification of a short Telegram post aligned with `docs/proposals/001-short-delivery.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortPostKind {
    Start,
    TurnOutcome,
    UrgentCombat,
    LocationEntry,
    Vote,
    Pause,
    Finale,
    Reward,
    Twist,
    Rest,
}

impl ShortPostKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::TurnOutcome => "turn_outcome",
            Self::UrgentCombat => "urgent_combat",
            Self::LocationEntry => "location_entry",
            Self::Vote => "vote",
            Self::Pause => "pause",
            Self::Finale => "finale",
            Self::Reward => "reward",
            Self::Twist => "twist",
            Self::Rest => "rest",
        }
    }

    #[must_use]
    const fn heading_html(self) -> &'static str {
        match self {
            Self::Start => "<b>Приключение началось</b>",
            Self::TurnOutcome => "<b>Итог хода</b>",
            Self::UrgentCombat => "<b>Опасность</b>",
            Self::LocationEntry => "<b>Новая сцена</b>",
            Self::Vote => "<b>Выбор маршрута</b>",
            Self::Pause => "<b>Пауза</b>",
            Self::Finale => "<b>Приключение завершено</b>",
            Self::Reward => "<b>Награда</b>",
            Self::Twist => "<b>Поворот</b>",
            Self::Rest => "<b>Привал</b>",
        }
    }

    #[must_use]
    const fn prose_word_budget(self) -> usize {
        match self {
            Self::UrgentCombat => BUDGET_URGENT_WORDS,
            Self::LocationEntry => BUDGET_LOCATION_WORDS,
            Self::Start => BUDGET_START_WORDS,
            Self::Pause => BUDGET_PAUSE_WORDS,
            Self::Finale => BUDGET_FINALE_WORDS,
            Self::TurnOutcome | Self::Vote => BUDGET_TURN_WORDS,
            Self::Reward => dnd_engine::storyteller::prose_words(PrimaryPostKind::Reward),
            Self::Twist => dnd_engine::storyteller::prose_words(PrimaryPostKind::Twist),
            Self::Rest => dnd_engine::storyteller::prose_words(PrimaryPostKind::Rest),
        }
    }

    #[must_use]
    const fn visible_char_budget(self) -> usize {
        match self {
            Self::UrgentCombat => BUDGET_URGENT_CHARS,
            Self::Pause => BUDGET_PAUSE_CHARS,
            Self::Finale => BUDGET_FINALE_CHARS,
            Self::Start
            | Self::TurnOutcome
            | Self::LocationEntry
            | Self::Vote
            | Self::Reward
            | Self::Twist
            | Self::Rest => BUDGET_TURN_CHARS,
        }
    }
}

/// Rendered compact message ready for delivery, with optional overflow journal reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedShortPost {
    pub kind: ShortPostKind,
    pub main_html: String,
    pub journal_html: Option<String>,
    pub prose_words: usize,
    pub visible_chars: usize,
}

impl RenderedShortPost {
    pub(crate) fn opening_caption(&self) -> Option<&str> {
        (self.kind == ShortPostKind::Start)
            .then(|| self.photo_caption())
            .flatten()
    }

    pub(crate) fn scene_caption(&self) -> Option<&str> {
        matches!(
            self.kind,
            ShortPostKind::LocationEntry | ShortPostKind::Vote
        )
        .then(|| self.photo_caption())
        .flatten()
    }

    fn photo_caption(&self) -> Option<&str> {
        (self.prose_words <= self.kind.prose_word_budget()
            && self.visible_chars <= self.kind.visible_char_budget()
            && decode_visible_text(&self.main_html).encode_utf16().count() <= 1024)
            .then_some(self.main_html.as_str())
    }
}

/// Count prose words containing at least one alphanumeric letter/digit.
#[must_use]
pub fn count_prose_words(text: &str) -> usize {
    text.split_whitespace()
        .filter(|tok| tok.chars().any(char::is_alphanumeric))
        .count()
}

/// Count visible characters after stripping HTML tags and decoding common entities.
#[must_use]
pub fn count_visible_chars(html: &str) -> usize {
    decode_visible_text(html).chars().count()
}

fn decode_visible_text(html: &str) -> String {
    let mut no_tags = String::with_capacity(html.len());
    let mut in_tag = false;
    for ch in html.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => no_tags.push(ch),
            _ => {}
        }
    }
    no_tags
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

/// Format an MSK timestamp without the year (`20.12.2026 22:30 МСК` -> `20.12 22:30 МСК`).
#[must_use]
pub fn short_msk(ms: u64) -> String {
    let full = fmt_msk(ms);
    // Expected format from `fmt_msk`: `DD.MM.YYYY HH:MM МСК`.
    if full.len() >= 11 && full.as_bytes()[2] == b'.' && full.as_bytes()[5] == b'.' {
        format!("{}{}", &full[..5], &full[10..])
    } else {
        full
    }
}

/// Sanitize Russian typography inside rendered strings (normalize ye, dashes, narrow NBSP).
pub(crate) fn normalize_ru_text(input: &str) -> String {
    input
        .replace('\u{0451}', "е")
        .replace('\u{0401}', "Е")
        .replace('\u{202f}', " ")
        .replace(" \u{2014} ", ", ")
        .replace('\u{2014}', ", ")
        .replace(" \u{2013} ", ", ")
        .trim()
        .to_owned()
}

/// Compact a roll summary line from `Торин: 1d20+3 [11] = 14 vs DC 15 (Успех с ценой)`
/// into `Торин · 1d20+3 [11] = 14 против 15 · успех с ценой`.
#[must_use]
pub fn compact_roll_line(raw: &str) -> String {
    let cleaned = normalize_ru_text(raw);
    let (actor, rest) = match cleaned.split_once(": ") {
        Some((a, r)) => (Some(a.trim()), r.trim()),
        None => (None, cleaned.as_str()),
    };
    let (core, outcome) = match rest.rsplit_once(" (") {
        Some((lhs, rhs)) if rhs.ends_with(')') => {
            let label = rhs.trim_end_matches(')').trim().to_lowercase();
            (lhs.trim(), Some(label))
        }
        _ => (rest, None),
    };
    let core = core
        .replace(" vs DC ", " против ")
        .replace(" vs ", " против ");
    let mut out = String::new();
    if let Some(name) = actor {
        out.push_str(name);
        out.push_str(" · ");
    }
    out.push_str(&core);
    if let Some(label) = outcome {
        out.push_str(" · ");
        out.push_str(&label);
    }
    out
}

/// Strip basic Markdown markers so short prose stays clean inside Telegram HTML.
fn strip_md_markers(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for line in input.lines() {
        let trimmed = line.trim();
        let body = trimmed
            .trim_start_matches('#')
            .trim_start()
            .replace("**", "")
            .replace('`', "");
        if !body.is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(&body);
        }
    }
    normalize_ru_text(&out)
}

/// Split plain text into complete sentences without ever cutting mid-sentence.
fn split_sentences(text: &str) -> Vec<String> {
    let (sentences, _) = split_normalized_sentences(&strip_md_markers(text));
    sentences
}

fn split_normalized_sentences(text: &str) -> (Vec<String>, String) {
    if text.is_empty() {
        return (Vec::new(), String::new());
    }
    let chars: Vec<char> = text.chars().collect();
    let mut sentences = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if matches!(ch, '.' | '!' | '?' | '…') {
            let mut end = i + 1;
            while end < chars.len() && matches!(chars[end], '.' | '!' | '?' | '…' | '»' | '"') {
                end += 1;
            }
            let at_boundary = end >= chars.len() || chars[end].is_whitespace();
            if at_boundary {
                let piece: String = chars[start..end].iter().collect();
                let piece = piece.trim();
                if !piece.is_empty() {
                    sentences.push(piece.to_owned());
                }
                while end < chars.len() && chars[end].is_whitespace() {
                    end += 1;
                }
                start = end;
                i = end;
                continue;
            }
        }
        i += 1;
    }
    (sentences, chars[start..].iter().collect())
}

/// Pick leading complete sentences fitting `max_words`.
fn select_sentences(sentences: &[String], max_words: usize) -> Vec<String> {
    let mut picked = Vec::new();
    let mut used_words = 0usize;
    for sentence in sentences {
        let words = count_prose_words(sentence);
        if words == 0 {
            continue;
        }
        if used_words + words <= max_words {
            picked.push(sentence.clone());
            used_words += words;
        } else {
            break;
        }
    }
    picked
}

fn is_non_quoted_question(sentence: &str) -> bool {
    !sentence.contains('«') && sentence.trim_end().ends_with('?')
}

fn clamp_chars_ellipsis(input: &str, max_chars: usize) -> String {
    let trimmed = input.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    if max_chars <= 1 {
        return "…".to_owned();
    }
    let prefix: String = trimmed.chars().take(max_chars - 1).collect();
    let cut = prefix
        .rfind(char::is_whitespace)
        .filter(|&idx| idx >= prefix.len() / 2)
        .map_or(prefix.as_str(), |idx| &prefix[..idx]);
    let mut out = cut.trim_end().to_owned();
    out.push('…');
    out
}

/// Extract a trailing short non-quoted question (`<= MAX_QUESTION_WORDS`) from a popped sentence.
fn short_question_if_fits(sentence: &str) -> Option<String> {
    let words = count_prose_words(sentence);
    if (1..=MAX_QUESTION_WORDS).contains(&words) && is_non_quoted_question(sentence) {
        Some(sentence.to_owned())
    } else {
        None
    }
}

fn is_harm_or_cost_line(line: &str) -> bool {
    let lower = line.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    words.iter().any(|w| {
        matches!(
            *w,
            "hp" | "оз"
                | "хит"
                | "хиты"
                | "хитов"
                | "пал"
                | "пала"
                | "пали"
                | "цена"
                | "цены"
                | "цену"
                | "часы"
                | "ранен"
                | "ранена"
                | "раненным"
        ) || w.starts_with("урон")
            || w.starts_with("вред")
            || w.starts_with("сознан")
            || w.starts_with("тревог")
            || w.starts_with("потер")
            || w.starts_with("потрат")
            || w.starts_with("устал")
            || w.starts_with("истощ")
            || w.starts_with("заряд")
            || w.starts_with("слот")
    })
}

fn prioritize_changes(changes: &[String]) -> Vec<String> {
    let mut high = Vec::new();
    let mut normal = Vec::new();
    for ch in changes {
        let cleaned = normalize_ru_text(ch);
        if cleaned.is_empty() {
            continue;
        }
        if is_harm_or_cost_line(&cleaned) {
            high.push(cleaned);
        } else {
            normal.push(cleaned);
        }
    }
    high.extend(normal);
    high
}

/// Build a concise complete fallback sentence strictly from public turn facts.
fn fallback_prose_from_facts(kind: ShortPostKind, changes: &[String], rolls: &[String]) -> String {
    if kind == ShortPostKind::Finale {
        return "История отряда подошла к концу.".to_owned();
    }
    if kind == ShortPostKind::Pause {
        return "Ход истек без заявок, партия поставлена на паузу.".to_owned();
    }
    if let Some(cost) = changes.iter().find(|c| is_harm_or_cost_line(c))
        && count_prose_words(cost) <= 10
    {
        return "Итог зафиксирован, цена видна ниже.".to_owned();
    }
    if !rolls.is_empty() {
        return "Действия отряда разрешены по броскам ниже.".to_owned();
    }
    "Ход завершен, обстановка изменилась.".to_owned()
}

fn build_journal_html(rolls: &[String], changes: &[String]) -> String {
    let suffix = "\n<i>Остальные расчеты в кнопке «Подробности».</i>";
    let mut out = String::from("<b>Журнал хода</b>");
    let mut truncated = false;
    if !rolls.is_empty() {
        out.push_str("\n<b>Броски</b>");
        for roll in rolls {
            let line = format!("\n• <code>{}</code>", escape_html(roll));
            if utf16_len(&out) + utf16_len(&line) + utf16_len(suffix) > MAX_JOURNAL_UTF16 {
                truncated = true;
                break;
            }
            out.push_str(&line);
        }
    }
    if !truncated && !changes.is_empty() {
        let header = "\n<b>Изменения</b>";
        if utf16_len(&out) + utf16_len(header) + utf16_len(suffix) <= MAX_JOURNAL_UTF16 {
            out.push_str(header);
            for change in changes {
                let line = format!("\n• {}", escape_html(change));
                if utf16_len(&out) + utf16_len(&line) + utf16_len(suffix) > MAX_JOURNAL_UTF16 {
                    truncated = true;
                    break;
                }
                out.push_str(&line);
            }
        } else {
            truncated = true;
        }
    }
    if truncated {
        out.push_str(suffix);
    }
    out
}

fn assemble_html(
    heading: &str,
    prose: &str,
    detail_lines: &[String],
    footer_lines: &[String],
) -> String {
    let mut parts = vec![heading.to_owned()];
    if !prose.trim().is_empty() {
        parts.push(escape_html(prose.trim()));
    }
    if !detail_lines.is_empty() {
        parts.push(detail_lines.join("\n"));
    }
    if !footer_lines.is_empty() {
        parts.push(footer_lines.join("\n"));
    }
    parts.join("\n")
}

const BUDGET_START_PROSE_CHARS: usize = 360;

fn fits_opening(text: &str) -> bool {
    count_prose_words(text) <= BUDGET_START_WORDS
        && text.chars().count() <= BUDGET_START_PROSE_CHARS
}

/// Whether prose ends with a question mark after trailing whitespace and closing
/// quotes/brackets (`"`, `»`, `”`, `)`, `]`, `!`).
pub(crate) fn ends_with_question(text: &str) -> bool {
    text.trim_end()
        .trim_end_matches(['"', ' ', '»', '”', ')', ']', '!', '*', '_'])
        .ends_with('?')
}

fn clamp_opening_sentence(sentence: &str) -> (String, String) {
    let word_prefix = sentence
        .split_whitespace()
        .take(BUDGET_START_WORDS)
        .collect::<Vec<_>>()
        .join(" ");
    let mut lead = clamp_chars_ellipsis(&word_prefix, BUDGET_START_PROSE_CHARS - 1);
    if word_prefix.len() < sentence.len() && !lead.ends_with('…') {
        lead.push('…');
    }
    let overflow = sentence[lead.trim_end_matches('…').len()..]
        .trim_start()
        .to_owned();
    (lead, overflow)
}

/// New scenarios place the playable situation in the first paragraph. Hook-first
/// intros (two or more paragraphs, or a single `\n` line break inside one paragraph)
/// keep the leading hook when space is limited; a legacy single unbroken wall of
/// prose keeps its closing beat instead.
#[allow(clippy::too_many_lines)]
pub(crate) fn opening_prose(player_intro: &str) -> (String, String) {
    let intro = player_intro.replace("\r\n", "\n").trim().to_owned();
    let paragraphs: Vec<&str> = intro
        .split("\n\n")
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    let first_prose = paragraphs
        .iter()
        .position(|p| count_prose_words(p) > 0)
        .unwrap_or(paragraphs.len());
    let kept = &paragraphs[first_prose..];
    if kept.is_empty() {
        return (
            "Осмотритесь: что здесь происходит и что можно проверить сразу.".to_owned(),
            String::new(),
        );
    }
    if kept.len() == 1 {
        let collapsed = strip_md_markers(kept[0])
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if fits_opening(&collapsed) {
            return (collapsed, String::new());
        }
    }
    let (opening_paragraph, atmosphere, is_multi) = if kept.len() >= 2 {
        (kept[0], kept[1..].join("\n\n"), true)
    } else if kept[0].contains('\n') {
        let lines: Vec<&str> = kept[0]
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        let first = lines
            .iter()
            .position(|line| count_prose_words(line) > 0)
            .unwrap_or(0);
        if first + 1 < lines.len() {
            (lines[first], lines[first + 1..].join("\n"), true)
        } else {
            (lines[first], String::new(), false)
        }
    } else {
        (kept[0], String::new(), false)
    };
    let opening = strip_md_markers(opening_paragraph)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if fits_opening(&opening) {
        return (opening, atmosphere);
    }

    let (mut sentences, tail) = split_normalized_sentences(&opening);
    if !tail.is_empty() {
        sentences.push(tail);
    }
    if is_multi {
        let mut lead = String::new();
        let mut kept_upto = 0usize;
        while kept_upto < sentences.len() {
            let candidate = if lead.is_empty() {
                sentences[kept_upto].clone()
            } else {
                format!("{lead} {}", sentences[kept_upto])
            };
            if !fits_opening(&candidate) {
                break;
            }
            lead = candidate;
            kept_upto += 1;
        }
        let mut overflow_parts: Vec<String> = Vec::new();
        if lead.is_empty() {
            let (clamped, overflow) = clamp_opening_sentence(&sentences[0]);
            lead = clamped;
            overflow_parts.push(overflow);
            overflow_parts.extend(sentences[1..].iter().cloned());
        } else {
            overflow_parts.extend(sentences[kept_upto..].iter().cloned());
        }
        if !atmosphere.is_empty() {
            overflow_parts.push(atmosphere);
        }
        let remainder = overflow_parts
            .into_iter()
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        return (lead, remainder);
    }

    let mut first = sentences.len() - 1;
    while first > 0 && fits_opening(&sentences[first - 1..].join(" ")) {
        first -= 1;
    }
    let mut lead = sentences[first..].join(" ");
    let mut overflow = String::new();
    if !fits_opening(&lead) {
        let (clamped, tail_overflow) = clamp_opening_sentence(&sentences[first]);
        lead = clamped;
        overflow = tail_overflow;
    }
    let remainder = [overflow, sentences[..first].join(" "), atmosphere]
        .into_iter()
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    (lead, remainder)
}

/// Render a compact opening post for `/new_oneshot` (Classic tone, no badge).
#[must_use]
pub fn render_short_start(
    campaign_name: &str,
    player_intro: &str,
    deadline_ms: u64,
    is_private: bool,
) -> RenderedShortPost {
    render_short_start_with_tone(
        campaign_name,
        player_intro,
        deadline_ms,
        is_private,
        CampaignTone::Classic,
    )
}

/// Opening post with an optional tone badge (`Режим: <i>Мрачный</i>`) for non-Classic tones.
/// Prose shrinks first, so `visible_char_budget` is respected with the badge present.
#[must_use]
pub fn render_short_start_with_tone(
    campaign_name: &str,
    player_intro: &str,
    deadline_ms: u64,
    is_private: bool,
    tone: CampaignTone,
) -> RenderedShortPost {
    let kind = ShortPostKind::Start;
    let heading = |name| format!("<b>Приключение «{}»</b>", escape_html(name));
    let badge: Vec<String> = if tone == CampaignTone::Classic {
        Vec::new()
    } else {
        vec![format!("Режим: <i>{}</i>", escape_html(tone.label_ru()))]
    };
    let (opening, atmosphere) = opening_prose(player_intro);
    let mut prose = strip_md_markers(&opening);
    let opening_ends_with_question = ends_with_question(&prose);
    let hint = if is_private {
        "Напишите действие."
    } else {
        "Ответьте на этот пост."
    };
    let footer = vec![
        format!("Срок до {}", short_msk(deadline_ms)),
        if opening_ends_with_question {
            hint.to_owned()
        } else {
            format!("<b>Что делаете?</b> {hint}")
        },
    ];
    let char_budget = kind.visible_char_budget();
    let name_budget = char_budget.saturating_sub(count_visible_chars(&assemble_html(
        &heading(""),
        &prose,
        &badge,
        &footer,
    )));
    let heading = heading(&clamp_chars_ellipsis(
        &normalize_ru_text(campaign_name),
        name_budget,
    ));
    if !opening_ends_with_question {
        for sentence in split_sentences(&atmosphere) {
            let candidate = format!("{prose} {sentence}");
            if !fits_opening(&candidate)
                || count_visible_chars(&assemble_html(&heading, &candidate, &badge, &footer))
                    > char_budget
            {
                break;
            }
            prose = candidate;
        }
    }
    let main_html = assemble_html(&heading, &prose, &badge, &footer);
    let visible_chars = count_visible_chars(&main_html);
    let prose_words = count_prose_words(&prose);
    RenderedShortPost {
        kind,
        main_html,
        journal_html: None,
        prose_words,
        visible_chars,
    }
}

/// Classify a `WindowResolution` into its canonical short-delivery budget type.
#[must_use]
pub fn classify_resolution(res: &WindowResolution) -> ShortPostKind {
    if res.is_campaign_finished {
        ShortPostKind::Finale
    } else if res.next_window.is_none() {
        ShortPostKind::Pause
    } else if res
        .next_window
        .as_ref()
        .is_some_and(|w| w.kind == WindowKind::Vote)
    {
        ShortPostKind::Vote
    } else if res.urgent_combat {
        ShortPostKind::UrgentCombat
    } else if res.public_story.is_some()
        && let Some(decision) = &res.post_decision
    {
        match decision.kind {
            PrimaryPostKind::Reward => ShortPostKind::Reward,
            PrimaryPostKind::Twist => ShortPostKind::Twist,
            PrimaryPostKind::Rest => ShortPostKind::Rest,
            _ if res.next_scene_intro.is_some() => ShortPostKind::LocationEntry,
            _ => ShortPostKind::TurnOutcome,
        }
    } else if res.next_scene_intro.is_some() {
        ShortPostKind::LocationEntry
    } else {
        ShortPostKind::TurnOutcome
    }
}

fn build_footer_lines(
    kind: ShortPostKind,
    res: &WindowResolution,
    question: Option<&str>,
    is_private: bool,
) -> Vec<String> {
    match kind {
        ShortPostKind::Finale => vec!["Сохраните историю командой /export.".to_owned()],
        ShortPostKind::Pause => vec!["Вернуться в игру можно командой /resume.".to_owned()],
        ShortPostKind::Vote => {
            let mut lines = Vec::new();
            if let Some(window) = res.next_window.as_ref() {
                if let Some(vote) = window.vote.as_ref() {
                    let labels: Vec<String> = vote
                        .options
                        .iter()
                        .map(|o| clamp_chars_ellipsis(&normalize_ru_text(&o.label), 36))
                        .filter(|s| !s.is_empty())
                        .collect();
                    if !labels.is_empty() {
                        let preview = format!("Маршруты на выбор, {}.", labels.join(" / "));
                        if preview.chars().count() <= 150 {
                            lines.push(format!(
                                "Маршруты на выбор, {}.",
                                labels
                                    .iter()
                                    .map(|l| escape_html(l))
                                    .collect::<Vec<_>>()
                                    .join(" / ")
                            ));
                        } else {
                            lines.push("Маршруты показаны на кнопках ниже.".to_owned());
                        }
                    }
                    let tie = match vote.tie_breaker {
                        TieBreaker::CaptainThenRandom => {
                            "При равенстве решает капитан, иначе жребий."
                        }
                        TieBreaker::Random => "При равенстве жребий.",
                    };
                    lines.push(tie.to_owned());
                }
                lines.push(deadline_line(res.nearest_counter.as_deref(), window));
            }
            lines.push("Выберите маршрут кнопкой ниже.".to_owned());
            lines
        }
        ShortPostKind::Start
        | ShortPostKind::TurnOutcome
        | ShortPostKind::UrgentCombat
        | ShortPostKind::LocationEntry
        | ShortPostKind::Reward
        | ShortPostKind::Twist
        | ShortPostKind::Rest => {
            let mut lines = Vec::new();
            if let Some(window) = res.next_window.as_ref() {
                lines.push(deadline_line(res.nearest_counter.as_deref(), window));
            }
            let offered = res.public_story.as_ref().and_then(|story| {
                (!story.action_labels.is_empty())
                    .then(|| format!("Можно выбрать «{}».", story.action_labels.join("» или «")))
            });
            let prompt = offered.as_deref().or(question).unwrap_or("Что делаете?");
            let hint = if is_private {
                "Напишите действие."
            } else {
                "Ответьте на этот пост."
            };
            lines.push(format!("<b>{}</b> {hint}", escape_html(prompt)));
            lines
        }
    }
}

fn deadline_line(counter: Option<&str>, window: &ActionWindow) -> String {
    let deadline = short_msk(window.deadline_ms);
    match counter.map(normalize_ru_text).filter(|s| !s.is_empty()) {
        Some(c) => {
            let clamped = clamp_chars_ellipsis(&c, 70);
            format!("{} · до {deadline}", escape_html(&clamped))
        }
        None => format!("Срок до {deadline}"),
    }
}

/// Render a resolved turn into a budget-enforced short HTML post with optional overflow journal.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn render_short_resolution(res: &WindowResolution, is_private: bool) -> RenderedShortPost {
    let kind = classify_resolution(res);
    let heading = if kind == ShortPostKind::Finale {
        crate::render::finale_heading_html(res.finish_outcome.as_deref())
    } else {
        kind.heading_html()
    };
    let word_budget = kind.prose_word_budget();
    let char_budget = kind.visible_char_budget();

    let clean_rolls: Vec<String> = res
        .roll_summaries
        .iter()
        .map(|r| compact_roll_line(r))
        .filter(|r| !r.is_empty())
        .collect();
    let prioritized_changes = prioritize_changes(
        res.public_story
            .as_ref()
            .map_or(res.state_changes.as_slice(), |story| {
                story.mechanics.as_slice()
            }),
    );

    let stripped_narration = without_turn_invitation(&res.narration);
    let mut narration_sentences = res.public_story.as_ref().map_or_else(
        || split_sentences(stripped_narration),
        |story| story.lines.clone(),
    );
    if kind == ShortPostKind::Pause {
        narration_sentences.retain(|s| !s.contains("/resume") && !s.contains("/new_oneshot"));
    } else if kind == ShortPostKind::Finale
        && narration_sentences.len() > 1
        && narration_sentences
            .last()
            .is_some_and(|s| s.trim() == "Приключение завершено.")
    {
        narration_sentences.pop();
    }
    let extracted_question = if res.public_story.is_none()
        && matches!(
            kind,
            ShortPostKind::TurnOutcome | ShortPostKind::UrgentCombat | ShortPostKind::LocationEntry
        ) {
        let mut last_question: Option<String> = None;
        while narration_sentences
            .last()
            .is_some_and(|s| is_non_quoted_question(s))
        {
            if let Some(q) = narration_sentences.pop() {
                last_question = Some(q);
            }
        }
        narration_sentences.retain(|s| !is_non_quoted_question(s));
        last_question.as_deref().and_then(short_question_if_fits)
    } else {
        None
    };

    let mut prose_sentences = select_sentences(&narration_sentences, word_budget);
    let used_words: usize = prose_sentences.iter().map(|s| count_prose_words(s)).sum();
    if res.public_story.is_none()
        && kind == ShortPostKind::LocationEntry
        && let Some(intro) = res.next_scene_intro.as_deref()
        && let Some(first_intro) = split_sentences(intro).into_iter().next()
    {
        let w = count_prose_words(&first_intro);
        if w > 0 && used_words + w <= word_budget {
            prose_sentences.push(first_intro);
        }
    }
    if prose_sentences.is_empty() {
        prose_sentences.push(fallback_prose_from_facts(
            kind,
            &prioritized_changes,
            &clean_rolls,
        ));
    }

    let footer = build_footer_lines(kind, res, extracted_question.as_deref(), is_private);
    let mut full_details: Vec<String> = clean_rolls
        .iter()
        .map(|r| format!("<code>{}</code>", escape_html(r)))
        .collect();
    for change in &prioritized_changes {
        full_details.push(escape_html(change));
    }

    // Try fitting prose + all roll/change lines directly in the main post first.
    let mut overflow = false;
    let mut chosen_details = full_details.clone();
    let mut main_html = assemble_html(
        heading,
        &prose_sentences.join(" "),
        &chosen_details,
        &footer,
    );

    while count_visible_chars(&main_html) > char_budget && prose_sentences.len() > 1 {
        prose_sentences.pop();
        main_html = assemble_html(
            heading,
            &prose_sentences.join(" "),
            &chosen_details,
            &footer,
        );
    }

    // If calculation lines still exceed char budget, keep prioritized harm/cost line(s) + overflow note.
    // Shrink prose down to empty before dropping a real harm/cost line.
    if count_visible_chars(&main_html) > char_budget && !full_details.is_empty() {
        overflow = true;
        let overflow_note = if clean_rolls.is_empty() {
            "Изменения вынесены в журнал ниже.".to_owned()
        } else {
            format!("Бросков {}, расчеты в ответе ниже.", clean_rolls.len())
        };
        let mut kept: Vec<String> = Vec::new();
        for change in &prioritized_changes {
            if !is_harm_or_cost_line(change) {
                continue;
            }
            let escaped = escape_html(change);
            let mut trial = kept.clone();
            trial.push(escaped.clone());
            trial.push(overflow_note.clone());
            let mut html = assemble_html(heading, &prose_sentences.join(" "), &trial, &footer);
            if count_visible_chars(&html) > char_budget {
                let short_fb = fallback_prose_from_facts(kind, &prioritized_changes, &clean_rolls);
                html = assemble_html(heading, &short_fb, &trial, &footer);
                if count_visible_chars(&html) <= char_budget {
                    prose_sentences = vec![short_fb];
                } else {
                    html = assemble_html(heading, "", &trial, &footer);
                    if count_visible_chars(&html) <= char_budget {
                        prose_sentences.clear();
                    }
                }
            }
            if count_visible_chars(&html) <= char_budget {
                kept.push(escaped);
            }
        }
        kept.push(overflow_note);
        chosen_details = kept;
        main_html = assemble_html(
            heading,
            &prose_sentences.join(" "),
            &chosen_details,
            &footer,
        );
    }

    // Final hard guard: never exceed visible_char_budget if a shorter complete fallback fits.
    if count_visible_chars(&main_html) > char_budget {
        let short_fallback = fallback_prose_from_facts(kind, &prioritized_changes, &clean_rolls);
        prose_sentences = vec![short_fallback];
        main_html = assemble_html(
            heading,
            &prose_sentences.join(" "),
            &chosen_details,
            &footer,
        );
    }
    if count_visible_chars(&main_html) > char_budget && overflow {
        chosen_details = vec!["Расчеты в ответе ниже.".to_owned()];
        main_html = assemble_html(
            heading,
            &prose_sentences.join(" "),
            &chosen_details,
            &footer,
        );
    }
    if count_visible_chars(&main_html) > char_budget {
        prose_sentences.clear();
        main_html = assemble_html(heading, "", &chosen_details, &footer);
    }
    // Optional discovery line: appended only if it fits; never shrinks the epilogue prose.
    if kind == ShortPostKind::Finale
        && crate::render::should_show_tone_discovery(
            res.campaign_tone,
            res.finish_outcome.as_deref(),
        )
    {
        let mut with_hint = footer.clone();
        with_hint.push("Жестче: «Мрачный» / «Без пощады» в /new_oneshot.".to_owned());
        let candidate = assemble_html(
            heading,
            &prose_sentences.join(" "),
            &chosen_details,
            &with_hint,
        );
        if count_visible_chars(&candidate) <= char_budget {
            main_html = candidate;
        }
    }

    let journal_html = overflow.then(|| build_journal_html(&clean_rolls, &prioritized_changes));
    let prose_text = prose_sentences.join(" ");
    let prose_words = count_prose_words(&prose_text);
    let visible_chars = count_visible_chars(&main_html);
    let _ = utf16_len(&main_html);

    RenderedShortPost {
        kind,
        main_html,
        journal_html,
        prose_words,
        visible_chars,
    }
}

/// Build the inline "Подробности" button for a durable `turn_records.id`.
#[must_use]
pub fn details_button(record_id: &str) -> InlineKeyboardButton {
    InlineKeyboardButton::callback("Подробности", format!("{CB_PREFIX_DETAILS}{record_id}:0"))
}

/// Split a `PublicTurnRecord` into bounded HTML pages (`<= 1800` visible chars each).
#[must_use]
pub fn render_turn_details_pages(record: &PublicTurnRecord) -> Vec<String> {
    let mut blocks: Vec<String> = Vec::new();
    let narration = normalize_ru_text(&record.public_narration);
    if !narration.is_empty() {
        for para in narration.split("\n\n") {
            let trimmed = para.trim();
            if !trimmed.is_empty() {
                blocks.push(escape_html(trimmed));
            }
        }
    }
    if let Some(intro) = record.next_scene_intro.as_deref() {
        let cleaned = normalize_ru_text(intro);
        if !cleaned.is_empty() {
            blocks.push(format!("<b>Новая сцена</b>\n{}", escape_html(&cleaned)));
        }
    }
    if !record.roll_summaries.is_empty() {
        blocks.push("<b>Расчеты и броски</b>".to_owned());
        for roll in &record.roll_summaries {
            blocks.push(format!(
                "• <code>{}</code>",
                escape_html(&compact_roll_line(roll))
            ));
        }
    }
    if !record.state_changes.is_empty() {
        blocks.push("<b>Расход и изменения</b>".to_owned());
        for change in &record.state_changes {
            blocks.push(format!("• {}", escape_html(&normalize_ru_text(change))));
        }
    }
    if blocks.is_empty() {
        blocks.push("Для этого хода подробных записей нет.".to_owned());
    }

    let mut body_chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    let content_limit = DETAILS_PAGE_MAX_CHARS.saturating_sub(80);
    for block in blocks {
        let block_parts = split_long_escaped_block(&block, content_limit);
        for part in block_parts {
            let sep = if current.is_empty() { "" } else { "\n" };
            if !current.is_empty()
                && count_visible_chars(&current) + sep.len() + count_visible_chars(&part)
                    > content_limit
            {
                body_chunks.push(std::mem::take(&mut current));
            }
            if !current.is_empty() {
                current.push('\n');
            }
            current.push_str(&part);
        }
    }
    if !current.is_empty() {
        body_chunks.push(current);
    }

    let total = body_chunks.len();
    body_chunks
        .into_iter()
        .enumerate()
        .map(|(idx, body)| {
            if total > 1 {
                format!(
                    "<b>Подробности хода #{}</b>\n<i>Стр. {}/{}</i>\n\n{body}",
                    record.turn_number,
                    idx + 1,
                    total
                )
            } else {
                format!("<b>Подробности хода #{}</b>\n\n{body}", record.turn_number)
            }
        })
        .collect()
}

fn split_long_escaped_block(block: &str, max_visible: usize) -> Vec<String> {
    if count_visible_chars(block) <= max_visible {
        return vec![block.to_owned()];
    }
    // Avoid splitting inside HTML tags by working on decoded text when oversized.
    let plain = decode_visible_text(block);
    let mut out = Vec::new();
    let mut cur = String::new();
    for word in plain.split_whitespace() {
        let extra = usize::from(!cur.is_empty());
        if !cur.is_empty() && cur.chars().count() + extra + word.chars().count() > max_visible {
            out.push(escape_html(&cur));
            cur.clear();
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(word);
    }
    if !cur.is_empty() {
        out.push(escape_html(&cur));
    }
    out
}

/// Build inline pagination controls for "Подробности" (`dt:{record_id}:{page}`).
#[must_use]
pub fn details_pagination_keyboard(
    record_id: &str,
    page: usize,
    total_pages: usize,
) -> Option<InlineKeyboardMarkup> {
    if total_pages <= 1 {
        return None;
    }
    let mut row = Vec::new();
    if page > 0 {
        row.push(InlineKeyboardButton::callback(
            "◀ Назад",
            format!("{CB_PREFIX_DETAILS_PAGE}{record_id}:{}", page - 1),
        ));
    }
    if page + 1 < total_pages {
        row.push(InlineKeyboardButton::callback(
            "Далее ▶",
            format!("{CB_PREFIX_DETAILS_PAGE}{record_id}:{}", page + 1),
        ));
    }
    (!row.is_empty()).then_some(InlineKeyboardMarkup::new(vec![row]))
}

fn parse_details_payload(payload: &str) -> Option<(&str, usize)> {
    let (record_id, page_str) = payload.rsplit_once(':')?;
    if record_id.is_empty() || record_id.len() > 40 {
        return None;
    }
    let page = page_str.parse::<usize>().ok()?;
    Some((record_id, page))
}

fn build_alert_excerpt(record: &PublicTurnRecord, bot_username: Option<&str>) -> String {
    let text = strip_md_markers(&record.public_narration);
    let link = bot_username.map(|uname| format!("\nhttps://t.me/{uname}?start=turn_{}", record.id));
    let link_chars = link.as_deref().map_or(0, |s| s.chars().count());
    let max_excerpt = MAX_ALERT_TEXT_CHARS.saturating_sub(link_chars + 1);
    let mut excerpt: String = if text.is_empty() {
        "Запись доступна в личке с ботом.".to_owned()
    } else if text.chars().count() > max_excerpt {
        let mut s: String = text.chars().take(max_excerpt).collect();
        s.push('…');
        s
    } else {
        text
    };
    if let Some(l) = link {
        excerpt.push_str(&l);
    }
    // Final hard clamp to Telegram's 200-char answerCallbackQuery limit.
    excerpt.chars().take(MAX_ALERT_TEXT_CHARS).collect()
}

#[cfg(test)]
fn normalize_thread_for_campaign(
    is_topic_message: bool,
    raw_thread_id: Option<i32>,
) -> Option<i32> {
    if is_topic_message {
        raw_thread_id.filter(|&id| id > 1)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GroupDetailsAccess {
    Allowed,
    WrongTopic,
    NotMember,
}

fn check_group_details_access(
    msg_chat_id: i64,
    msg_thread_id: Option<i32>,
    is_regular_message: bool,
    campaign_chat_id: i64,
    campaign_thread_id: Option<i32>,
    is_campaign_member: bool,
) -> GroupDetailsAccess {
    if msg_chat_id != campaign_chat_id
        || (is_regular_message && msg_thread_id != campaign_thread_id)
    {
        return GroupDetailsAccess::WrongTopic;
    }
    if !is_campaign_member {
        return GroupDetailsAccess::NotMember;
    }
    GroupDetailsAccess::Allowed
}

/// Handle `dt:<record_id>:<page>` (open) and `dp:<record_id>:<page>` (paginate) callbacks
/// with fresh access verification and zero LLM calls.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub async fn handle_details_callback(
    bot: &TgBot,
    metrics: &Metrics,
    storage: &Arc<dyn Storage>,
    ephemeral_panels: &crate::private_delivery::EphemeralPanelTracker,
    q: &CallbackQuery,
    payload: &str,
    bot_username: Option<&str>,
    is_page_turn: bool,
) {
    let Some((record_id, req_page)) = parse_details_payload(payload) else {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Запись этого хода недоступна.")
            .show_alert(true)
            .send()
            .await;
        return;
    };
    let Ok(Some(record)) = storage.get_turn_record(record_id).await else {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Запись этого хода недоступна.")
            .show_alert(true)
            .send()
            .await;
        return;
    };
    let Ok(Some(campaign)) = storage.get_campaign(&record.campaign_id).await else {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Запись этого хода недоступна.")
            .show_alert(true)
            .send()
            .await;
        return;
    };
    let clicker = UserId(i64::try_from(q.from.id.0).unwrap_or(0));
    let msg_chat_id = q.message.as_ref().map(|m| m.chat().id);
    let regular_msg = q.message.as_ref().and_then(|m| m.regular_message());

    let authorized = if let Some(chat_id) = msg_chat_id
        && chat_id.0 < 0
    {
        let (is_regular, msg_thread_id) = match regular_msg {
            Some(reg) => (true, ChatTarget::from_message(reg).thread_id_i32()),
            None => (false, None),
        };
        match check_group_details_access(
            chat_id.0,
            msg_thread_id,
            is_regular,
            campaign.telegram_chat_id,
            campaign.telegram_thread_id,
            campaign.members.contains_key(&clicker),
        ) {
            GroupDetailsAccess::Allowed => true,
            GroupDetailsAccess::WrongTopic => {
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text("Эта запись относится к другой теме.")
                    .show_alert(true)
                    .send()
                    .await;
                return;
            }
            GroupDetailsAccess::NotMember => {
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text("Эта запись доступна только участникам партии.")
                    .show_alert(true)
                    .send()
                    .await;
                return;
            }
        }
    } else {
        campaign.telegram_chat_id == clicker.0 || campaign.members.contains_key(&clicker)
    };
    if !authorized {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Эта запись доступна только участникам партии.")
            .show_alert(true)
            .send()
            .await;
        return;
    }

    let pages = render_turn_details_pages(&record);
    let page_idx = req_page.min(pages.len().saturating_sub(1));
    let page_html = &pages[page_idx];
    let kb = details_pagination_keyboard(&record.id, page_idx, pages.len());

    if let Some(chat_id) = msg_chat_id
        && chat_id.0 > 0
        && let Some(msg) = q.message.as_ref()
    {
        if is_page_turn {
            let mut req = bot
                .edit_message_text(chat_id, msg.id(), page_html.clone())
                .parse_mode(ParseMode::Html);
            if let Some(markup) = kb.clone() {
                req = req.reply_markup(markup);
            }
            let _ = observe_tg(metrics, "editMessageText", req.send()).await;
        } else {
            // Opening "Подробности" from a main turn card in DM MUST send a new message
            // so the card's summary, deadline, and vote buttons stay intact.
            let _ = send_text_html(
                bot,
                metrics,
                ChatTarget::from_db(chat_id.0, None),
                page_html,
                kb,
            )
            .await;
        }
        let _ = bot.answer_callback_query(q.id.clone()).send().await;
        return;
    }

    if let Some(chat_id) = msg_chat_id
        && chat_id.0 < 0
    {
        let panel_kind = crate::private_delivery::EphemeralPanelKind::Details(record.id.clone());
        if is_page_turn
            && let Some(eph_id) = ephemeral_panels.get(chat_id.0, q.from.id.0, &panel_kind)
        {
            let private_html = crate::private_delivery::PrivateHtml::new(page_html.clone());
            match crate::private_delivery::try_edit_ephemeral_text(
                bot,
                metrics,
                chat_id,
                q.from.id.0,
                eph_id,
                &private_html,
                kb.clone(),
            )
            .await
            {
                crate::private_delivery::EphemeralEditOutcome::Edited => {
                    let _ = bot.answer_callback_query(q.id.clone()).send().await;
                    return;
                }
                crate::private_delivery::EphemeralEditOutcome::Transient => {
                    let _ = bot
                        .answer_callback_query(q.id.clone())
                        .text("Telegram временно ограничил обновления. Попробуйте через секунду.")
                        .show_alert(false)
                        .send()
                        .await;
                    return;
                }
                crate::private_delivery::EphemeralEditOutcome::Stale => {
                    let _ = ephemeral_panels.take_if(chat_id.0, q.from.id.0, &panel_kind, eph_id);
                }
            }
        }
        let params = EphemeralMessageParameters::for_callback_query(q.id.clone());
        let mut req = bot
            .send_ephemeral_message(params, page_html.clone())
            .chat_id(chat_id)
            .parse_mode(ParseMode::Html);
        if let Some(markup) = kb.clone() {
            req = req.reply_markup(markup);
        }
        let t0 = std::time::Instant::now();
        let res = req.unobserved().send().await;
        let elapsed = t0.elapsed().as_secs_f64();
        match res {
            Ok(sent) if sent.is_ephemeral() => {
                if let Some(eph_id) = sent.ephemeral_message_id {
                    ephemeral_panels.put(chat_id.0, q.from.id.0, panel_kind, eph_id);
                }
                metrics.record_tg_api("sendEphemeralMessage", true, elapsed, false);
                let _ = bot.answer_callback_query(q.id.clone()).send().await;
                return;
            }
            Ok(non_eph) => {
                if non_eph.message_id.0 > 0
                    && let Err(del_err) = observe_tg(
                        metrics,
                        "deleteMessage",
                        bot.delete_message(chat_id, non_eph.message_id).send(),
                    )
                    .await
                {
                    tracing::warn!(error = %del_err, "failed to delete unexpected non-ephemeral details message");
                }
                metrics.record_tg_api("sendEphemeralMessage", false, elapsed, false);
            }
            Err(err) => {
                let is_429 = matches!(err.request_error, teloxide::RequestError::RetryAfter(_));
                metrics.record_tg_api("sendEphemeralMessage", false, elapsed, is_429);
            }
        }
    }

    // Fallback when ephemeral is unavailable or card was deleted: try private DM first.
    if campaign.members.contains_key(&clicker)
        && clicker.0 > 0
        && send_text_html(
            bot,
            metrics,
            ChatTarget::from_db(clicker.0, None),
            page_html,
            kb,
        )
        .await
        .is_ok()
    {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Подробности отправлены в личные сообщения.")
            .send()
            .await;
        return;
    }

    let alert = build_alert_excerpt(&record, bot_username);
    let _ = bot
        .answer_callback_query(q.id.clone())
        .text(alert)
        .show_alert(true)
        .send()
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use dnd_domain::model::CampaignId;
    use dnd_domain::window::{VoteOption, VoteWindowState, WindowId, WindowStatus};
    use std::collections::BTreeMap;

    fn sample_window(kind: WindowKind, vote: Option<VoteWindowState>) -> ActionWindow {
        ActionWindow {
            id: WindowId("w-next".into()),
            campaign_id: CampaignId("camp-1".into()),
            scene_id: "bridge-scene".into(),
            kind,
            status: WindowStatus::Open,
            opens_at_ms: 1_766_244_000_000,
            deadline_ms: 1_766_258_400_000,
            version: 1,
            scoreboard_message_id: None,
            slots: BTreeMap::new(),
            vote,
            closing_started_at_ms: None,
            resolve_attempts: 0,
            next_retry_at_ms: None,
            reminded_before_deadline: false,
        }
    }

    fn base_resolution() -> WindowResolution {
        WindowResolution {
            window_id: WindowId("w-1".into()),
            campaign_id: CampaignId("camp-1".into()),
            narration: String::new(),
            roll_summaries: Vec::new(),
            next_scene_id: "bridge-scene".into(),
            next_window: Some(sample_window(WindowKind::Action, None)),
            is_campaign_finished: false,
            state_changes: Vec::new(),
            next_scene_intro: None,
            summary: None,
            outbox_delivery_id: None,
            delivered_secrets: Vec::new(),
            leveled_up_users: Vec::new(),
            advanced_to_act: None,
            turn_record_id: Some("w-1".into()),
            next_scene_kind: None,
            urgent_combat: false,
            nearest_counter: Some("Часы «Обвал» 2/3".into()),
            post_decision: None,
            public_story: None,
            card_version: 0,
            finish_outcome: None,
            campaign_tone: CampaignTone::Classic,
        }
    }

    fn assert_clean_ru_typography(text: &str) {
        assert!(!text.contains('ё'), "unexpected ё in: {text}");
        assert!(!text.contains('Ё'), "unexpected Ё in: {text}");
        assert!(!text.contains('—'), "unexpected em dash in: {text}");
        assert!(!text.contains('\u{202f}'), "unexpected U+202F in: {text}");
    }

    #[test]
    fn grounded_location_and_finale_render_saved_copy_without_unverified_prose() {
        let mut res = base_resolution();
        res.narration = "Заметка GM. Украдите солнце?".into();
        res.state_changes = vec!["Заметка GM об уроне".into()];
        res.next_scene_intro = Some("У входа пахнет сосной.".into());
        res.roll_summaries = vec!["Лира: 12".into()];
        res.public_story = Some(dnd_engine::storyteller::PublicStory {
            lines: vec![
                "Отряд удержал мост.".into(),
                "У входа пахнет сосной.".into(),
            ],
            action_labels: vec!["Осмотреть сцену".into(), "Продвинуться вперед".into()],
            mechanics: vec!["Лира: -2 HP, осталось 3.".into()],
        });
        let html = render_short_resolution(&res, false).main_html;
        for expected in [
            "Отряд удержал мост.",
            "У входа пахнет сосной.",
            "Осмотреть сцену",
            "Продвинуться вперед",
            "Лира · 12",
            "Лира: -2 HP",
        ] {
            assert!(html.contains(expected), "{expected}: {html}");
        }
        assert!(!html.contains("Заметка GM"));
        assert!(!html.contains("Украдите солнце"));
        res.is_campaign_finished = true;
        res.finish_outcome = Some("victory".into());
        res.next_window = None;
        let finale = render_short_resolution(&res, false);
        assert_eq!(finale.kind, ShortPostKind::Finale);
        assert!(!finale.main_html.contains("Осмотреть сцену"));
        assert!(finale.main_html.contains("/export"));
    }

    #[test]
    fn illustrated_vote_keeps_both_routes_and_rejects_an_oversized_caption() {
        let mut res = base_resolution();
        res.next_scene_intro =
            Some("Под западной аркой развилка. Слева темный ход, справа мост.".into());
        res.next_window = Some(sample_window(
            WindowKind::Vote,
            Some(VoteWindowState {
                prompt: "Куда идти?".into(),
                options: vec![
                    VoteOption {
                        id: "passage".into(),
                        label: "Темный ход".into(),
                    },
                    VoteOption {
                        id: "bridge".into(),
                        label: "Мост".into(),
                    },
                ],
                votes: BTreeMap::new(),
                tie_breaker: TieBreaker::CaptainThenRandom,
                extended_once: false,
                resolved_winner: None,
            }),
        ));
        let mut post = render_short_resolution(&res, false);
        let caption = post.scene_caption().expect("vote fits as a caption");
        assert!(caption.contains("Темный ход / Мост"));
        assert!(caption.contains("При равенстве"));
        post.main_html = "🎲".repeat(513);
        assert!(post.scene_caption().is_none());
    }

    #[test]
    fn start_card_respects_budget_and_hides_internal_scene_title() {
        let post = render_short_start(
            "Пепельный рассвет",
            "На пристани туман. У причала скрипит старая баржа с чужой печатью. Куда двинетесь сначала?",
            1_766_258_400_000,
            false,
        );
        assert_eq!(post.kind, ShortPostKind::Start);
        assert!(post.prose_words <= 35);
        assert!(post.visible_chars <= 520);
        assert_eq!(post.main_html.matches('?').count(), 1);
        assert!(post.main_html.contains("Куда двинетесь сначала?"));
        assert!(post.main_html.contains("Ответьте на этот пост."));
        assert!(post.main_html.contains("МСК"));
        assert!(!post.main_html.contains("bridge-scene"));
        assert_clean_ru_typography(&post.main_html);
    }

    #[test]
    fn opening_keeps_the_playable_hook_within_the_caption_budget() {
        let hook =
            "Вода затопила шлюз. Сторож зовет на помощь: осмотрите запор, чтобы открыть сток.";
        let atmosphere = "С берега слышны чайки. ".repeat(40);
        let intro = format!("{hook}\r\n\r\n{atmosphere}");
        let post = render_short_start(&"🎲".repeat(800), &intro, 1_000, false);
        assert!(post.main_html.contains(hook));
        assert!(post.prose_words <= BUDGET_START_WORDS);
        assert!(post.visible_chars <= BUDGET_TURN_CHARS);
        assert!(decode_visible_text(&post.main_html).encode_utf16().count() <= 1024);
        let (lead, rest) = opening_prose(&intro);
        assert_eq!(lead, hook);
        assert_eq!(rest, atmosphere.trim_end());

        let legacy = format!("{atmosphere}{hook} Кого попросите помочь?");
        let legacy_post = render_short_start("Шлюз", &legacy, 1_000, true);
        assert!(legacy_post.main_html.contains(hook));
        assert!(legacy_post.main_html.contains("Кого попросите помочь?"));
        assert!(legacy_post.main_html.contains("Напишите действие."));
        assert!(legacy_post.prose_words <= BUDGET_START_WORDS);
    }

    #[test]
    fn hook_first_multi_paragraph_intro_keeps_sentence_one_when_long() {
        let hook =
            "Вода затопила шлюз. Сторож зовет на помощь: осмотрите запор, чтобы открыть сток.";
        let filler = "Ветер поднимает брызги у причала. ".repeat(12);
        let first_paragraph = format!("{hook} {filler}");
        assert!(count_prose_words(&first_paragraph) > 36);
        let atmosphere = "С берега слышны чайки. Пахнет соленой водой и смолой.";
        let intro = format!("{first_paragraph}\n\n{atmosphere}");
        let post = render_short_start("Шлюз", &intro, 1_766_258_400_000, false);
        assert!(post.main_html.contains(hook));
        assert!(post.prose_words <= BUDGET_START_WORDS);
        assert!(post.visible_chars <= BUDGET_TURN_CHARS);
        assert!(decode_visible_text(&post.main_html).encode_utf16().count() <= 1024);
        let (lead, rest) = opening_prose(&intro);
        assert!(lead.starts_with(hook));
        assert_ne!(rest, "");
        assert_clean_ru_typography(&post.main_html);
    }

    #[test]
    fn single_newline_two_line_hook_first_intro_keeps_leading_hook() {
        let hook =
            "Вода затопила шлюз. Сторож зовет на помощь: осмотрите запор, чтобы открыть сток.";
        let filler = "Ветер поднимает брызги у причала. ".repeat(12);
        let intro = format!("{hook}\n{filler}С берега слышны чайки.");
        let post = render_short_start("Шлюз", &intro, 1_766_258_400_000, false);
        assert!(post.main_html.contains(hook));
        assert!(post.prose_words <= BUDGET_START_WORDS);
        assert!(post.visible_chars <= BUDGET_TURN_CHARS);
        let (lead, rest) = opening_prose(&intro);
        assert!(lead.starts_with(hook));
        assert_ne!(rest, "");
        assert_clean_ru_typography(&post.main_html);
    }

    #[test]
    fn separator_paragraph_is_skipped_and_hook_survives() {
        let hook =
            "Вода затопила шлюз. Сторож зовет на помощь: осмотрите запор, чтобы открыть сток.";
        let intro = format!("---\n\n{hook}");
        assert_eq!(count_prose_words("---"), 0);
        let post = render_short_start("Шлюз", &intro, 1_000, false);
        assert!(post.main_html.contains(hook));
        assert!(!post.main_html.contains("Осмотритесь"));
        let (lead, rest) = opening_prose(&intro);
        assert_eq!(lead, hook);
        assert_eq!(rest, "");
        let wrapped = "Сторож зовет\nна помощь.";
        assert_eq!(
            opening_prose(wrapped),
            ("Сторож зовет на помощь.".to_owned(), String::new())
        );
    }

    #[test]
    fn trailing_quoted_question_suppresses_duplicate_action_prompt() {
        assert!(ends_with_question("Кто первым бросится к лебедке?»"));
        assert!(ends_with_question("Куда двинетесь? "));
        assert!(ends_with_question("Что делаете?!"));
        assert!(!ends_with_question("Вода затопила шлюз."));
        let intro = "Створка шлюза дрожит. Кто первым бросится к лебедке?»";
        let post = render_short_start("Шлюз", intro, 1_000, true);
        assert!(post.main_html.contains("Кто первым бросится к лебедке?"));
        assert!(!post.main_html.contains("Что делаете?"));
        assert_eq!(post.main_html.matches('?').count(), 1);
        assert_clean_ru_typography(&post.main_html);
    }

    #[test]
    fn partial_success_and_failure_snapshots_stay_within_520() {
        let mut partial = base_resolution();
        partial.narration =
            "Мост трещит. Торин удержал цепь, но Финн срывается. Чем вытащите Финна?".into();
        partial.roll_summaries = vec!["Торин: 1d20+3 [11] = 14 vs DC 15 (Успех с ценой)".into()];
        partial.state_changes = vec!["Торин потерял 2 HP.".into()];
        let out = render_short_resolution(&partial, false);
        assert_eq!(out.kind, ShortPostKind::TurnOutcome);
        assert!(out.journal_html.is_none());
        assert!(out.prose_words <= 35);
        assert!(out.visible_chars <= 520);
        assert!(out.main_html.contains("против 15"));
        assert!(out.main_html.contains("Торин потерял 2 HP."));
        assert_eq!(out.main_html.matches("Чем вытащите Финна?").count(), 1);
        assert_clean_ru_typography(&out.main_html);

        let mut failure = base_resolution();
        failure.narration = "Замок не поддался, щелчок разбудил сторожа.".into();
        failure.roll_summaries = vec!["Лира: 1d20+2 [4] = 6 vs DC 14 (Провал)".into()];
        failure.state_changes = vec!["Тревога выросла на 1.".into()];
        let fail_out = render_short_resolution(&failure, true);
        assert!(fail_out.visible_chars <= 520);
        assert!(fail_out.main_html.contains("Напишите действие."));
        assert_clean_ru_typography(&fail_out.main_html);
    }

    #[test]
    fn three_rolls_and_six_line_combat_overflow_emit_journal_and_keep_cost() {
        let mut three_rolls = base_resolution();
        three_rolls.narration = "Отряд врывается в галерею.".into();
        three_rolls.roll_summaries = vec![
            "Торин: 1d20+4 [12] = 16 vs DC 13 (Успех)".into(),
            "Лира: 1d20+5 [14] = 19 vs DC 15 (Успех)".into(),
            "Бран: 1d20+1 [8] = 9 vs DC 12 (Провал)".into(),
        ];
        let out3 = render_short_resolution(&three_rolls, false);
        assert!(out3.visible_chars <= 520);
        assert_clean_ru_typography(&out3.main_html);

        let mut combat = base_resolution();
        combat.urgent_combat = true;
        combat.narration =
            "Огр срывается с цепи и замахивается дубиной по всей линии отряда.".into();
        combat.roll_summaries = vec![
            "Торин: 1d20+5 [13] = 18 vs DC 14 (Успех)".into(),
            "Торин урон: 1d8+3 [7] = 10".into(),
            "Лира: 1d20+4 [10] = 14 vs DC 14 (Успех)".into(),
            "Лира урон: 1d6+2 [5] = 7".into(),
            "Бран: 1d20+3 [4] = 7 vs DC 14 (Провал)".into(),
            "Огр атака: 1d20+6 [15] = 21 vs DC 15 (Успех)".into(),
        ];
        combat.state_changes = vec!["Бран получил 8 урона HP.".into()];
        let out_combat = render_short_resolution(&combat, false);
        assert_eq!(out_combat.kind, ShortPostKind::UrgentCombat);
        assert!(out_combat.visible_chars <= 380);
        assert!(out_combat.journal_html.is_some());
        assert!(out_combat.main_html.contains("Бран получил 8 урона HP."));
        let journal = out_combat.journal_html.unwrap();
        assert!(journal.contains("Журнал хода"));
        assert!(journal.contains("Огр атака"));
        assert_clean_ru_typography(&out_combat.main_html);
        assert_clean_ru_typography(&journal);
    }

    #[test]
    fn opus_regressions_alert_200_journal_4096_truncated_tail_and_pagination_prefix() {
        let max_rec = PublicTurnRecord {
            id: "a".repeat(40),
            campaign_id: CampaignId("camp-1".into()),
            turn_number: 9,
            public_narration: "Очень длинный рассказ хода для проверки обрезки уведомления. "
                .repeat(10),
            next_scene_intro: None,
            roll_summaries: Vec::new(),
            state_changes: Vec::new(),
            is_campaign_finished: false,
            created_at_ms: 1,
        };
        let alert = build_alert_excerpt(&max_rec, Some(&"b".repeat(32)));
        assert!(
            alert.chars().count() <= MAX_ALERT_TEXT_CHARS,
            "alert exceeded 200 chars: {}",
            alert.chars().count()
        );

        let many_rolls: Vec<String> = (0..200)
            .map(|i| format!("Герой{i} · 1d20+3 [12] = 15 против 14 · успех"))
            .collect();
        let journal = build_journal_html(&many_rolls, &["Финальная цена -3 HP.".into()]);
        assert!(utf16_len(&journal) <= MAX_JOURNAL_UTF16);
        assert!(journal.contains("Подробности"));

        // Truncated tail without terminal punctuation must be dropped cleanly.
        let sents = split_sentences("Торин бьет точно. Огр рычит и падает на");
        assert_eq!(sents, vec!["Торин бьет точно."]);

        // Pagination buttons use `dp:` so DM edits never overwrite the main card (`dt:`).
        let kb = details_pagination_keyboard("abc", 1, 3).unwrap();
        for row in kb.inline_keyboard {
            for btn in row {
                if let teloxide::types::InlineKeyboardButtonKind::CallbackData(d) = btn.kind {
                    assert!(d.starts_with(CB_PREFIX_DETAILS_PAGE));
                    assert!(d.len() <= 64);
                }
            }
        }
        // False-positive substring guard for harm heuristic.
        assert!(!is_harm_or_cost_line("Сцена сейчас тихая, он упал духом."));
        assert!(is_harm_or_cost_line("Бран потерял 4 HP."));
        assert!(is_harm_or_cost_line("Сработала тревога 2/4."));
    }

    #[test]
    fn verbose_narration_and_llm_failure_never_cut_mid_sentence() {
        let mut verbose = base_resolution();
        let sentence = "Ветер свистит между холодными арками старого моста и поднимает пыль. ";
        verbose.narration = sentence.repeat(20);
        verbose.state_changes = vec!["Тревога 2/4.".into()];
        let out = render_short_resolution(&verbose, false);
        assert!(out.prose_words <= 35);
        assert!(out.visible_chars <= 520);
        assert!(out.main_html.contains("Ветер свистит"));
        assert!(out.main_html.contains("моста и поднимает пыль."));

        let mut llm_fail = base_resolution();
        llm_fail.narration =
            "Мастер временно не отвечает, поэтому итог хода зафиксирован автоматически.".into();
        let fail_out = render_short_resolution(&llm_fail, false);
        assert!(fail_out.visible_chars <= 520);
        assert!(!fail_out.main_html.contains("prompt_seed"));
        assert!(!fail_out.main_html.contains("bridge-scene"));
        assert_clean_ru_typography(&fail_out.main_html);
    }

    #[test]
    fn vote_pause_and_finale_cards_match_budgets_and_terminal_rules() {
        let mut vote = base_resolution();
        vote.narration = "Впереди две двери и тихий гул снизу.".into();
        vote.next_window = Some(sample_window(
            WindowKind::Vote,
            Some(VoteWindowState {
                prompt: "Куда пойдете?".into(),
                options: vec![
                    VoteOption {
                        id: "dock".into(),
                        label: "К пристани".into(),
                    },
                    VoteOption {
                        id: "crypt".into(),
                        label: "К склепу".into(),
                    },
                ],
                votes: BTreeMap::new(),
                tie_breaker: TieBreaker::CaptainThenRandom,
                extended_once: false,
                resolved_winner: None,
            }),
        ));
        let v_out = render_short_resolution(&vote, false);
        assert_eq!(v_out.kind, ShortPostKind::Vote);
        assert!(v_out.visible_chars <= 520);
        assert!(v_out.main_html.contains("К пристани"));
        assert!(v_out.main_html.contains("капитан"));
        assert!(!v_out.main_html.contains("Что делаете?"));

        let mut pause = base_resolution();
        pause.next_window = None;
        pause.narration = "Время вышло без заявок. Партия на паузе.".into();
        let p_out = render_short_resolution(&pause, false);
        assert_eq!(p_out.kind, ShortPostKind::Pause);
        assert!(p_out.visible_chars <= 380);
        assert!(p_out.main_html.contains("/resume"));
        assert!(!p_out.main_html.contains("Что делаете?"));

        let mut tpk = base_resolution();
        tpk.next_window = None;
        tpk.is_campaign_finished = true;
        tpk.narration = "Все герои пали без сознания в зале культа. Приключение завершено.".into();
        let t_out = render_short_resolution(&tpk, false);
        assert_eq!(t_out.kind, ShortPostKind::Finale);
        assert!(t_out.prose_words <= 60);
        assert!(t_out.visible_chars <= 700);
        assert!(t_out.main_html.contains("/export"));
        assert!(!t_out.main_html.contains("Что делаете?"));
        assert_clean_ru_typography(&t_out.main_html);
    }

    #[test]
    fn group_details_auth_handles_non_forum_general_topic_and_inaccessible() {
        // Non-forum supergroup reply: `is_topic_message == false` with non-empty thread_id maps to None.
        assert_eq!(normalize_thread_for_campaign(false, Some(555)), None);
        // General topic in a forum supergroup: thread_id <= 1 maps to None.
        assert_eq!(normalize_thread_for_campaign(true, Some(1)), None);
        // Real forum topic: preserved.
        assert_eq!(normalize_thread_for_campaign(true, Some(42)), Some(42));

        // Regular message matching General / non-forum campaign (requires member).
        assert_eq!(
            check_group_details_access(
                -1001,
                normalize_thread_for_campaign(false, Some(555)),
                true,
                -1001,
                None,
                true
            ),
            GroupDetailsAccess::Allowed
        );
        assert_eq!(
            check_group_details_access(
                -1001,
                normalize_thread_for_campaign(false, Some(555)),
                true,
                -1001,
                None,
                false
            ),
            GroupDetailsAccess::NotMember
        );
        // Regular message matching forum topic 42 (requires member).
        assert_eq!(
            check_group_details_access(
                -1001,
                normalize_thread_for_campaign(true, Some(42)),
                true,
                -1001,
                Some(42),
                true
            ),
            GroupDetailsAccess::Allowed
        );
        // Foreign forum topic rejected.
        assert_eq!(
            check_group_details_access(
                -1001,
                normalize_thread_for_campaign(true, Some(99)),
                true,
                -1001,
                Some(42),
                true
            ),
            GroupDetailsAccess::WrongTopic
        );
        // Inaccessible (e.g. ephemeral pagination) requires chat match + campaign member.
        assert_eq!(
            check_group_details_access(-1001, None, false, -1001, Some(42), true),
            GroupDetailsAccess::Allowed
        );
        assert_eq!(
            check_group_details_access(-1001, None, false, -1001, Some(42), false),
            GroupDetailsAccess::NotMember
        );
        assert_eq!(
            check_group_details_access(-9999, None, false, -1001, Some(42), true),
            GroupDetailsAccess::WrongTopic
        );
    }

    #[test]
    fn carbon_c2_c3_c4_regressions_single_question_dedup_and_vote_clamp() {
        // C2: 14-word trailing DM narrator question must not produce two '?' in one card.
        let mut long_q = base_resolution();
        long_q.narration = "Створка шлюза дрожит под напором воды. \
            Кто первым бросится к лебедке пока железная цепь еще держит настил над черной пропастью?"
            .into();
        let q_out = render_short_resolution(&long_q, false);
        assert_eq!(
            q_out.main_html.matches('?').count(),
            1,
            "expected single question in: {}",
            q_out.main_html
        );
        assert!(q_out.main_html.contains("Что делаете?"));
        assert_clean_ru_typography(&q_out.main_html);

        // C2: mid-paragraph non-quoted narrator question is also stripped from prose.
        let mut mid_q = base_resolution();
        mid_q.narration = "Дверь трещит. Вы уверены что удержите ее? Пыль сыплется с балок.".into();
        let mid_out = render_short_resolution(&mid_q, false);
        assert_eq!(mid_out.main_html.matches('?').count(), 1);

        // C3: Pause deduplicates /resume and Finale deduplicates trailing "Приключение завершено.".
        let mut pause = base_resolution();
        pause.next_window = None;
        pause.narration =
            "Время вышло без заявок. Партия на паузе. Вернуться в игру командой /resume. Начать заново командой /new_oneshot."
                .into();
        let p_out = render_short_resolution(&pause, false);
        assert_eq!(p_out.main_html.matches("/resume").count(), 1);
        assert!(!p_out.main_html.contains("/new_oneshot"));

        let mut finale = base_resolution();
        finale.next_window = None;
        finale.is_campaign_finished = true;
        finale.narration = "Все герои спасли город. Приключение завершено.".into();
        let f_out = render_short_resolution(&finale, false);
        assert_eq!(f_out.main_html.matches("Приключение завершено").count(), 1);

        // C4: 5 verbose 80-char vote labels + 95-char nearest_counter stay within 520 visible chars.
        let mut verbose_vote = base_resolution();
        verbose_vote.narration =
            "Перед отрядом открываются пять длинных проходов под сводами.".into();
        verbose_vote.nearest_counter = Some(
            "Счетчик древнего ритуала приближается к полной активации башни и обрушению главного зала 5/6"
                .into(),
        );
        verbose_vote.next_window = Some(sample_window(
            WindowKind::Vote,
            Some(VoteWindowState {
                prompt: "Куда пойдете?".into(),
                options: (1..=5)
                    .map(|i| VoteOption {
                        id: format!("opt-{i}"),
                        label: format!(
                            "Очень длинный маршрут номер {i} через затопленный коридор и старую галерею с ловушками"
                        ),
                    })
                    .collect(),
                votes: BTreeMap::new(),
                tie_breaker: TieBreaker::Random,
                extended_once: false,
                resolved_winner: None,
            }),
        ));
        let v_out = render_short_resolution(&verbose_vote, false);
        assert_eq!(v_out.kind, ShortPostKind::Vote);
        assert!(
            v_out.visible_chars <= 520,
            "vote card exceeded 520 chars: {} -> {}",
            v_out.visible_chars,
            v_out.main_html
        );
        assert!(
            v_out
                .main_html
                .contains("Маршруты показаны на кнопках ниже.")
        );
        assert_clean_ru_typography(&v_out.main_html);
    }

    #[test]
    fn details_pagination_handles_multi_page_records_and_64b_callbacks() {
        let long_id = dnd_storage::turn_record_id(&WindowId("x".repeat(120)));
        let record = PublicTurnRecord {
            id: long_id.clone(),
            campaign_id: CampaignId("camp-1".into()),
            turn_number: 4,
            public_narration: "Отряд осторожно спускается по винтовой лестнице. ".repeat(110),
            next_scene_intro: Some("Внизу горит жаровня.".into()),
            roll_summaries: vec!["Торин: 1d20+3 [15] = 18 vs DC 13 (Успех)".into()],
            state_changes: vec!["Найдена медная печать.".into()],
            is_campaign_finished: false,
            created_at_ms: 1000,
        };
        let pages = render_turn_details_pages(&record);
        assert!(pages.len() >= 3, "expected 3+ pages, got {}", pages.len());
        for page in &pages {
            assert!(count_visible_chars(page) <= DETAILS_PAGE_MAX_CHARS + 80);
            assert_clean_ru_typography(page);
        }
        let kb = details_pagination_keyboard(&long_id, 1, pages.len()).unwrap();
        for row in kb.inline_keyboard {
            for btn in row {
                if let teloxide::types::InlineKeyboardButtonKind::CallbackData(data) = btn.kind {
                    assert!(data.len() <= 64, "callback_data too long: {}", data.len());
                }
            }
        }
    }

    fn finale_res(outcome: Option<&str>, tone: CampaignTone) -> WindowResolution {
        let mut res = base_resolution();
        res.next_window = None;
        res.is_campaign_finished = true;
        res.narration = "Отряд дошел до последнего зала. Все решилось одним броском.".into();
        res.finish_outcome = outcome.map(str::to_owned);
        res.campaign_tone = tone;
        res
    }

    #[test]
    fn finale_headings_follow_outcome() {
        for (outcome, expected) in [
            ("pyrrhic", "<b>Пиррова победа</b>"),
            ("dark_twist", "<b>Мрачная развязка</b>"),
            ("defeat", "<b>Поражение</b>"),
            ("tpk", "<b>Гибель отряда</b>"),
            ("victory", "<b>Приключение завершено</b>"),
        ] {
            assert_eq!(crate::render::finale_heading_html(Some(outcome)), expected);
            let out =
                render_short_resolution(&finale_res(Some(outcome), CampaignTone::Grim), false);
            assert!(out.main_html.starts_with(expected), "{}", out.main_html);
            assert_clean_ru_typography(&out.main_html);
        }
        assert_eq!(
            crate::render::finale_heading_html(None),
            "<b>Приключение завершено</b>"
        );
    }

    #[test]
    fn classic_finale_discovery_line_fits_budget_and_is_absent_in_dark_tones() {
        let hint = "Жестче: «Мрачный» / «Без пощады» в /new_oneshot.";
        let classic = render_short_resolution(&finale_res(None, CampaignTone::Classic), false);
        assert!(classic.main_html.contains(hint));
        assert!(classic.main_html.contains("/export"));
        assert!(classic.visible_chars <= 700);
        assert_clean_ru_typography(&classic.main_html);

        for tone in [CampaignTone::Grim, CampaignTone::Brutal] {
            let out = render_short_resolution(&finale_res(Some("dark_twist"), tone), false);
            assert!(!out.main_html.contains("Жестче"));
            assert!(out.main_html.contains("/export"));
        }
        for outcome in ["defeat", "tpk", "retreat", "pyrrhic", "dark_twist"] {
            let out =
                render_short_resolution(&finale_res(Some(outcome), CampaignTone::Classic), false);
            assert!(!out.main_html.contains("Жестче"), "{outcome}");
            assert!(out.main_html.contains("/export"));
        }

        let mut long = finale_res(Some("victory"), CampaignTone::Classic);
        long.narration =
            "Ветер свистит между холодными арками старого моста и поднимает пыль. ".repeat(30);
        long.state_changes = vec!["Бран потерял 4 HP.".into(), "Тревога 3/4.".into()];
        long.roll_summaries = (0..6)
            .map(|i| format!("Герой{i}: 1d20+3 [12] = 15 vs DC 14 (Успех)"))
            .collect();
        let out = render_short_resolution(&long, false);
        assert!(out.visible_chars <= 700, "{}", out.visible_chars);
        assert!(out.prose_words <= 60);
    }

    #[test]
    fn start_card_tone_badge_only_for_non_classic_and_within_budget() {
        let intro =
            "На пристани туман. У причала скрипит старая баржа с чужой печатью. Куда двинетесь?";
        let classic = render_short_start_with_tone(
            "Пепельный рассвет",
            intro,
            1_766_258_400_000,
            false,
            CampaignTone::Classic,
        );
        assert!(!classic.main_html.contains("Режим:"));
        let grim = render_short_start_with_tone(
            "Пепельный рассвет",
            intro,
            1_766_258_400_000,
            false,
            CampaignTone::Grim,
        );
        assert!(grim.main_html.contains("Режим: <i>Мрачный</i>"));
        let brutal = render_short_start_with_tone(
            "Пепельный рассвет",
            intro,
            1_766_258_400_000,
            true,
            CampaignTone::Brutal,
        );
        assert!(brutal.main_html.contains("Режим: <i>Без пощады</i>"));
        for post in [&classic, &grim, &brutal] {
            assert!(post.visible_chars <= 520);
            assert_clean_ru_typography(&post.main_html);
        }
    }
}
