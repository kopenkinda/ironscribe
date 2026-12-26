//! Pure Telegram HTML/Markdown formatters, message chunking, and static welcome/rules copy.

use std::collections::HashMap;
use std::fmt::Write as _;

use dnd_domain::memory::{EntryKind, EpisodeSummary, EpistemicStatus};
use dnd_domain::model::{Ability, CampaignTone, CharacterSheet, Condition, ItemStatus, UserId};
use dnd_domain::scenario::{ScenarioGraph, SceneId};
use dnd_domain::window::{ActionWindow, PlayerSlotState, StakesProposal, WindowKind};
use dnd_engine::coordinator::{EngineError, WindowResolution};
use dnd_map::GridMap;
use dnd_rules::pregens::PregenArchetype;
use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup};

use crate::bot::{MAX_STATUS_PREVIEW_CHARS, TELEGRAM_MAX_UTF16, now_ms};
use crate::target::strip_html_tags;

pub(crate) const WELCOME_GROUP: &str = concat!(
    "<b>Привет! Я Ironscribe, ведущий для вашей игры в D&amp;D прямо в Telegram.</b>\n\n",
    "Я не читаю обычную переписку в чате и не влезаю в обсуждения. ",
    "Отвечаю только на команды и на реплаи прямо к моим сообщениям.\n\n",
    "<b>Как начать:</b>\n",
    "1. Запустите короткое приключение командой /new_oneshot.\n",
    "2. Выберите героя кнопкой под сценой или командой /join.\n",
    "3. Чтобы походить, ответьте реплаем на сообщение мастера.\n\n",
    "Полные правила игры и список всех команд: /rules",
);

pub(crate) const WELCOME_PRIVATE: &str = concat!(
    "<b>Привет! Я Ironscribe, ИИ-ведущий для игры в D&amp;D прямо в Telegram.</b>\n\n",
    "Здесь, в личных сообщениях, можно играть в одиночку: просто пишите, что делает ваш герой, ",
    "отвечать реплаем не обязательно.\n\n",
    "<b>Как начать:</b>\n",
    "1. Нажмите <b>«▶️ Быстрый старт»</b> ниже, чтобы сразу открыть первую сцену без ожидания, или запустите /new_oneshot для своей темы.\n",
    "2. Выберите класс героя кнопкой под сценой или командой /join.\n",
    "3. Напишите действие героя, подтвердите ставки и бросьте кубик кнопкой.\n\n",
    "Чтобы играть с друзьями, добавьте меня в групповой чат. Полные правила: /rules",
);

pub(crate) const GROUP_JOIN_WELCOME: &str = concat!(
    "<b>Привет! Я Ironscribe, ведущий для вашей партии в D&amp;D прямо в этом чате.</b>\n\n",
    "Я не читаю вашу обычную переписку и не мешаю обсуждать планы (включен режим приватности). ",
    "Включаюсь только по командам и когда вы отвечаете реплаем прямо на мое сообщение.\n\n",
    "<b>Права администратора не нужны:</b> бот сам умеет убирать свои служебные сообщения (/cleanup). ",
    "В группах с топиками просто запустите /new_oneshot в нужном топике (или перенесите игру командой /topic).\n\n",
    "<b>С чего начать:</b>\n",
    "1. Нажмите <b>«▶️ Быстрый старт»</b> ниже для мгновенного старта без ожидания или введите /new_oneshot.\n",
    "2. Каждый участник выбирает героя кнопкой под сценой (или командой /join).\n",
    "3. Чтобы заявить действие, ответьте реплаем на сцену и напишите, что делает ваш герой.\n\n",
    "Подробные правила и все команды всегда доступны по кнопке ниже или через /rules.",
);

pub(crate) const RULES_GUIDE: &str = concat!(
    "<b>Как играть с Ironscribe</b>\n\n",
    "<b>1. Как проходит ход</b>\n",
    "Мастер описывает сцену и спрашивает: «Что делаете?». ",
    "В группе обсуждайте план как обычно, бот не мешает; когда решили, ответьте <b>реплаем на сообщение мастера</b>. ",
    "В личных сообщениях можно просто написать действие без реплая.\n\n",
    "<b>2. Ставки, характеристики и честные кубики</b>\n",
    "Сначала бот покажет, как понял ваше действие, формулу броска, сложность (DC) и чем грозит неудача. ",
    "Характеристики героя (СИЛ, ЛОВ, ТЕЛ, ИНТ, МДР, ХАР), владения, предметы и состояния автоматически учитываются в броске; ",
    "HP показывает здоровье героя (при 0 HP герой теряет сознание, пока союзники не помогут), AC показывает защиту от атак. ",
    "Нажмите <b>«🎲 Рискнуть»</b> для броска (или <b>«🛡 Безопасно»</b>, чтобы пройти без броска, если предложен безопасный вариант). ",
    "Кубик бросает сам бот, без подкруток. Если передумали до броска, просто отредактируйте свое сообщение.\n\n",
    "<b>3. Если кто-то занят</b>\n",
    "У каждого хода есть срок (обычно 12 часов). Если все активные игроки сходили, ход закрывается раньше. ",
    "Если кто-то не успел, история идет дальше, а герой не получает штрафов и не погибает. ",
    "Можно написать /pause, чтобы спокойно отойти, а потом /resume (бот кратко расскажет, что произошло без вас).\n\n",
    "<b>4. Общие решения</b>\n",
    "Когда группе нужно выбрать один путь, бот запускает голосование кнопками. ",
    "Те, кто сейчас молчит, не тормозят выбор.\n\n",
    "<b>Команды в чате:</b>\n",
    "/new_oneshot (начать новое приключение; режимы «Классика», «Мрачный» и «Без пощады» выбираются кнопками или словом в начале, например /new_oneshot мрачный детектив; /new_oneshot старт: готовое приключение без генерации)\n",
    "/join (выбрать класс героя или /join маг)\n",
    "/hero (карточка вашего героя: HP, AC, характеристики, снаряжение)\n",
    "/rest (устроить короткий или долгий привал отряда)\n",
    "/rename (переименовать вашего героя)\n",
    "/rules (показать эти правила)\n",
    "/status (кто уже сходил и сколько времени осталось)\n",
    "/summary (короткая сводка прошлых событий и улик)\n",
    "/map (показать карту текущей сцены)\n",
    "/pause и /resume (поставить героя на паузу и вернуться)\n",
    "/extend (продлить срок хода еще на 6 часов)\n",
    "/export (скачать историю партии файлом)\n",
    "/cleanup (настроить автоуборку служебных сообщений бота)\n",
    "/topic (привязать игру к текущему топику форума)\n",
    "/changelog (последние обновления бота)",
);

pub(crate) const INFO_RULES_CALLBACK: &str = "info:rules";
pub(crate) const INFO_NEW_PICKER_CALLBACK: &str = "info:new";

pub(crate) fn welcome_keyboard(donate_url: Option<&str>) -> InlineKeyboardMarkup {
    let mut rows = vec![
        vec![
            InlineKeyboardButton::callback("▶️ Быстрый старт", "fmt:0:c"),
            InlineKeyboardButton::callback("🎲 Свое приключение", INFO_NEW_PICKER_CALLBACK),
        ],
        vec![InlineKeyboardButton::callback(
            "Правила и как играть",
            INFO_RULES_CALLBACK,
        )],
    ];
    if let Some(url) = donate_url.and_then(|u| reqwest::Url::parse(u).ok()) {
        rows.push(vec![InlineKeyboardButton::url("Поддержать бота", url)]);
    }
    InlineKeyboardMarkup::new(rows)
}

pub(crate) fn rules_guide_html(donate_url: Option<&str>) -> String {
    match donate_url {
        Some(url) => format!(
            "{RULES_GUIDE}\n\nПомочь оплатить работу ИИ: <a href=\"{0}\">{0}</a>",
            escape_html(url)
        ),
        None => RULES_GUIDE.to_owned(),
    }
}

pub(crate) fn sanitize_donate_url(raw: Option<String>) -> Option<String> {
    let trimmed = raw?.trim().to_owned();
    let parsed = reqwest::Url::parse(&trimmed).ok()?;
    matches!(parsed.scheme(), "https" | "http").then(|| parsed.to_string())
}

pub(crate) fn extract_natural_d20(roll: &dnd_domain::dice::RollResult) -> Option<u8> {
    roll.natural_d20().and_then(|v| u8::try_from(v).ok())
}

pub(crate) fn friendly_error_message(err: &str) -> &'static str {
    if err.contains("llm:") || err.contains("provider") || err.contains("truncated") {
        "ИИ-мастер временно не смог ответить. Попробуйте еще раз чуть позже."
    } else if err.contains("not a member") {
        "Вы еще не в партии. Нажмите кнопку героя или введите /join."
    } else if err.contains("window is not open") || err.contains("no open") {
        "Этот ход уже закрыт или обновлен. Проверьте /status."
    } else if err.contains("current oneshot changed") {
        "Партия или ход уже изменились. Проверьте /status."
    } else if err.contains("oneshot is still resolving") {
        "Мастер еще подводит итог текущего хода. Дождитесь ответа."
    } else if err.contains("only a campaign DM") {
        "Это действие доступно только ведущему партии."
    } else if err.contains("paused") {
        "Ваш герой сейчас на паузе. Вернуться: /resume."
    } else if err.contains("scenario generation is already in progress") {
        "Приключение уже генерируется для этого чата, подождите несколько секунд."
    } else if err.contains("scenario generation failed") {
        "Не удалось собрать корректное приключение. Активная партия не затронута. Попробуйте еще раз или запустите /new_oneshot старт."
    } else if err.contains("already locked") {
        "Бросок по этому действию уже зафиксирован. Посмотрите /status, кого еще ждет партия, или дождитесь итога."
    } else if err.contains("no action recorded") {
        "Заявка обновилась или не найдена. Подтвердите свежую карточку ставок или отправьте действие заново."
    } else if err.contains("roll required") {
        "Для этого действия требуется бросок кубика или выбор безопасного варианта."
    } else if err.contains("hero name must be") {
        "Имя героя должно быть от 2 до 32 символов."
    } else {
        "Не удалось выполнить действие. Проверьте /status и попробуйте еще раз."
    }
}

pub(crate) fn v012_callback_alert(err: &EngineError) -> String {
    match err {
        EngineError::InvalidToolArgs(msg) => {
            let trimmed = msg.trim();
            let mut chars = trimmed.chars();
            match chars.next() {
                Some(first) => {
                    let mut out: String = first.to_uppercase().collect();
                    out.push_str(chars.as_str());
                    out.chars().take(190).collect()
                }
                None => "Не удалось выполнить действие.".to_owned(),
            }
        }
        other => friendly_error_message(&other.to_string()).to_owned(),
    }
}

pub(crate) fn is_billing_exhausted_str(err: &str) -> bool {
    err.contains("billing or quota exhausted")
}

pub(crate) fn format_billing_exhausted_html(
    donate_url: Option<&str>,
    has_admin_alert: bool,
) -> String {
    match donate_url {
        Some(url) => format!(
            "У ИИ-мастера закончились средства на работу ИИ. Ход не потерян, попробуйте чуть позже.\n\n\
             Помочь оплатить работу ИИ: <a href=\"{0}\">{0}</a>",
            escape_html(url)
        ),
        None if has_admin_alert => {
            "У ИИ-мастера закончились средства на работу ИИ. Ход не потерян, администратор уже уведомлен."
                .to_owned()
        }
        None => {
            "У ИИ-мастера закончились средства на работу ИИ. Ход не потерян, попробуйте чуть позже."
                .to_owned()
        }
    }
}

pub(crate) fn truncate_preview(text: &str, max_chars: usize) -> String {
    let trimmed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if trimmed.chars().count() <= max_chars {
        return trimmed;
    }
    let keep = max_chars.saturating_sub(3);
    let mut out = String::with_capacity(keep + 3);
    out.extend(trimmed.chars().take(keep));
    out.push_str("...");
    out
}

#[must_use]
pub fn escape_html(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[must_use]
pub fn utf16_len(input: &str) -> usize {
    input.encode_utf16().count()
}

/// Split plain text / Markdown lines so every chunk fits within `max_utf16` UTF-16 code units
/// (Telegram's 4096 UTF-16 limit). Never slices inside a UTF-8 codepoint.
#[must_use]
pub fn chunk_message(text: &str, max_utf16: usize) -> Vec<String> {
    let max = max_utf16.max(2);
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_u16 = 0usize;

    for line in text.split('\n') {
        let line_u16 = utf16_len(line);
        if line_u16 <= max {
            let extra = usize::from(!current.is_empty());
            if !current.is_empty() && current_u16 + extra + line_u16 > max {
                chunks.push(std::mem::take(&mut current));
                current_u16 = 0;
            }
            if !current.is_empty() {
                current.push('\n');
                current_u16 += 1;
            }
            current.push_str(line);
            current_u16 += line_u16;
            continue;
        }
        if !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
            current_u16 = 0;
        }
        let mut rest = line;
        while !rest.is_empty() {
            let mut acc = 0usize;
            let mut cut_byte = 0usize;
            let mut last_ws_byte = None;
            for (idx, ch) in rest.char_indices() {
                let ch_u16 = ch.len_utf16();
                if acc + ch_u16 > max {
                    break;
                }
                acc += ch_u16;
                cut_byte = idx + ch.len_utf8();
                if ch.is_whitespace() {
                    last_ws_byte = Some(cut_byte);
                }
            }
            if cut_byte == 0 {
                // Guarantee forward progress even if `max` were smaller than one surrogate pair.
                cut_byte = rest.chars().next().map_or(rest.len(), char::len_utf8);
            } else if cut_byte < rest.len()
                && let Some(ws) = last_ws_byte
                && ws * 2 >= cut_byte
            {
                cut_byte = ws;
            }
            let part = rest[..cut_byte].trim_end();
            if !part.is_empty() {
                chunks.push(part.to_owned());
            }
            rest = rest[cut_byte..].trim_start();
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Chunk raw DM Markdown BEFORE HTML rendering so `<b>`/`<i>`/`<code>` tags and HTML entities
/// are never torn across message boundaries, while staying within `max_utf16` UTF-16 units.
#[must_use]
pub fn render_dm_html_chunks(markdown: &str, max_utf16: usize) -> Vec<String> {
    fn render_bounded(raw: &str, max_utf16: usize, budget: usize, out: &mut Vec<String>) {
        let html = render_dm_html(raw);
        if utf16_len(&html) <= max_utf16 || budget <= 16 {
            if !html.trim().is_empty() {
                out.push(html);
            }
            return;
        }
        let next_budget = (budget / 2).max(16);
        let sub = chunk_message(raw, next_budget);
        if sub.len() <= 1 {
            if !html.trim().is_empty() {
                out.push(html);
            }
            return;
        }
        for piece in sub {
            render_bounded(&piece, max_utf16, next_budget, out);
        }
    }

    let raw_budget = (max_utf16.saturating_mul(3) / 4)
        .max(64)
        .min(max_utf16.max(16));
    let mut rendered_blocks = Vec::new();
    for raw_chunk in chunk_message(markdown, raw_budget) {
        render_bounded(&raw_chunk, max_utf16, raw_budget, &mut rendered_blocks);
    }
    pack_html_blocks(&rendered_blocks, max_utf16)
}

/// Pack already-balanced HTML blocks separated by newlines without cutting inside any block's tags.
#[must_use]
pub(crate) fn pack_html_blocks(blocks: &[String], max_utf16: usize) -> Vec<String> {
    let max = max_utf16.max(2);
    let mut out = Vec::new();
    let mut current = String::new();
    let mut current_u16 = 0usize;

    for block in blocks {
        if block.trim().is_empty() {
            continue;
        }
        let block_u16 = utf16_len(block);
        if block_u16 <= max {
            let extra = usize::from(!current.is_empty());
            if !current.is_empty() && current_u16 + extra + block_u16 > max {
                if current.trim().is_empty() {
                    current.clear();
                } else {
                    out.push(std::mem::take(&mut current));
                }
                current_u16 = 0;
            }
            if !current.is_empty() {
                current.push('\n');
                current_u16 += 1;
            }
            let piece = if current.is_empty() {
                block.trim_start_matches('\n')
            } else {
                block.as_str()
            };
            current.push_str(piece);
            current_u16 += utf16_len(piece);
            continue;
        }
        // Oversized single block: pack line-by-line (each formatted line has balanced tags).
        for line in block.split('\n') {
            if current.is_empty() && line.is_empty() {
                continue;
            }
            let line_u16 = utf16_len(line);
            let extra = usize::from(!current.is_empty());
            if !current.is_empty() && current_u16 + extra + line_u16 > max {
                if current.trim().is_empty() {
                    current.clear();
                } else {
                    out.push(std::mem::take(&mut current));
                }
                current_u16 = 0;
            }
            if line_u16 <= max {
                if !current.is_empty() {
                    current.push('\n');
                    current_u16 += 1;
                }
                current.push_str(line);
                current_u16 += line_u16;
            } else {
                // Extreme fallback for an unbreakable >max line: strip HTML tags and escape plain
                // chunks so Telegram HTML parser never sees a torn tag or entity.
                let plain = strip_html_tags(line);
                let plain_budget = (max / 6).max(16);
                for part in chunk_message(&plain, plain_budget) {
                    let escaped = escape_html(&part);
                    if !escaped.trim().is_empty() {
                        out.push(escaped);
                    }
                }
            }
        }
    }
    if !current.trim().is_empty() {
        out.push(current);
    }
    out
}

pub(crate) fn fmt_msk(ms: u64) -> String {
    let secs = ms.div_euclid(1_000) + 3 * 3_600;
    let days = secs.div_euclid(86_400);
    let time_of_day = secs.rem_euclid(86_400);
    let (h, m) = (time_of_day / 3_600, time_of_day % 3_600 / 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!("{day:02}.{month:02}.{year:04} {h:02}:{m:02} МСК")
}

pub(crate) fn fmt_remaining(deadline_ms: u64, now: u64) -> String {
    let left_s = deadline_ms.saturating_sub(now) / 1_000;
    if left_s == 0 {
        return "время вышло".to_owned();
    }
    let (h, m, s) = (left_s / 3_600, left_s % 3_600 / 60, left_s % 60);
    if h > 0 {
        format!("{h}ч {m}м")
    } else {
        format!("{m}м {s}с")
    }
}

pub(crate) const fn kind_label(kind: WindowKind) -> &'static str {
    match kind {
        WindowKind::Action => "действие",
        WindowKind::Vote => "голосование",
    }
}

pub(crate) fn format_stakes_card(
    hero_name: Option<&str>,
    stakes: &StakesProposal,
    show_safe_option: bool,
) -> String {
    let mut card = match hero_name {
        Some(name) if !name.trim().is_empty() => {
            format!("<b>Ставки · {}</b>\n", escape_html(name))
        }
        _ => "<b>Ставки за действие</b>\n".to_owned(),
    };
    let intent = stakes.understood_intent.trim();
    if !intent.is_empty() {
        let _ = writeln!(card, "Действие: {}", escape_html(intent));
    }
    if let Some(leverage) = stakes.leverage_label.as_deref() {
        let _ = writeln!(card, "Бонус за находчивость: {}", escape_html(leverage));
    }
    if let Some(label) = stakes.check_label.as_deref() {
        let _ = writeln!(card, "Проверка: {}", escape_html(label));
    }
    if stakes.requires_roll() {
        if let Some(formula) = &stakes.formula {
            let formula_html = escape_html(&formula.to_string());
            if let Some(breakdown) = stakes.formula_breakdown.as_deref() {
                let _ = writeln!(
                    card,
                    "Формула: <code>{formula_html}</code> ({})",
                    escape_html(breakdown)
                );
            } else {
                let _ = writeln!(card, "Формула: <code>{formula_html}</code>");
            }
        }
        if let Some(dc) = stakes.dc {
            if let Some(difficulty) = stakes.difficulty_label.as_deref() {
                let _ = writeln!(card, "Цель: DC {dc} ({})", escape_html(difficulty));
            } else {
                let _ = writeln!(card, "Цель: DC {dc}");
            }
        }
        let failure_cost = stakes.failure_cost.trim();
        if !failure_cost.is_empty() {
            let _ = writeln!(card, "При провале: {}", escape_html(failure_cost));
        }
        card.push_str("\nНажмите «Рискнуть», чтобы бросить кубик.");
        if show_safe_option {
            let _ = write!(
                card,
                "\n«Безопасно» (без броска): {}",
                escape_html(stakes.safe_fallback.trim())
            );
        }
    } else {
        card.push_str("\nНажмите «Подтвердить действие», чтобы выполнить его без броска.");
    }
    card
}

pub(crate) fn slot_label(names: &HashMap<UserId, String>, user: UserId) -> String {
    names
        .get(&user)
        .map_or_else(|| format!("Игрок {}", user.0), |n| escape_html(n))
}

pub(crate) fn slot_mention_label(
    names: &HashMap<UserId, String>,
    user: UserId,
    ping: bool,
) -> String {
    let label = slot_label(names, user);
    if ping && user.0 > 0 {
        format!("<a href=\"tg://user?id={}\">{label}</a>", user.0)
    } else {
        label
    }
}

pub(crate) fn vote_option_label(window: &ActionWindow, user: UserId) -> Option<String> {
    let vote = window.vote.as_ref()?;
    let option_id = vote.votes.get(&user)?;
    let label = vote
        .options
        .iter()
        .find(|opt| opt.id == *option_id)
        .map_or(option_id.as_str(), |opt| opt.label.as_str());
    Some(escape_html(label))
}

pub(crate) fn format_scoreboard(window: &ActionWindow, names: &HashMap<UserId, String>) -> String {
    let solo_vote =
        window.kind == WindowKind::Vote && crate::short_post::is_solo_vote(window, false);
    let title = if solo_vote {
        "Выбор маршрута"
    } else if window.kind == WindowKind::Vote {
        "Кто проголосовал"
    } else {
        "Кто сходил"
    };
    let mut out = format!(
        "<b>{title}</b>, срок ответа до {}\n",
        fmt_msk(window.deadline_ms)
    );
    for (user, state) in &window.slots {
        let line = if window.kind == WindowKind::Vote {
            if let PlayerSlotState::Paused { missed_streak } = state {
                format!("на паузе (пропущено: {missed_streak})")
            } else if let Some(choice) = vote_option_label(window, *user) {
                if solo_vote {
                    format!("выбран маршрут: {choice}")
                } else {
                    format!("проголосовал: {choice}")
                }
            } else if solo_vote {
                "ждем выбор".to_string()
            } else {
                "ждем голос".to_string()
            }
        } else {
            match state {
                PlayerSlotState::Pending => "ждем ход".to_string(),
                PlayerSlotState::Paused { missed_streak } => {
                    if *missed_streak > 0 {
                        format!("на паузе (пропущено: {missed_streak})")
                    } else {
                        "на паузе".to_string()
                    }
                }
                PlayerSlotState::ActionRecorded {
                    text,
                    locked_roll,
                    ready,
                    ..
                } => {
                    if let Some(roll) = locked_roll {
                        format!("готово, бросок {}", roll.total)
                    } else if *ready {
                        let preview = escape_html(&public_intent_preview(text));
                        format!("готово: {preview}")
                    } else {
                        "ждет подтверждения".to_owned()
                    }
                }
            }
        };
        let label = slot_label(names, *user);
        let _ = writeln!(out, "{label}: {line}");
    }
    if let Some(vote) = &window.vote {
        let header = if solo_vote {
            "Маршрут"
        } else {
            "Голосование"
        };
        let _ = writeln!(out, "{header}: {}", escape_html(&vote.prompt));
        for option in &vote.options {
            let _ = writeln!(out, "- {}", escape_html(&option.label));
        }
    }
    let _ = writeln!(
        out,
        "Осталось: {}",
        fmt_remaining(window.deadline_ms, now_ms())
    );
    out
}

fn plain_slot_label(names: &HashMap<UserId, String>, user: UserId) -> String {
    names
        .get(&user)
        .cloned()
        .unwrap_or_else(|| format!("Игрок {}", user.0))
}

fn public_intent_preview(text: &str) -> String {
    let budget = dnd_engine::storyteller::prose_words(
        dnd_engine::post_decision::PrimaryPostKind::IntentRefresh,
    );
    let preview = text
        .split_whitespace()
        .take(budget)
        .collect::<Vec<_>>()
        .join(" ");
    truncate_preview(&preview, MAX_STATUS_PREVIEW_CHARS)
}

fn plain_vote_option_label(window: &ActionWindow, user: UserId) -> Option<String> {
    let vote = window.vote.as_ref()?;
    let option_id = vote.votes.get(&user)?;
    let label = vote
        .options
        .iter()
        .find(|opt| opt.id == *option_id)
        .map_or(option_id.as_str(), |opt| opt.label.as_str());
    Some(label.to_owned())
}

/// Build a dual-target [`tg_raw::TableSpec`] for `/status` using plain unescaped strings
/// (`TableSpec::to_html_fallback` escapes HTML internally and `to_rich_message` uses `RichText`).
pub(crate) fn build_scoreboard_table_spec(
    window: &ActionWindow,
    names: &HashMap<UserId, String>,
) -> tg_raw::TableSpec {
    let solo_vote =
        window.kind == WindowKind::Vote && crate::short_post::is_solo_vote(window, false);
    let title = if solo_vote {
        "Выбор маршрута"
    } else if window.kind == WindowKind::Vote {
        "Кто проголосовал"
    } else {
        "Кто сходил"
    };
    let mut rows = Vec::with_capacity(window.slots.len());
    for (user, state) in &window.slots {
        let status = if window.kind == WindowKind::Vote {
            if let PlayerSlotState::Paused { missed_streak } = state {
                format!("на паузе (пропущено {missed_streak})")
            } else if let Some(choice) = plain_vote_option_label(window, *user) {
                format!("выбрал {choice}")
            } else if solo_vote {
                "ждем выбор".to_owned()
            } else {
                "ждем голос".to_owned()
            }
        } else {
            match state {
                PlayerSlotState::Pending => "ждем ход".to_owned(),
                PlayerSlotState::Paused { missed_streak } => {
                    if *missed_streak > 0 {
                        format!("на паузе (пропущено {missed_streak})")
                    } else {
                        "на паузе".to_owned()
                    }
                }
                PlayerSlotState::ActionRecorded {
                    text,
                    locked_roll,
                    ready,
                    ..
                } => {
                    if let Some(roll) = locked_roll {
                        format!("готово, бросок {}", roll.total)
                    } else if *ready {
                        let preview = public_intent_preview(text);
                        format!("готово, {preview}")
                    } else {
                        "ждет подтверждения".to_owned()
                    }
                }
            }
        };
        rows.push(vec![plain_slot_label(names, *user), status]);
    }
    let (details_summary, details_body) = window.vote.as_ref().map_or((None, None), |vote| {
        let summary = format!("Голосование, {}", vote.prompt);
        let body = vote
            .options
            .iter()
            .map(|opt| format!("• {}", opt.label))
            .collect::<Vec<_>>()
            .join("\n");
        (Some(summary), Some(body))
    });
    tg_raw::TableSpec {
        title: Some(title.to_owned()),
        subtitle: Some(format!("Срок ответа до {}", fmt_msk(window.deadline_ms))),
        columns: vec![
            tg_raw::TableColumn::left("Герой", 18),
            tg_raw::TableColumn::left("Статус", 36),
        ],
        rows,
        details_summary,
        details_body,
        footer: Some(format!(
            "Осталось {}",
            fmt_remaining(window.deadline_ms, now_ms())
        )),
        is_striped: true,
        is_compact: true,
    }
}

pub(crate) fn format_waiting_summary(
    window: &ActionWindow,
    names: &HashMap<UserId, String>,
    ping_waiting: bool,
) -> String {
    let mut ready = Vec::new();
    let mut waiting = Vec::new();
    let mut paused = Vec::new();
    let ready_label = match window.kind {
        WindowKind::Action => {
            for (user, state) in &window.slots {
                match state {
                    PlayerSlotState::ActionRecorded { ready: true, .. } => {
                        ready.push(slot_label(names, *user));
                    }
                    PlayerSlotState::Paused { .. } => paused.push(slot_label(names, *user)),
                    PlayerSlotState::Pending
                    | PlayerSlotState::ActionRecorded { ready: false, .. } => {
                        waiting.push(slot_mention_label(names, *user, ping_waiting));
                    }
                }
            }
            "Готовы"
        }
        WindowKind::Vote => {
            for (user, state) in &window.slots {
                if matches!(state, PlayerSlotState::Paused { .. }) {
                    paused.push(slot_label(names, *user));
                } else if window
                    .vote
                    .as_ref()
                    .is_some_and(|vote| vote.votes.contains_key(user))
                {
                    ready.push(slot_label(names, *user));
                } else {
                    waiting.push(slot_mention_label(names, *user, ping_waiting));
                }
            }
            "Проголосовали"
        }
    };
    let mut parts = Vec::new();
    if !ready.is_empty() {
        parts.push(format!("{ready_label}: {}", ready.join(", ")));
    }
    if !waiting.is_empty() {
        parts.push(format!("Ждем: {}", waiting.join(", ")));
    }
    if !paused.is_empty() {
        parts.push(format!("На паузе: {}", paused.join(", ")));
    }
    parts.join(" · ")
}

pub(crate) fn find_marker_close(chars: &[char], from: usize, len: usize) -> Option<usize> {
    if chars.len() < len || from + len > chars.len() {
        return None;
    }
    let last_start = chars.len() - len;
    (from..=last_start).find(|&j| {
        let syntactic = if len == 1 {
            chars[j] == '*'
                && j > 0
                && chars[j - 1] != ' '
                && chars[j - 1] != '*'
                && chars.get(j + 1) != Some(&'*')
        } else {
            chars[j..j + len].iter().all(|&c| c == '*')
        };
        if !syntactic {
            return false;
        }
        let inner = &chars[from..j];
        let has_content = inner.iter().any(|c| !c.is_whitespace());
        let edges_ok = !inner.first().is_some_and(|c| c.is_whitespace())
            && !inner.last().is_some_and(|c| c.is_whitespace());
        let single_line = len == 1 || !inner.contains(&'\n');
        has_content && edges_ok && single_line
    })
}

pub(crate) fn convert_markers(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let (open_len, open_tag, close_tag) = if chars[i] == '*'
            && chars.get(i + 1) == Some(&'*')
            && chars.get(i + 2) == Some(&'*')
        {
            (3, "<b><i>", "</i></b>")
        } else if chars[i] == '*' && chars.get(i + 1) == Some(&'*') {
            (2, "<b>", "</b>")
        } else if chars[i] == '*' && chars.get(i + 1).is_some_and(|c| *c != ' ' && *c != '*') {
            (1, "<i>", "</i>")
        } else {
            out.push(chars[i]);
            i += 1;
            continue;
        };
        if let Some(close) = find_marker_close(&chars, i + open_len, open_len) {
            let inner: String = chars[i + open_len..close].iter().collect();
            out.push_str(open_tag);
            out.push_str(&convert_markers(&inner));
            out.push_str(close_tag);
            i = close + open_len;
        } else {
            out.push_str(&"*".repeat(open_len));
            i += open_len;
        }
    }
    out
}

pub(crate) fn render_inline_dm(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + 16);
    let mut rest = line;
    while let Some(open) = rest.find('`') {
        let (text, after_open) = rest.split_at(open);
        let after_open = &after_open[1..];
        out.push_str(&convert_markers(&escape_html(text)));
        if let Some(close) = after_open.find('`') {
            let (code, tail) = after_open.split_at(close);
            out.push_str("<code>");
            out.push_str(&escape_html(code));
            out.push_str("</code>");
            rest = &tail[1..];
        } else {
            out.push('`');
            out.push_str(&convert_markers(&escape_html(after_open)));
            return out;
        }
    }
    out.push_str(&convert_markers(&escape_html(rest)));
    out
}

/// Safely render LLM DM prose into Telegram HTML: escapes `&`/`<`/`>`, drops
/// `***`/`---` rules, converts `**bold**`, `*italic*`, inline code, and
/// `#`/`##`/`###` headings into bold lines.
#[must_use]
pub fn render_dm_html(input: &str) -> String {
    input
        .split('\n')
        .map(|line| {
            if matches!(line.trim(), "***" | "---") {
                String::new()
            } else if let Some(inner) = line
                .trim_start()
                .strip_prefix("### ")
                .or_else(|| line.trim_start().strip_prefix("## "))
                .or_else(|| line.trim_start().strip_prefix("# "))
            {
                let cleaned = inner.replace("**", "");
                format!("<b>{}</b>", render_inline_dm(&cleaned))
            } else {
                render_inline_dm(line)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn without_turn_invitation(narration: &str) -> &str {
    let narration = narration.trim_end();
    ["Что делаете?", "Что делаешь?", "Что делаете дальше?"]
        .into_iter()
        .find_map(|prompt| {
            let prefix = narration.strip_suffix(prompt).or_else(|| {
                narration
                    .strip_suffix("**")?
                    .strip_suffix(prompt)?
                    .strip_suffix("**")
            })?;
            let text = prefix.trim_end();
            // Keep questions spoken by NPCs, such as a line ending in a quotation mark.
            (text.is_empty() || prefix.ends_with('\n') || text.ends_with(['.', '!', '?']))
                .then_some(text)
        })
        .unwrap_or(narration)
}

/// The «Хотите жестче?» discovery hint is shown only after a plain Classic ending.
pub(crate) fn should_show_tone_discovery(tone: CampaignTone, outcome: Option<&str>) -> bool {
    tone == CampaignTone::Classic && matches!(outcome, None | Some("victory" | "partial"))
}

/// Finale heading by `WindowResolution.finish_outcome`.
pub(crate) fn finale_heading_html(outcome: Option<&str>) -> &'static str {
    match outcome {
        Some("pyrrhic") => "<b>Пиррова победа</b>",
        Some("dark_twist") => "<b>Мрачная развязка</b>",
        Some("defeat") => "<b>Поражение</b>",
        Some("tpk") => "<b>Гибель отряда</b>",
        _ => "<b>Приключение завершено</b>",
    }
}

/// Collapse runs of three or more consecutive newlines into a single paragraph
/// break and trim leading/trailing newlines, so chunks never carry stray blank
/// runs left behind by removed `---` or `***` separators.
fn collapse_blank_lines(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut nl_run = 0usize;
    for ch in input.chars() {
        if ch == '\n' {
            nl_run += 1;
            continue;
        }
        if nl_run > 0 {
            if nl_run >= 3 {
                out.push_str("\n\n");
            } else {
                for _ in 0..nl_run {
                    out.push('\n');
                }
            }
            nl_run = 0;
        }
        out.push(ch);
    }
    if nl_run >= 3 {
        out.push_str("\n\n");
    } else {
        for _ in 0..nl_run {
            out.push('\n');
        }
    }
    out.trim_matches('\n').to_owned()
}

/// Build HTML-safe, UTF-16-bounded message chunks for a resolved turn.
#[allow(clippy::too_many_lines)]
pub(crate) fn format_resolution_chunks(res: &WindowResolution, is_private: bool) -> Vec<String> {
    let heading = if res.is_campaign_finished {
        finale_heading_html(res.finish_outcome.as_deref())
    } else {
        "<b>Итог хода</b>"
    };
    let finale_summary_raw: Option<String> = if res.is_campaign_finished {
        res.finale_summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    } else {
        None
    };
    let narration_chunks = render_dm_html_chunks(
        without_turn_invitation(&res.narration),
        TELEGRAM_MAX_UTF16 - 128,
    );

    let mut blocks: Vec<String> = Vec::new();
    let narration_body = if narration_chunks.is_empty() {
        None
    } else {
        let mut narration = String::new();
        for chunk in &narration_chunks {
            if !narration.is_empty() {
                narration.push('\n');
            }
            narration.push_str(&collapse_blank_lines(chunk));
        }
        Some(narration)
    };
    if let Some(summary_raw) = finale_summary_raw {
        let summary_norm = crate::short_post::normalize_ru_text(&summary_raw);
        let raw_trimmed =
            crate::short_post::normalize_ru_text(&res.narration.trim().replace("**", ""));
        let summary_plain = crate::short_post::normalize_ru_text(&summary_norm.replace("**", ""));
        let duplicate = raw_trimmed.starts_with(summary_plain.trim());
        if duplicate {
            if let Some(body) = narration_body {
                blocks.push(format!("{heading}\n\n{body}"));
            } else {
                blocks.push(format!("{heading}\n\n{}", escape_html(&summary_norm)));
            }
        } else {
            blocks.push(format!("{heading}\n\n{}", escape_html(&summary_norm)));
            if let Some(body) = narration_body {
                blocks.push(body);
            }
        }
    } else if let Some(body) = narration_body {
        blocks.push(format!("{heading}\n\n{body}"));
    } else {
        blocks.push(heading.to_owned());
    }

    if let Some(intro) = res.next_scene_intro.as_deref() {
        let intro_chunks = render_dm_html_chunks(intro, TELEGRAM_MAX_UTF16 - 64);
        if !intro_chunks.is_empty() {
            blocks.push(
                intro_chunks
                    .iter()
                    .map(|chunk| collapse_blank_lines(chunk))
                    .collect::<Vec<String>>()
                    .join("\n"),
            );
        }
    }
    if !res.roll_summaries.is_empty() {
        let mut rolls = String::from("<b>Броски</b>");
        for line in &res.roll_summaries {
            let _ = write!(rolls, "\n- <code>{}</code>", escape_html(line));
        }
        blocks.push(rolls);
    }
    let mut choice_lines: Vec<String> = Vec::new();
    for raw in &res.choice_facts {
        let cleaned = dnd_engine::storyteller::strip_internal_headers(
            &crate::short_post::normalize_ru_text(raw),
        );
        if !cleaned.is_empty() && !dnd_engine::storyteller::is_service_header(&cleaned) {
            choice_lines.push(escape_html(&cleaned));
        }
    }
    if !choice_lines.is_empty() {
        blocks.push(format!(
            "<b>Важно для выбора</b>\n- {}",
            choice_lines.join("\n- ")
        ));
    }
    if let Some(shift) = res
        .clock_shift
        .as_deref()
        .map(crate::short_post::normalize_ru_text)
        .filter(|s| !s.is_empty())
    {
        let shift_lower = shift.to_lowercase();
        let present = res.narration.to_lowercase().contains(&shift_lower)
            || res
                .state_changes
                .iter()
                .any(|line| line.to_lowercase().contains(&shift_lower));
        if !present {
            blocks.push(format!("<b>Сдвиг угрозы</b>\n{}", escape_html(&shift)));
        }
    }
    let visible_changes: Vec<String> = res
        .state_changes
        .iter()
        .filter_map(|raw| {
            let cleaned = dnd_engine::storyteller::strip_internal_headers(
                &crate::short_post::normalize_ru_text(raw),
            );
            if cleaned.is_empty()
                || dnd_engine::storyteller::is_service_header(&cleaned)
                || crate::short_post::is_clock_line(&cleaned, res.clock_shift.as_deref())
            {
                None
            } else {
                Some(cleaned)
            }
        })
        .collect();
    if !visible_changes.is_empty() {
        let mut changes = String::from("<b>Состояние отряда</b>");
        for change in &visible_changes {
            let _ = write!(changes, "\n- {}", escape_html(change));
        }
        blocks.push(changes);
    }

    let mut footer_lines: Vec<String> = Vec::new();
    if let Some(summary) = &res.summary {
        footer_lines.push(format!(
            "Сводка эпизода #{} (/summary)",
            summary.episode_number
        ));
    }
    if res.is_campaign_finished {
        footer_lines.push(
            "История партии готова к выгрузке: /export. Начать новое приключение: /new_oneshot."
                .to_owned(),
        );
        if should_show_tone_discovery(res.campaign_tone, res.finish_outcome.as_deref()) {
            footer_lines.push(
                "Хотите жестче? В /new_oneshot доступны режимы «Мрачный» и «Без пощады»."
                    .to_owned(),
            );
        }
    } else if let Some(next) = &res.next_window {
        footer_lines.push(format!(
            "Следующий ход ({}): до {}",
            kind_label(next.kind),
            fmt_msk(next.deadline_ms)
        ));
        if next.kind == WindowKind::Action {
            let hint = if is_private {
                "<b>Что делаете?</b> (просто напишите действие)"
            } else {
                "<b>Что делаете?</b> (ответьте реплаем на это сообщение)"
            };
            footer_lines.push(hint.to_owned());
        }
    }
    if !footer_lines.is_empty() {
        blocks.push(footer_lines.join("\n"));
    }

    let blocks: Vec<String> = blocks
        .into_iter()
        .map(|block| collapse_blank_lines(&block))
        .collect();

    let packed: Vec<String> = blocks
        .into_iter()
        .enumerate()
        .map(|(idx, block)| {
            if idx == 0 {
                block
            } else {
                format!("\n{block}")
            }
        })
        .collect();
    pack_html_blocks(&packed, TELEGRAM_MAX_UTF16)
}

#[cfg(test)]
pub(crate) fn format_resolution(res: &WindowResolution) -> String {
    format_resolution_chunks(res, false).join("\n")
}

pub(crate) fn format_summary(summary: &EpisodeSummary) -> String {
    let mut out = format!("<b>Сводка эпизода #{}</b>\n", summary.episode_number);
    let active_leads: Vec<&dnd_domain::memory::EpistemicEntry> = summary
        .entries
        .iter()
        .filter(|entry| {
            !entry.resolved
                && (entry.pinned
                    || entry.hook_id.is_some()
                    || matches!(
                        entry.kind,
                        EntryKind::Intel | EntryKind::Promise | EntryKind::Lead
                    ))
        })
        .collect();
    if !active_leads.is_empty() {
        out.push_str("\n<b>Активные улики, коды и планы</b>\n");
        for entry in &active_leads {
            let _ = writeln!(out, "- {}", escape_html(&entry.text));
        }
    }
    let regular: Vec<&dnd_domain::memory::EpistemicEntry> = summary
        .entries
        .iter()
        .filter(|entry| {
            entry.resolved
                || (!entry.pinned
                    && entry.hook_id.is_none()
                    && !matches!(
                        entry.kind,
                        EntryKind::Intel | EntryKind::Promise | EntryKind::Lead
                    ))
        })
        .collect();
    if !regular.is_empty() {
        if !active_leads.is_empty() {
            out.push_str("\n<b>События и история</b>\n");
        }
        for entry in regular {
            let label = if entry.resolved {
                "Закрыто"
            } else {
                match entry.status {
                    EpistemicStatus::ObservedFact => "Факт",
                    EpistemicStatus::Hypothesis => "Предположение",
                    EpistemicStatus::OpenQuestion => "Открытый вопрос",
                }
            };
            let _ = writeln!(out, "- [{label}] {}", escape_html(&entry.text));
        }
    }
    out
}

pub(crate) const fn condition_label_ru(cond: Condition) -> &'static str {
    match cond {
        Condition::Blinded => "ослеплен",
        Condition::Charmed => "очарован",
        Condition::Deafened => "не слышит",
        Condition::Exhaustion => "истощение",
        Condition::Frightened => "испуган",
        Condition::Grappled => "схвачен",
        Condition::Incapacitated => "выведен из строя",
        Condition::Invisible => "невидим",
        Condition::Paralyzed => "парализован",
        Condition::Petrified => "окаменел",
        Condition::Poisoned => "отравлен",
        Condition::Prone => "сбит с ног",
        Condition::Restrained => "опутан",
        Condition::Stunned => "ошеломлен",
        Condition::Unconscious => "без сознания",
    }
}

pub(crate) fn archetype_label_ru(raw: Option<&str>) -> Option<&'static str> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "fighter" => Some("Воин"),
        "rogue" => Some("Плут"),
        "cleric" => Some("Жрец"),
        "wizard" => Some("Маг"),
        _ => None,
    }
}

pub(crate) fn parse_join_archetype(raw: &str) -> Option<PregenArchetype> {
    match raw.trim().to_lowercase().as_str() {
        "воин" | "боец" | "fighter" => Some(PregenArchetype::Fighter),
        "плут" | "вор" | "разбойник" | "rogue" => Some(PregenArchetype::Rogue),
        "жрец" | "клирик" | "целитель" | "cleric" => {
            Some(PregenArchetype::Cleric)
        }
        "маг" | "волшебник" | "wizard" => Some(PregenArchetype::Wizard),
        _ => None,
    }
}

pub(crate) fn format_hero_card(sheet: &CharacterSheet) -> String {
    let inv = if sheet.inventory.is_empty() {
        "пусто".to_owned()
    } else {
        sheet
            .inventory
            .iter()
            .map(|item| {
                let mut part = if item.quantity > 1 {
                    format!("{} x{}", escape_html(&item.name), item.quantity)
                } else {
                    escape_html(&item.name)
                };
                if item.is_key {
                    part.push_str(" [ключ]");
                }
                if item.status == ItemStatus::Used {
                    part.push_str(" [использован]");
                } else if item.status == ItemStatus::Lost {
                    part.push_str(" [утерян]");
                }
                if let Some(notes) = item
                    .notes
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    part.push_str(" (");
                    part.push_str(&escape_html(notes));
                    part.push(')');
                }
                part
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut status_tags: Vec<String> = Vec::new();
    if sheet.is_unconscious() {
        status_tags.push("без сознания".to_owned());
    }
    let exh = sheet.effective_exhaustion();
    if exh > 0 {
        status_tags.push(format!("истощение {exh}"));
    }
    for cond in &sheet.conditions {
        if matches!(cond, Condition::Unconscious | Condition::Exhaustion) {
            continue;
        }
        status_tags.push(condition_label_ru(*cond).to_owned());
    }
    let class_part = archetype_label_ru(sheet.archetype.as_deref())
        .map(|cls| format!("{cls}, "))
        .unwrap_or_default();
    let status_line = if status_tags.is_empty() {
        String::new()
    } else {
        format!("\nСостояния: {}", status_tags.join(", "))
    };
    let m = |ab: Ability| format!("{:+}", sheet.abilities.modifier(ab));
    let extra = crate::v012::render_v012_hero_extra(sheet);
    let extra_block = if extra.is_empty() {
        String::new()
    } else {
        format!("\n{}", extra.trim_end())
    };
    let hook_line = sheet
        .hook_note
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|note| format!("\nСвязь с завязкой: {}", escape_html(note)))
        .unwrap_or_default();
    format!(
        "<b>Герой: {}</b> ({class_part}ур. {})\nHP {}/{} | AC {}{status_line}{extra_block}{hook_line}\nСИЛ {} · ЛОВ {} · ТЕЛ {} · ИНТ {} · МДР {} · ХАР {}\nСнаряжение: {}",
        escape_html(&sheet.name),
        sheet.level,
        sheet.hp_current,
        sheet.hp_max,
        sheet.ac,
        m(Ability::Str),
        m(Ability::Dex),
        m(Ability::Con),
        m(Ability::Int),
        m(Ability::Wis),
        m(Ability::Cha),
        inv,
    )
}

pub(crate) const GENERATION_PROGRESS_QUIPS: &[&str] = &[
    "Мастер тасует колоду случайных встреч и прячет ловушки...",
    "Начищаю d20 до блеска и подкручиваю скрипящие двери в подземелье...",
    "Договариваюсь с трактирщиком, чтобы не выдал весь сюжет на первом ходу...",
    "Раскладываю улики так, чтобы вы точно нашли хотя бы половину...",
    "Рисую тайные ходы и раздаю персонажам подозрительные приметы...",
    "Завожу отсчет до беды и проверяю, чтобы до финала точно можно было дойти...",
    "Подбираю погоду помрачнее и прячу засаду за поворотом...",
    "Почти готово: сверяю карту локаций и протираю ширму мастера...",
];

pub(crate) fn format_generation_progress(step: usize, offset: usize) -> String {
    let idx = (offset + step) % GENERATION_PROGRESS_QUIPS.len();
    format!(
        "<b>Генерирую новое приключение...</b>\n<i>{}</i>",
        GENERATION_PROGRESS_QUIPS[idx]
    )
}

pub(crate) fn scene_map(
    scenario: &ScenarioGraph,
    scene_id: Option<String>,
) -> Result<GridMap, String> {
    let Some(scene) = scene_id.and_then(|id| scenario.scenes.get(&SceneId(id))) else {
        return Err("Не удалось определить текущую сцену. Карта недоступна.".to_owned());
    };

    match (scenario.id.as_str(), scene.id.0.as_str()) {
        ("ashen-dawn", "tavern") => Ok(GridMap::starter_tavern_plan()),
        _ => Err("Для текущей сцены карта не подготовлена.".to_owned()),
    }
}
