//! Outbox turn delivery, short/full resolution senders, retry scheduling, and deadline sweeper.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Instant;

use dnd_domain::CampaignId;
use dnd_domain::model::{Campaign, CampaignRole, CharacterSheet, UserId};
use dnd_domain::window::{ActionWindow, PlayerSlotState, WindowId, WindowKind, WindowStatus};
use dnd_engine::coordinator::{EngineError, WindowResolution};
use dnd_storage::{PendingDelivery, UiCallback};
use dnd_telemetry::{WindowCloseLabel, log_biz_event, redact_chat_id_for_log};
use serde_json::json;
use teloxide::prelude::*;
use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup, MessageId};
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;

use crate::bot::{
    BotContext, CALLBACK_GRACE_MS, CALLBACK_TTL_MS, DELIVERY_CLAIM_LEASE_MS,
    DELIVERY_RETRY_BASE_MS, MAX_DELIVERY_ATTEMPTS, ONESHOT_CONFIRM_TTL_MS, OUTBOX_TOMBSTONE_TTL_MS,
    REMINDER_HORIZON_MS, SHARED_BUTTON_USER, SWEEP_INTERVAL_MS, TELEGRAM_MAX_UTF16, TypingGuard,
    build_join_keyboard, load_player_names, maybe_notify_admin_billing_exhausted,
    maybe_notify_admin_dead_outbox, now_ms, record_window_prompt_message, report_error_with_ctx,
    sanitize_oneshot_arg, schedule_service_cleanup, send_html_chunks, short_token,
};
use crate::cleanup::clear_inline_buttons;
use crate::render::{
    escape_html, fmt_msk, fmt_remaining, format_hero_card, format_resolution_chunks,
    format_scoreboard, format_waiting_summary, kind_label, pack_html_blocks, render_dm_html_chunks,
};
use crate::target::{
    ChatTarget, is_chat_gone, is_topic_closed, is_topic_deleted, send_plain, send_text_html,
    send_text_html_reply,
};
use crate::{CB_PREFIX_RESTART_CANCEL, CB_PREFIX_RESTART_OK, CB_PREFIX_VOTE, TgBot};

pub(crate) fn delivery_retry_delay_ms(attempts: u32) -> u64 {
    DELIVERY_RETRY_BASE_MS.saturating_mul(1_u64 << attempts.min(5))
}

pub(crate) fn callback_expiry_for_window(window: &ActionWindow, now: u64) -> u64 {
    window
        .deadline_ms
        .saturating_add(CALLBACK_GRACE_MS)
        .max(now.saturating_add(CALLBACK_TTL_MS))
}

pub(crate) async fn is_short_delivery_active(ctx: &BotContext, chat_id: i64) -> bool {
    ctx.short_delivery_enabled
        && ctx
            .coordinator
            .storage
            .get_chat_settings(chat_id)
            .await
            .map_or(true, |s| s.short_delivery_enabled)
}

pub(crate) async fn record_campaign_abandoned_once(
    storage: &Arc<dyn dnd_storage::Storage>,
    metrics: &dnd_telemetry::Metrics,
    campaign_id: &CampaignId,
    party: dnd_telemetry::PartySizeLabel,
    source: dnd_telemetry::InputSourceLabel,
) {
    let token = format!("abandoned:{}", campaign_id.0);
    let now = now_ms();
    let marker = UiCallback {
        token,
        campaign_id: campaign_id.clone(),
        user_id: SHARED_BUTTON_USER,
        action_kind: "telemetry_abandoned".to_owned(),
        payload: serde_json::Value::Null,
        expires_at_ms: now.saturating_add(365 * 24 * 60 * 60 * 1_000),
    };
    if matches!(
        storage.insert_ui_callback_if_absent(&marker).await,
        Ok(true)
    ) {
        metrics.record_play_event(
            dnd_telemetry::GameModeLabel::D20,
            party,
            source,
            dnd_telemetry::PlayEventLabel::CampaignAbandoned,
        );
    }
}

pub(crate) async fn abandon_chat_and_mark_left(
    storage: &Arc<dyn dnd_storage::Storage>,
    metrics: &dnd_telemetry::Metrics,
    chat_id: i64,
) {
    if let Ok(Some(camp)) = storage.get_campaign_by_chat(chat_id).await {
        let closed = storage
            .close_open_windows_for_campaign(&camp.id)
            .await
            .unwrap_or(0);
        let was_paused_unfinished = closed == 0
            && crate::bot::unfinished_paused_campaign_party(storage, chat_id)
                .await
                .is_some();
        if closed > 0 || was_paused_unfinished {
            record_campaign_abandoned_once(
                storage,
                metrics,
                &camp.id,
                dnd_telemetry::PartySizeLabel::from_count(camp.members.len()),
                dnd_telemetry::InputSourceLabel::System,
            )
            .await;
        }
    }
    let _ = storage.mark_chat_left(chat_id).await;
}

#[allow(clippy::too_many_arguments)]
async fn send_short_start(
    bot: &TgBot,
    target: ChatTarget,
    ctx: &BotContext,
    campaign: &Campaign,
    window: &ActionWindow,
    is_private: bool,
    keyboard: InlineKeyboardMarkup,
    item_offers: u64,
) -> ResponseResult<()> {
    let player_intro = ctx
        .coordinator
        .scene_intro_for_campaign(&campaign.id, &window.scene_id)
        .await
        .map(|(_, intro)| intro)
        .unwrap_or_default();
    let post = crate::short_post::render_short_start_for_window(
        &campaign.name,
        &player_intro,
        window.opens_at_ms,
        window.deadline_ms,
        is_private,
        campaign.settings.tone,
    );
    let detail = format!(
        "kind={} prose_words={} visible_chars={} has_journal={}",
        post.kind.as_str(),
        post.prose_words,
        post.visible_chars,
        post.journal_html.is_some()
    );
    dnd_telemetry::log_biz_event(
        "short_post_rendered",
        target.chat_id.0,
        None,
        Some(&campaign.id.0),
        &detail,
    );
    let combined_keyboard = keyboard;
    let sent = send_text_html(
        bot,
        &ctx.metrics,
        target,
        &post.main_html,
        Some(combined_keyboard.clone()),
    )
    .await?;
    record_window_prompt_message(&ctx.coordinator.storage, &campaign.id, &window.id, sent.id).await;
    ctx.metrics.record_post_budget(
        dnd_telemetry::GameModeLabel::D20,
        post.kind.telemetry_label(),
        post.budget_outcome(),
    );
    ctx.metrics.record_play_event(
        dnd_telemetry::GameModeLabel::D20,
        crate::active_party_size(window),
        dnd_telemetry::InputSourceLabel::System,
        dnd_telemetry::PlayEventLabel::SceneDelivered,
    );
    ctx.metrics.record_play_event_by(
        dnd_telemetry::GameModeLabel::D20,
        crate::active_party_size(window),
        dnd_telemetry::InputSourceLabel::System,
        dnd_telemetry::PlayEventLabel::ItemOffered,
        item_offers,
    );
    crate::illustrations::decorate_opening(
        ctx,
        bot,
        &sent,
        &post,
        combined_keyboard,
        &campaign.name,
        &player_intro,
        window,
    )
    .await;
    Ok(())
}

#[allow(clippy::cast_precision_loss)]
pub(crate) fn record_delivery_committed(
    metrics: &dnd_telemetry::Metrics,
    res: &WindowResolution,
    now_done_ms: u64,
    short_post: Option<&crate::short_post::RenderedShortPost>,
) {
    use dnd_telemetry::{
        GameModeLabel, InputSourceLabel, PartySizeLabel, PlayEventLabel, PlayStageLabel,
    };
    let party = PartySizeLabel::from_count(usize::from(res.active_party_size));
    if let Some(lag_ms) = res.overdue_close_lag_ms {
        metrics.record_play_stage_duration(
            GameModeLabel::D20,
            party,
            PlayStageLabel::OverdueCloseLag,
            (lag_ms as f64) / 1000.0,
        );
    }
    if let Some(committed_ms) = res.committed_at_ms {
        metrics.record_play_stage_duration(
            GameModeLabel::D20,
            party,
            PlayStageLabel::CommitToDelivery,
            (now_done_ms.saturating_sub(committed_ms) as f64) / 1000.0,
        );
    }
    metrics.record_play_event_by(
        GameModeLabel::D20,
        party,
        InputSourceLabel::System,
        PlayEventLabel::SlotDroppedDeadline,
        u64::from(res.deadline_dropped_slots),
    );
    metrics.record_play_event_by(
        GameModeLabel::D20,
        party,
        InputSourceLabel::System,
        PlayEventLabel::ItemSpent,
        u64::from(res.items_spent_count),
    );
    if res.next_window.as_ref().is_some_and(|next| {
        next.vote.as_ref().is_some_and(|v| !v.options.is_empty())
            || (next.kind == dnd_domain::window::WindowKind::Action
                && res
                    .post_decision
                    .as_ref()
                    .is_none_or(|d| d.allows_action_keyboard))
    }) {
        metrics.record_play_event(
            GameModeLabel::D20,
            party,
            InputSourceLabel::System,
            PlayEventLabel::ProposalOffered,
        );
    }
    if let Some(post) = short_post {
        metrics.record_post_budget(
            GameModeLabel::D20,
            post.kind.telemetry_label(),
            post.budget_outcome(),
        );
    }
    if res.auto_paused {
        metrics.record_play_event(
            GameModeLabel::D20,
            party,
            InputSourceLabel::System,
            PlayEventLabel::CampaignPaused,
        );
    } else if res.is_campaign_finished {
        metrics.record_play_event(
            GameModeLabel::D20,
            party,
            InputSourceLabel::System,
            PlayEventLabel::CampaignFinished,
        );
        metrics.record_play_event(
            GameModeLabel::D20,
            party,
            InputSourceLabel::System,
            PlayEventLabel::FinaleDelivered,
        );
    } else {
        metrics.record_play_event(
            GameModeLabel::D20,
            party,
            InputSourceLabel::System,
            PlayEventLabel::SceneDelivered,
        );
    }
}

fn record_system_event(
    metrics: &dnd_telemetry::Metrics,
    res: &WindowResolution,
    event: dnd_telemetry::PlayEventLabel,
) {
    metrics.record_play_event(
        dnd_telemetry::GameModeLabel::D20,
        dnd_telemetry::PartySizeLabel::from_count(usize::from(res.active_party_size)),
        dnd_telemetry::InputSourceLabel::System,
        event,
    );
}

#[allow(clippy::too_many_lines)]
pub(crate) async fn send_started_oneshot(
    bot: &TgBot,
    target: ChatTarget,
    ctx: &BotContext,
    campaign: &Campaign,
    window: &ActionWindow,
    is_private: bool,
    now: u64,
) -> ResponseResult<()> {
    let expires_at = callback_expiry_for_window(window, now);
    let mut keyboard = match build_join_keyboard(ctx, &campaign.id, expires_at).await {
        Ok(keyboard) => keyboard,
        Err(err) => return report_error_with_ctx(bot, target, ctx, err).await,
    };
    let chars = ctx
        .coordinator
        .storage
        .list_characters(&campaign.id)
        .await
        .unwrap_or_default();
    let mut item_offers = 0u64;
    if let Some((actions, offers)) =
        crate::scene_controls::published::publish_keyboard_with_item_count(
            ctx, window, &chars, None,
        )
        .await
    {
        keyboard.inline_keyboard.extend(actions.inline_keyboard);
        item_offers = offers;
    }
    if is_short_delivery_active(ctx, target.chat_id.0).await {
        return send_short_start(
            bot,
            target,
            ctx,
            campaign,
            window,
            is_private,
            keyboard,
            item_offers,
        )
        .await;
    }
    let mut blocks = vec![format!(
        "<b>Приключение «{}» началось.</b>",
        escape_html(&campaign.name)
    )];
    let player_intro = ctx
        .coordinator
        .scene_intro_for_campaign(&campaign.id, &window.scene_id)
        .await
        .map(|(_, intro)| intro)
        .unwrap_or_default();
    // Full delivery keeps the intro's original paragraph order: normalize typography
    // per paragraph, skip leading prose-less paragraphs, and never reorder sentences.
    let mut intro_paragraphs: Vec<String> = player_intro
        .replace("\r\n", "\n")
        .split("\n\n")
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(crate::short_post::normalize_ru_text)
        .filter(|p| !p.is_empty())
        .collect();
    let first_prose = intro_paragraphs
        .iter()
        .position(|p| crate::short_post::count_prose_words(p) > 0)
        .unwrap_or(intro_paragraphs.len());
    intro_paragraphs.drain(..first_prose);
    if intro_paragraphs.is_empty() {
        intro_paragraphs
            .push("Осмотритесь: что здесь происходит и что можно проверить сразу.".to_owned());
    }
    let rendered_intro = intro_paragraphs.join("\n\n");
    for (idx, para) in intro_paragraphs.iter().enumerate() {
        let mut chunks = render_dm_html_chunks(para, TELEGRAM_MAX_UTF16 - 128);
        if idx > 0
            && let Some(first_chunk) = chunks.first_mut()
        {
            first_chunk.insert(0, '\n');
        }
        blocks.extend(chunks);
    }
    if !crate::short_post::ends_with_question(&rendered_intro) {
        blocks.push("\n<b>Что делаете?</b>".to_owned());
    }
    if let Some(owner_hero) = chars.iter().find(|c| c.owner == campaign.owner) {
        blocks.push(format!("\n{}", format_hero_card(owner_hero)));
    }
    let hint = if is_private {
        "\nПросто напишите действие вашего героя в чат.\nСменить класс до первого хода можно кнопками ниже (или командой /join)."
    } else {
        "\nОтветьте реплаем на это сообщение, чтобы записать действие.\nСменить класс до первого хода или присоединиться можно кнопками ниже (или командой /join)."
    };
    blocks.push(hint.to_owned());
    let names = load_player_names(ctx, &campaign.id).await;
    blocks.push(format!("\n{}", format_scoreboard(window, &names)));

    let chunks = pack_html_blocks(&blocks, TELEGRAM_MAX_UTF16);
    let sent_ids =
        send_html_chunks(bot, &ctx.metrics, target, &chunks, Some(keyboard), None).await?;
    if let Some(&first_id) = sent_ids.first() {
        record_window_prompt_message(&ctx.coordinator.storage, &campaign.id, &window.id, first_id)
            .await;
    }
    ctx.metrics.record_play_event(
        dnd_telemetry::GameModeLabel::D20,
        crate::active_party_size(window),
        dnd_telemetry::InputSourceLabel::System,
        dnd_telemetry::PlayEventLabel::SceneDelivered,
    );
    ctx.metrics.record_play_event_by(
        dnd_telemetry::GameModeLabel::D20,
        crate::active_party_size(window),
        dnd_telemetry::InputSourceLabel::System,
        dnd_telemetry::PlayEventLabel::ItemOffered,
        item_offers,
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_active_oneshot(
    bot: &TgBot,
    target: ChatTarget,
    ctx: &BotContext,
    campaign: &Campaign,
    window: &ActionWindow,
    user: UserId,
    requested_arg: &str,
    now: u64,
) -> ResponseResult<()> {
    let mut text = format!(
        "<b>Уже идет партия «{}».</b>\n",
        escape_html(&campaign.name)
    );
    if campaign.telegram_thread_id == target.thread_id_i32() {
        let _ = writeln!(
            text,
            "Сейчас открыт текущий ход ({}).",
            kind_label(window.kind)
        );
        text.push_str(
            "Чтобы продолжить, ответьте на последнее сообщение мастера. Состояние хода: /status.\n",
        );
    } else {
        text.push_str("Чтобы продолжить, вернитесь в топик, в котором идет игра.\n");
    }
    if window.status == WindowStatus::Closing {
        text.push_str("Мастер подводит итог текущего хода.");
    } else {
        let _ = writeln!(
            text,
            "Срок текущего хода: до {}.",
            fmt_msk(window.deadline_ms)
        );
    }

    let keyboard = if window.status == WindowStatus::Open
        && campaign.role_of(user).is_some_and(CampaignRole::is_dm)
    {
        let token = short_token();
        let confirmation = UiCallback {
            token: token.clone(),
            campaign_id: campaign.id.clone(),
            user_id: user,
            action_kind: "replace_oneshot".into(),
            payload: json!({
                "window_id": window.id.0,
                "thread_id": target.thread_id_i32(),
                "arg": sanitize_oneshot_arg(requested_arg),
            }),
            expires_at_ms: now + ONESHOT_CONFIRM_TTL_MS,
        };
        if let Err(err) = ctx.coordinator.storage.put_ui_callback(&confirmation).await {
            return report_error_with_ctx(bot, target, ctx, err).await;
        }
        text.push_str("\nНачать новую партию? Текущий ход закроется, история сохранится.");
        Some(InlineKeyboardMarkup::new(vec![vec![
            InlineKeyboardButton::callback(
                "Начать новую партию",
                format!("{CB_PREFIX_RESTART_OK}{token}"),
            ),
            InlineKeyboardButton::callback(
                "Оставить текущую",
                format!("{CB_PREFIX_RESTART_CANCEL}{token}"),
            ),
        ]]))
    } else {
        None
    };
    send_text_html(bot, &ctx.metrics, target, &text, keyboard).await?;
    Ok(())
}

#[allow(clippy::too_many_lines)]
pub(crate) async fn send_resolution_parts(
    bot: &TgBot,
    mut target: ChatTarget,
    ctx: &BotContext,
    delivery_id: Option<&str>,
    res: &WindowResolution,
    start_part: u32,
) -> ResponseResult<()> {
    let is_private = target.chat_id.0 > 0;
    let storage = &ctx.coordinator.storage;
    let is_legacy_inflight = start_part > 0
        && res.turn_record_id.is_none()
        && !res.is_campaign_finished
        && res.next_window.is_some();
    if !is_legacy_inflight && is_short_delivery_active(ctx, target.chat_id.0).await {
        return Box::pin(send_short_resolution_parts(
            bot,
            target,
            ctx,
            delivery_id,
            res,
            start_part,
            is_private,
        ))
        .await;
    }
    let chunks = format_resolution_chunks(res, is_private);
    let mut action_item_offers = 0u64;
    let action_keyboard = if start_part == 0
        && !res.is_campaign_finished
        && let Some(next) = &res.next_window
        && next.kind == WindowKind::Action
        && res
            .post_decision
            .as_ref()
            .is_none_or(|d| d.allows_action_keyboard)
    {
        let chars = storage
            .list_characters(&next.campaign_id)
            .await
            .unwrap_or_default();
        crate::scene_controls::published::publish_keyboard_with_item_count(
            ctx,
            next,
            &chars,
            chunks.first().map(String::as_str),
        )
        .await
        .map(|(kb, offers)| {
            action_item_offers = offers;
            kb
        })
    } else {
        None
    };
    let mut recorded_prompt = false;
    let last_non_empty = chunks.iter().rposition(|c| !c.trim().is_empty());

    for (idx, chunk) in chunks.iter().enumerate() {
        let part_idx = u32::try_from(idx).unwrap_or(u32::MAX);
        if part_idx < start_part {
            continue;
        }
        if chunk.trim().is_empty() {
            if let Some(id) = delivery_id {
                let _ = storage.mark_delivery_progress(id, part_idx + 1).await;
            }
            continue;
        }
        let keyboard = (Some(idx) == last_non_empty)
            .then(|| action_keyboard.clone())
            .flatten();
        let sent = match send_text_html(bot, &ctx.metrics, target, chunk, keyboard.clone()).await {
            Ok(msg) => msg,
            Err(teloxide::RequestError::MigrateToChatId(new_id)) => {
                let _ = storage.migrate_chat(target.chat_id.0, new_id.0).await;
                target.chat_id = new_id;
                send_text_html(bot, &ctx.metrics, target, chunk, keyboard).await?
            }
            Err(err) => return Err(err),
        };
        if Some(idx) == last_non_empty {
            ctx.metrics.record_play_event_by(
                dnd_telemetry::GameModeLabel::D20,
                dnd_telemetry::PartySizeLabel::from_count(usize::from(res.active_party_size)),
                dnd_telemetry::InputSourceLabel::System,
                dnd_telemetry::PlayEventLabel::ItemOffered,
                action_item_offers,
            );
        }
        if let Some(id) = delivery_id {
            let _ = storage.mark_delivery_progress(id, part_idx + 1).await;
        }
        if !recorded_prompt && let Some(next) = res.next_window.as_ref() {
            recorded_prompt = true;
            record_window_prompt_message(storage, &next.campaign_id, &next.id, sent.id).await;
        }
    }

    let vote_part_idx = u32::try_from(chunks.len()).unwrap_or(u32::MAX);
    if start_part <= vote_part_idx
        && let Some(next) = &res.next_window
        && let Some(vote) = &next.vote
    {
        let now = now_ms();
        let expires_at = callback_expiry_for_window(next, now);
        let mut rows = Vec::new();
        let short_labels = crate::short_post::short_vote_button_labels(&vote.options);
        for (option, short_label) in vote.options.iter().zip(short_labels) {
            let token = short_token();
            if storage
                .put_ui_callback(&UiCallback {
                    token: token.clone(),
                    campaign_id: next.campaign_id.clone(),
                    user_id: SHARED_BUTTON_USER,
                    action_kind: "vote".to_string(),
                    payload: json!({ "option_id": option.id, "window_id": next.id.0 }),
                    expires_at_ms: expires_at,
                })
                .await
                .is_ok()
            {
                rows.push(vec![InlineKeyboardButton::callback(
                    short_label,
                    format!("{CB_PREFIX_VOTE}{token}"),
                )]);
            }
        }
        if !vote.options.is_empty() && rows.is_empty() {
            return Err(teloxide::RequestError::Io(Arc::new(std::io::Error::other(
                "failed to persist vote ui_callbacks",
            ))));
        }
        if !rows.is_empty() {
            let is_private_chat = target.chat_id.0 > 0;
            let numbered = crate::short_post::vote_labels_need_numbers(&vote.options);
            let mut prompt_html = if crate::short_post::is_solo_vote(next, is_private_chat) {
                "<b>Выбор маршрута</b>\n<i>Можно уточнить детали у мастера реплаем, а выбрать путь кнопкой ниже.</i>"
                    .to_owned()
            } else {
                format!(
                    "<b>Голосование:</b> {}\n<i>Можно уточнить детали у мастера реплаем, а проголосовать кнопкой ниже.</i>",
                    escape_html(&vote.prompt)
                )
            };
            if crate::short_post::vote_options_have_hints(&vote.options) || numbered {
                for (i, option) in vote.options.iter().enumerate() {
                    let prefix = if numbered {
                        format!("\n{}. ", i + 1)
                    } else {
                        "\n• ".to_owned()
                    };
                    let _ = write!(prompt_html, "{prefix}<b>{}</b>", escape_html(&option.label));
                    if let Some(hint) = option
                        .hint
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let _ = write!(prompt_html, ". {}", escape_html(hint));
                    }
                }
            }
            let kb = InlineKeyboardMarkup::new(rows);
            let mut migrated = false;
            let sent =
                match send_text_html(bot, &ctx.metrics, target, &prompt_html, Some(kb.clone()))
                    .await
                {
                    Ok(msg) => msg,
                    Err(teloxide::RequestError::MigrateToChatId(new_id)) => {
                        let _ = storage.migrate_chat(target.chat_id.0, new_id.0).await;
                        target.chat_id = new_id;
                        migrated = true;
                        send_text_html(bot, &ctx.metrics, target, &prompt_html, Some(kb)).await?
                    }
                    Err(err) => return Err(err),
                };
            if migrated || !recorded_prompt {
                record_window_prompt_message(storage, &next.campaign_id, &next.id, sent.id).await;
            }
            if let Some(id) = delivery_id {
                let _ = storage.mark_delivery_progress(id, vote_part_idx + 1).await;
            }
        }
    }
    if start_part <= vote_part_idx {
        if !res.delivered_secrets.is_empty() {
            crate::v012::send_secret_teasers(bot, &ctx.metrics, target, &res.delivered_secrets)
                .await;
        }
        if !res.leveled_up_users.is_empty()
            && let Ok(chars) = storage.list_characters(&res.campaign_id).await
        {
            for uid in &res.leveled_up_users {
                if let Some(sheet) = chars.iter().find(|c| c.owner == *uid) {
                    let html = format!(
                        "⬆️ <b>{}</b> может перейти на уровень {}! Выберите перк:",
                        escape_html(&sheet.name),
                        (sheet.level + 1).min(3)
                    );
                    let kb = crate::v012::level_perk_keyboard(sheet);
                    let _ = send_text_html(bot, &ctx.metrics, target, &html, Some(kb)).await;
                }
            }
        }
        if res.is_campaign_finished {
            crate::v012::restore_all_member_tags(bot, storage, target.chat_id.0).await;
        } else if let Ok(chars) = storage.list_characters(&res.campaign_id).await
            && chars.iter().any(CharacterSheet::is_unconscious)
            && let Some(kb) = crate::v012::party_support_keyboard(&chars)
        {
            let _ = send_text_html(
                bot,
                &ctx.metrics,
                target,
                "<i>Один из героев без сознания. Помогите союзнику кнопкой ниже.</i>",
                Some(kb),
            )
            .await;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
pub(crate) async fn send_short_resolution_parts(
    bot: &TgBot,
    mut target: ChatTarget,
    ctx: &BotContext,
    delivery_id: Option<&str>,
    res: &WindowResolution,
    start_part: u32,
    is_private: bool,
) -> ResponseResult<()> {
    let storage = &ctx.coordinator.storage;
    let post = crate::short_post::render_short_resolution(res, is_private);
    let detail = format!(
        "kind={} prose_words={} visible_chars={} has_journal={}",
        post.kind.as_str(),
        post.prose_words,
        post.visible_chars,
        post.journal_html.is_some()
    );
    dnd_telemetry::log_biz_event(
        "short_post_rendered",
        target.chat_id.0,
        None,
        Some(&res.campaign_id.0),
        &detail,
    );

    let mut main_sent_id: Option<MessageId> = None;
    let mut sent_main: Option<Message> = None;
    let mut kb_for_cover: Option<InlineKeyboardMarkup> = None;
    if start_part == 0 {
        let mut rows = Vec::new();
        if !res.is_campaign_finished
            && let Some(next) = &res.next_window
            && let Some(vote) = &next.vote
        {
            let expires_at = callback_expiry_for_window(next, now_ms());
            let short_labels = crate::short_post::short_vote_button_labels(&vote.options);
            for (option, short_label) in vote.options.iter().zip(short_labels) {
                let token = short_token();
                if storage
                    .put_ui_callback(&UiCallback {
                        token: token.clone(),
                        campaign_id: next.campaign_id.clone(),
                        user_id: SHARED_BUTTON_USER,
                        action_kind: "vote".to_string(),
                        payload: json!({ "option_id": option.id, "window_id": next.id.0 }),
                        expires_at_ms: expires_at,
                    })
                    .await
                    .is_ok()
                {
                    rows.push(vec![InlineKeyboardButton::callback(
                        short_label,
                        format!("{CB_PREFIX_VOTE}{token}"),
                    )]);
                }
            }
            if !vote.options.is_empty() && rows.is_empty() {
                return Err(teloxide::RequestError::Io(Arc::new(std::io::Error::other(
                    "failed to persist vote ui_callbacks",
                ))));
            }
        }
        let allows_scene_kb = res
            .post_decision
            .as_ref()
            .is_none_or(|d| d.allows_action_keyboard);
        let mut scene_item_offers = 0u64;
        if !res.is_campaign_finished
            && allows_scene_kb
            && let Some(next) = &res.next_window
            && next.kind == dnd_domain::window::WindowKind::Action
        {
            let chars = storage
                .list_characters(&next.campaign_id)
                .await
                .unwrap_or_default();
            if let Some((scene_kb, offers)) =
                crate::scene_controls::published::publish_keyboard_with_item_count(
                    ctx,
                    next,
                    &chars,
                    Some(&post.main_html),
                )
                .await
            {
                let reserve_details = usize::from(res.turn_record_id.is_some());
                let max_scene_rows = 3usize.saturating_sub(rows.len() + reserve_details);
                if max_scene_rows > 0 {
                    scene_item_offers = offers;
                }
                rows.extend(scene_kb.inline_keyboard.into_iter().take(max_scene_rows));
            }
        }
        if let Some(rec_id) = res.turn_record_id.as_deref() {
            rows.push(vec![crate::short_post::details_button(rec_id)]);
        }
        let kb = (!rows.is_empty()).then_some(InlineKeyboardMarkup::new(rows));
        let sent =
            match send_text_html(bot, &ctx.metrics, target, &post.main_html, kb.clone()).await {
                Ok(msg) => msg,
                Err(teloxide::RequestError::MigrateToChatId(new_id)) => {
                    let _ = storage.migrate_chat(target.chat_id.0, new_id.0).await;
                    target.chat_id = new_id;
                    send_text_html(bot, &ctx.metrics, target, &post.main_html, kb.clone()).await?
                }
                Err(err) => return Err(err),
            };
        main_sent_id = Some(sent.id);
        let first_part_recorded = if let Some(id) = delivery_id {
            match storage.mark_first_delivery_part(id).await {
                Ok(recorded) => {
                    if !recorded {
                        tracing::warn!(
                            delivery_id = id,
                            outcome = "cas_lost",
                            "mark_first_delivery_part returned false after initial send"
                        );
                    }
                    recorded
                }
                Err(err) => {
                    tracing::warn!(delivery_id = id, error = %err, "mark_first_delivery_part failed");
                    false
                }
            }
        } else {
            false
        };
        if let Some(next) = res.next_window.as_ref() {
            record_window_prompt_message(storage, &next.campaign_id, &next.id, sent.id).await;
        }
        if first_part_recorded && let Some(keyboard) = kb {
            sent_main = Some(sent);
            kb_for_cover = Some(keyboard);
        }
        if first_part_recorded {
            ctx.metrics.record_play_event_by(
                dnd_telemetry::GameModeLabel::D20,
                dnd_telemetry::PartySizeLabel::from_count(usize::from(res.active_party_size)),
                dnd_telemetry::InputSourceLabel::System,
                dnd_telemetry::PlayEventLabel::ItemOffered,
                scene_item_offers,
            );
        }
    }

    if let Some(journal_html) = post.journal_html.as_deref()
        && start_part <= 1
    {
        let sent =
            match send_text_html_reply(bot, &ctx.metrics, target, journal_html, None, main_sent_id)
                .await
            {
                Ok(msg) => msg,
                Err(teloxide::RequestError::MigrateToChatId(new_id)) => {
                    let _ = storage.migrate_chat(target.chat_id.0, new_id.0).await;
                    target.chat_id = new_id;
                    send_text_html(bot, &ctx.metrics, target, journal_html, None).await?
                }
                Err(err) => return Err(err),
            };
        if let Some(id) = delivery_id
            && let Err(err) = storage.mark_delivery_progress(id, 2).await
        {
            tracing::warn!(delivery_id = id, error = %err, "mark_delivery_progress(2) failed");
        }
        if main_sent_id.is_none()
            && let Some(next) = res.next_window.as_ref()
        {
            record_window_prompt_message(storage, &next.campaign_id, &next.id, sent.id).await;
        }
    }

    if let (Some(sent_main), Some(kb_for_cover)) = (sent_main, kb_for_cover) {
        crate::illustrations::decorate_scene_entry(ctx, bot, &sent_main, &post, kb_for_cover, res)
            .await;
    }

    let side_effect_boundary = if post.journal_html.is_some() { 2 } else { 1 };
    if start_part <= side_effect_boundary {
        send_resolution_followups(bot, target, ctx, res).await;
        if let Some(id) = delivery_id
            && let Err(err) = storage
                .mark_delivery_progress(id, side_effect_boundary + 1)
                .await
        {
            tracing::warn!(delivery_id = id, error = %err, "mark_delivery_progress(followups) failed");
        }
    }
    Ok(())
}

pub(crate) async fn send_resolution_followups(
    bot: &TgBot,
    target: ChatTarget,
    ctx: &BotContext,
    res: &WindowResolution,
) {
    let storage = &ctx.coordinator.storage;
    if !res.delivered_secrets.is_empty() {
        crate::v012::send_secret_teasers(bot, &ctx.metrics, target, &res.delivered_secrets).await;
    }
    if !res.leveled_up_users.is_empty()
        && let Ok(chars) = storage.list_characters(&res.campaign_id).await
    {
        for uid in &res.leveled_up_users {
            if let Some(sheet) = chars.iter().find(|c| c.owner == *uid) {
                let html = format!(
                    "⬆️ <b>{}</b> может перейти на уровень {}. Выберите перк кнопками ниже.",
                    escape_html(&sheet.name),
                    (sheet.level + 1).min(3)
                );
                let kb = crate::v012::level_perk_keyboard(sheet);
                let _ = send_text_html(bot, &ctx.metrics, target, &html, Some(kb)).await;
            }
        }
    }
    if res.is_campaign_finished {
        crate::v012::restore_all_member_tags(bot, storage, target.chat_id.0).await;
    } else if let Ok(chars) = storage.list_characters(&res.campaign_id).await
        && chars.iter().any(CharacterSheet::is_unconscious)
        && let Some(kb) = crate::v012::party_support_keyboard(&chars)
    {
        let _ = send_text_html(
            bot,
            &ctx.metrics,
            target,
            "<i>Один из героев без сознания. Помогите союзнику кнопкой ниже.</i>",
            Some(kb),
        )
        .await;
    }
}

/// Spawn slow LLM window resolution off the per-chat `Dispatcher` queue so the chat stays responsive.
pub(crate) fn spawn_window_resolution(
    bot: TgBot,
    target: ChatTarget,
    ctx: Arc<BotContext>,
    campaign_id: CampaignId,
    window_id: WindowId,
    vote_msg_to_clear: Option<MessageId>,
    close_detail: &'static str,
) {
    let span = tracing::info_span!(
        parent: None,
        "turn.resolve",
        chat_id = redact_chat_id_for_log(target.chat_id.0),
        campaign_id = %campaign_id.0,
        window_id = %window_id.0,
        close_detail = close_detail,
    );
    span.follows_from(tracing::Span::current());
    let tasks_ctx = ctx.clone();
    tasks_ctx.tasks.spawn(
        async move {
            let lock = ctx.campaign_resolve_lock(&campaign_id).await;
            let _guard = lock.lock().await;
            let _typing = TypingGuard::start(&bot, target, ctx.metrics.clone());
            let t_res = Instant::now();
            let resolving =
                ctx.coordinator
                    .close_and_resolve_window_for(&campaign_id, &window_id, now_ms());
            tokio::pin!(resolving);
            let mut waiting_msg: Option<(teloxide::types::ChatId, MessageId)> = None;
            let outcome = tokio::select! {
                biased;
                res = &mut resolving => res,
                () = tokio::time::sleep(std::time::Duration::from_millis(2500)) => {
                    let (sent_res, res) = tokio::join!(
                        send_text_html(
                            &bot,
                            &ctx.metrics,
                            target,
                            "<i>Мастер подводит итог хода…</i>",
                            None,
                        ),
                        resolving.as_mut()
                    );
                    if let Ok(sent) = sent_res {
                        waiting_msg = Some((sent.chat.id, sent.id));
                    }
                    res
                }
            };
            if let Some((chat_id, msg_id)) = waiting_msg
                && bot.delete_message(chat_id, msg_id).send().await.is_err()
            {
                schedule_service_cleanup(&bot, &ctx, chat_id, msg_id).await;
            }
            match outcome {
                Ok(res) => {
                    ctx.metrics
                        .record_turn_resolution(t_res.elapsed().as_secs_f64());
                    ctx.metrics.record_window_closed(WindowCloseLabel::Early);
                    if let Some(msg_id) = vote_msg_to_clear {
                        clear_inline_buttons(&bot, &ctx.metrics, target.chat_id, msg_id).await;
                    }
                    log_biz_event(
                        "window_closed_early",
                        target.chat_id.0,
                        None,
                        Some(&campaign_id.0),
                        close_detail,
                    );
                    deliver_resolution_with_outbox(&bot, target, &ctx, &res).await;
                }
                Err(EngineError::OneshotResolving | EngineError::NoOpenWindow) => {}
                Err(err) => {
                    let _ = report_error_with_ctx(&bot, target, &ctx, err).await;
                }
            }
        }
        .instrument(span),
    );
}

pub(crate) async fn handle_deleted_topic_fallback(
    bot: &TgBot,
    ctx: &Arc<BotContext>,
    delivery_id: &str,
    chat_id: i64,
    res: &WindowResolution,
    start_part: u32,
) {
    let storage = &ctx.coordinator.storage;
    let general = ChatTarget::from_db(chat_id, None);
    let _ = storage.set_campaign_thread_id(&res.campaign_id, None).await;
    let _ = send_plain(
        bot,
        &ctx.metrics,
        general,
        "Топик, в котором шла игра, был удален. Партия перенесена в основной чат (перенести в другой топик можно командой /topic).",
    )
    .await;
    match send_resolution_parts(bot, general, ctx, Some(delivery_id), res, start_part).await {
        Ok(()) => {
            let now_done = now_ms();
            if matches!(
                storage.mark_delivery_succeeded(delivery_id, now_done).await,
                Ok(true)
            ) {
                let short_post = (is_short_delivery_active(ctx, chat_id).await && !res.auto_paused)
                    .then(|| crate::short_post::render_short_resolution(res, chat_id > 0));
                record_delivery_committed(&ctx.metrics, res, now_done, short_post.as_ref());
            }
        }
        Err(fallback_err) => {
            tracing::warn!(
                chat_id = redact_chat_id_for_log(chat_id),
                campaign_id = %res.campaign_id.0,
                delivery_id = %delivery_id,
                error = %fallback_err,
                "fallback delivery to General after deleted topic failed; freezing campaign"
            );
            let closed = storage
                .close_open_windows_for_campaign(&res.campaign_id)
                .await;
            if matches!(closed, Ok(n) if n > 0) {
                record_campaign_abandoned_once(
                    storage,
                    &ctx.metrics,
                    &res.campaign_id,
                    dnd_telemetry::PartySizeLabel::from_count(usize::from(res.active_party_size)),
                    dnd_telemetry::InputSourceLabel::System,
                )
                .await;
            }
            if storage.mark_delivery_dead(delivery_id).await.is_ok() {
                record_system_event(
                    &ctx.metrics,
                    res,
                    dnd_telemetry::PlayEventLabel::DeliveryDead,
                );
            }
        }
    }
}

#[allow(clippy::too_many_lines)]
pub(crate) async fn deliver_resolution_with_outbox(
    bot: &TgBot,
    target: ChatTarget,
    ctx: &Arc<BotContext>,
    res: &WindowResolution,
) {
    let now = now_ms();
    let storage = &ctx.coordinator.storage;
    let delivery_id = if let Some(existing_id) = res.outbox_delivery_id.as_deref() {
        existing_id.to_owned()
    } else {
        let payload_json = match serde_json::to_value(res) {
            Ok(val) => val,
            Err(err) => {
                tracing::warn!(window_id = %res.window_id.0, "serialize resolution for outbox: {err}");
                let _ = send_resolution_parts(bot, target, ctx, None, res, 0).await;
                return;
            }
        };
        let delivery = PendingDelivery {
            id: res.window_id.0.clone(),
            campaign_id: res.campaign_id.clone(),
            chat_id: target.chat_id.0,
            thread_id: target.thread_id_i32(),
            payload_json,
            attempts: 0,
            // Lease the row so deadline_sweeper cannot race with this in-flight delivery.
            next_attempt_at_ms: now.saturating_add(DELIVERY_CLAIM_LEASE_MS),
            sent_parts: 0,
        };
        if let Err(err) = storage.enqueue_pending_delivery(&delivery).await {
            tracing::warn!(window_id = %res.window_id.0, "enqueue_pending_delivery: {err}");
        }
        delivery.id
    };

    match send_resolution_parts(bot, target, ctx, Some(&delivery_id), res, 0).await {
        Ok(()) => {
            let now_done = now_ms();
            match storage
                .mark_delivery_succeeded(&delivery_id, now_done)
                .await
            {
                Ok(true) => {
                    let short_post = (is_short_delivery_active(ctx, target.chat_id.0).await
                        && !res.auto_paused)
                        .then(|| {
                            crate::short_post::render_short_resolution(res, target.chat_id.0 > 0)
                        });
                    record_delivery_committed(&ctx.metrics, res, now_done, short_post.as_ref());
                }
                Ok(false) => {}
                Err(err) => {
                    tracing::warn!(window_id = %res.window_id.0, "mark_delivery_succeeded: {err}");
                }
            }
        }
        Err(err) => {
            if is_chat_gone(&err) {
                tracing::warn!(
                    chat_id = redact_chat_id_for_log(target.chat_id.0),
                    window_id = %res.window_id.0,
                    "chat gone during delivery, marking chat left: {err}"
                );
                abandon_chat_and_mark_left(storage, &ctx.metrics, target.chat_id.0).await;
                if storage.mark_delivery_dead(&delivery_id).await.is_ok() {
                    record_system_event(
                        &ctx.metrics,
                        res,
                        dnd_telemetry::PlayEventLabel::DeliveryDead,
                    );
                }
            } else if is_topic_deleted(&err) {
                tracing::warn!(
                    chat_id = redact_chat_id_for_log(target.chat_id.0),
                    campaign_id = %res.campaign_id.0,
                    window_id = %res.window_id.0,
                    "topic deleted during delivery, falling back to General: {err}"
                );
                handle_deleted_topic_fallback(bot, ctx, &delivery_id, target.chat_id.0, res, 0)
                    .await;
            } else {
                if is_topic_closed(&err) {
                    tracing::warn!(
                        chat_id = redact_chat_id_for_log(target.chat_id.0),
                        window_id = %res.window_id.0,
                        "topic temporarily closed during delivery, queued for retry: {err}"
                    );
                } else {
                    tracing::warn!(
                        chat_id = redact_chat_id_for_log(target.chat_id.0),
                        window_id = %res.window_id.0,
                        "resolution delivery failed, queued for retry: {err}"
                    );
                }
                let next_at = now_ms().saturating_add(delivery_retry_delay_ms(0));
                if let Err(mark_err) = storage.mark_delivery_failed(&delivery_id, next_at).await {
                    tracing::warn!(window_id = %res.window_id.0, "mark_delivery_failed: {mark_err}");
                } else {
                    record_system_event(
                        &ctx.metrics,
                        res,
                        dnd_telemetry::PlayEventLabel::DeliveryFailed,
                    );
                }
            }
        }
    }
}

#[allow(clippy::too_many_lines)]
pub(crate) async fn retry_pending_deliveries(bot: &TgBot, ctx: &Arc<BotContext>, now: u64) {
    let storage = &ctx.coordinator.storage;
    let due = match storage
        .claim_due_deliveries(now, DELIVERY_CLAIM_LEASE_MS, MAX_DELIVERY_ATTEMPTS, 20)
        .await
    {
        Ok(list) => list,
        Err(err) => {
            tracing::warn!("claim_due_deliveries: {err}");
            return;
        }
    };
    for delivery in due {
        let Ok(res) = serde_json::from_value::<WindowResolution>(delivery.payload_json) else {
            tracing::error!(
                chat_id = redact_chat_id_for_log(delivery.chat_id),
                delivery_id = %delivery.id,
                "marking corrupt pending delivery dead"
            );
            let _ = storage.mark_delivery_dead(&delivery.id).await;
            maybe_notify_admin_dead_outbox(
                bot,
                ctx,
                &delivery.id,
                delivery.chat_id,
                "corrupt pending_deliveries payload_json",
            )
            .await;
            continue;
        };
        let target = ChatTarget::from_db(delivery.chat_id, delivery.thread_id);
        match send_resolution_parts(
            bot,
            target,
            ctx,
            Some(&delivery.id),
            &res,
            delivery.sent_parts,
        )
        .await
        {
            Ok(()) => {
                let now_done = now_ms();
                match storage
                    .mark_delivery_succeeded(&delivery.id, now_done)
                    .await
                {
                    Ok(true) => {
                        let short_post = (is_short_delivery_active(ctx, delivery.chat_id).await
                            && !res.auto_paused)
                            .then(|| {
                                crate::short_post::render_short_resolution(
                                    &res,
                                    delivery.chat_id > 0,
                                )
                            });
                        record_delivery_committed(
                            &ctx.metrics,
                            &res,
                            now_done,
                            short_post.as_ref(),
                        );
                    }
                    Ok(false) => {}
                    Err(err) => {
                        tracing::warn!(delivery_id = %delivery.id, "mark_delivery_succeeded: {err}");
                    }
                }
                tracing::info!(
                    chat_id = redact_chat_id_for_log(delivery.chat_id),
                    delivery_id = %delivery.id,
                    attempts = delivery.attempts + 1,
                    "delivered queued resolution from outbox"
                );
            }
            Err(err) => {
                if is_chat_gone(&err) {
                    tracing::warn!(
                        chat_id = redact_chat_id_for_log(delivery.chat_id),
                        delivery_id = %delivery.id,
                        "chat gone during outbox retry, marking chat left: {err}"
                    );
                    abandon_chat_and_mark_left(storage, &ctx.metrics, delivery.chat_id).await;
                    if storage.mark_delivery_dead(&delivery.id).await.is_ok() {
                        record_system_event(
                            &ctx.metrics,
                            &res,
                            dnd_telemetry::PlayEventLabel::DeliveryDead,
                        );
                    }
                } else if is_topic_deleted(&err) {
                    tracing::warn!(
                        chat_id = redact_chat_id_for_log(delivery.chat_id),
                        campaign_id = %delivery.campaign_id.0,
                        delivery_id = %delivery.id,
                        "topic deleted during outbox retry, falling back to General: {err}"
                    );
                    handle_deleted_topic_fallback(
                        bot,
                        ctx,
                        &delivery.id,
                        delivery.chat_id,
                        &res,
                        delivery.sent_parts,
                    )
                    .await;
                } else if delivery.attempts + 1 >= MAX_DELIVERY_ATTEMPTS {
                    let err_str = err.to_string();
                    tracing::error!(
                        chat_id = redact_chat_id_for_log(delivery.chat_id),
                        delivery_id = %delivery.id,
                        attempts = delivery.attempts + 1,
                        "outbox retries exhausted; moving delivery to dead-letter: {err_str}"
                    );
                    if storage.mark_delivery_dead(&delivery.id).await.is_ok() {
                        record_system_event(
                            &ctx.metrics,
                            &res,
                            dnd_telemetry::PlayEventLabel::DeliveryDead,
                        );
                    }
                    maybe_notify_admin_dead_outbox(
                        bot,
                        ctx,
                        &delivery.id,
                        delivery.chat_id,
                        &err_str,
                    )
                    .await;
                } else {
                    let next_at =
                        now_ms().saturating_add(delivery_retry_delay_ms(delivery.attempts));
                    if let Err(mark_err) = storage.mark_delivery_failed(&delivery.id, next_at).await
                    {
                        tracing::warn!(delivery_id = %delivery.id, "mark_delivery_failed: {mark_err}");
                    } else {
                        record_system_event(
                            &ctx.metrics,
                            &res,
                            dnd_telemetry::PlayEventLabel::DeliveryFailed,
                        );
                    }
                    tracing::warn!(
                        chat_id = redact_chat_id_for_log(delivery.chat_id),
                        delivery_id = %delivery.id,
                        attempts = delivery.attempts + 1,
                        "outbox retry failed: {err}"
                    );
                }
            }
        }
    }
}

pub(crate) fn has_waiting_players(window: &ActionWindow) -> bool {
    match window.kind {
        WindowKind::Action => window.slots.values().any(|s| {
            matches!(
                s,
                PlayerSlotState::Pending | PlayerSlotState::ActionRecorded { ready: false, .. }
            )
        }),
        WindowKind::Vote => window.slots.iter().any(|(u, s)| {
            !matches!(s, PlayerSlotState::Paused { .. })
                && window
                    .vote
                    .as_ref()
                    .is_none_or(|v| !v.votes.contains_key(u))
        }),
    }
}

pub(crate) const LIVE_QUORUM_REMINDER_DELAY_MS: u64 = 20 * 60 * 1000;
pub(crate) const LIVE_IDLE_REMINDER_DELAY_MS: u64 = 45 * 60 * 1000;

pub(crate) fn reminder_message_for_window(
    window: &ActionWindow,
    waiting: &str,
    now: u64,
) -> Option<String> {
    let duration = window.deadline_ms.saturating_sub(window.opens_at_ms);
    let is_long = duration > REMINDER_HORIZON_MS.saturating_mul(2);
    if is_long {
        let age_ms = now.saturating_sub(window.opens_at_ms);
        let has_ready_teammate = match window.kind {
            WindowKind::Action => window
                .slots
                .values()
                .any(|s| matches!(s, PlayerSlotState::ActionRecorded { ready: true, .. })),
            WindowKind::Vote => window.vote.as_ref().is_some_and(|v| !v.votes.is_empty()),
        };
        if has_ready_teammate {
            if age_ms < LIVE_QUORUM_REMINDER_DELAY_MS {
                return None;
            }
            Some(format!(
                "<b>Ход продолжается ({}):</b> часть отряда уже готова, ждем остальных (до автопаузы {}).\n{waiting}",
                kind_label(window.kind),
                fmt_remaining(window.deadline_ms, now),
            ))
        } else {
            if age_ms < LIVE_IDLE_REMINDER_DELAY_MS {
                return None;
            }
            Some(format!(
                "<b>Напоминание о ходе ({}):</b> до автопаузы {}.\n{waiting}",
                kind_label(window.kind),
                fmt_remaining(window.deadline_ms, now),
            ))
        }
    } else {
        Some(format!(
            "<b>Напоминание о ходе ({}):</b> осталось {}.\n{waiting}",
            kind_label(window.kind),
            fmt_remaining(window.deadline_ms, now),
        ))
    }
}

pub(crate) async fn send_deadline_reminders(bot: &TgBot, ctx: &Arc<BotContext>, now: u64) {
    let storage = &ctx.coordinator.storage;
    let windows = match storage
        .list_windows_needing_reminder(now, REMINDER_HORIZON_MS)
        .await
    {
        Ok(list) => list,
        Err(err) => {
            tracing::warn!("list_windows_needing_reminder: {err}");
            return;
        }
    };
    for window in windows {
        if !has_waiting_players(&window) {
            let _ = storage
                .mark_window_reminded(&window.campaign_id, &window.id)
                .await;
            continue;
        }
        // Check long-window warm reminder eligibility before extra DB queries for campaign/names.
        if reminder_message_for_window(&window, "", now).is_none() {
            continue;
        }
        let Ok(Some(campaign)) = storage.get_campaign(&window.campaign_id).await else {
            continue;
        };
        let is_private = campaign.telegram_chat_id > 0;
        let names = load_player_names(ctx, &campaign.id).await;
        let waiting = format_waiting_summary(&window, &names, !is_private);
        if waiting.is_empty() {
            let _ = storage
                .mark_window_reminded(&window.campaign_id, &window.id)
                .await;
            continue;
        }
        let Some(text) = reminder_message_for_window(&window, &waiting, now) else {
            continue;
        };
        // Atomically flip `reminded_before_deadline` without overwriting concurrent slot updates.
        match storage
            .mark_window_reminded(&window.campaign_id, &window.id)
            .await
        {
            Ok(true) => {}
            Ok(false) | Err(_) => continue,
        }
        let target = ChatTarget::from_db(campaign.telegram_chat_id, campaign.telegram_thread_id);
        match send_text_html(bot, &ctx.metrics, target, &text, None).await {
            Ok(sent) => {
                schedule_service_cleanup(bot, ctx, target.chat_id, sent.id).await;
            }
            Err(teloxide::RequestError::MigrateToChatId(new_id)) => {
                let _ = storage
                    .migrate_chat(campaign.telegram_chat_id, new_id.0)
                    .await;
                let migrated_target = ChatTarget::from_db(new_id.0, campaign.telegram_thread_id);
                if let Ok(sent) =
                    send_text_html(bot, &ctx.metrics, migrated_target, &text, None).await
                {
                    schedule_service_cleanup(bot, ctx, migrated_target.chat_id, sent.id).await;
                }
            }
            Err(err) if is_chat_gone(&err) => {
                abandon_chat_and_mark_left(storage, &ctx.metrics, campaign.telegram_chat_id).await;
            }
            Err(err) => {
                tracing::debug!(
                    chat_id = redact_chat_id_for_log(campaign.telegram_chat_id),
                    error = %err,
                    "failed to send deadline reminder"
                );
            }
        }
    }
}

pub(crate) async fn deadline_sweeper(bot: TgBot, ctx: Arc<BotContext>, cancel: CancellationToken) {
    let mut ticker = tokio::time::interval(tokio::time::Duration::from_millis(SWEEP_INTERVAL_MS));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = cancel.cancelled() => {
                tracing::info!("deadline_sweeper received shutdown signal");
                return;
            }
            _ = ticker.tick() => {}
        }
        let t0 = Instant::now();
        let now = now_ms();
        ctx.metrics.record_sweeper_heartbeat();
        let storage = &ctx.coordinator.storage;
        if let Ok(pruned) = storage.prune_expired_callbacks(now).await
            && pruned > 0
        {
            tracing::debug!("pruned ui callbacks: {pruned}");
        }
        let _ = storage
            .prune_delivered_outbox(now.saturating_sub(OUTBOX_TOMBSTONE_TTL_MS))
            .await;
        retry_pending_deliveries(&bot, &ctx, now).await;

        // Resolve expired windows BEFORE sending reminders so expired turns don't get a "0m left" ping.
        let t_sweep = Instant::now();
        match ctx.coordinator.sweep_expired_windows(now_ms()).await {
            Ok(resolutions) if !resolutions.is_empty() => {
                let count = f64::from(u32::try_from(resolutions.len()).unwrap_or(1).max(1));
                let per_window_secs = t_sweep.elapsed().as_secs_f64() / count;
                for res in &resolutions {
                    ctx.metrics.record_sweeper_heartbeat();
                    ctx.metrics.record_turn_resolution(per_window_secs);
                    let Ok(Some(campaign)) = storage.get_campaign(&res.campaign_id).await else {
                        continue;
                    };
                    let span = tracing::info_span!(
                        "sweeper.deliver",
                        chat_id = redact_chat_id_for_log(campaign.telegram_chat_id),
                        campaign_id = %campaign.id.0,
                        window_id = %res.window_id.0,
                    );
                    async {
                        ctx.metrics.record_window_closed(WindowCloseLabel::Timeout);
                        log_biz_event(
                            "window_closed_timeout",
                            campaign.telegram_chat_id,
                            None,
                            Some(&campaign.id.0),
                            "sweeper resolved",
                        );
                        deliver_resolution_with_outbox(
                            &bot,
                            ChatTarget::from_db(
                                campaign.telegram_chat_id,
                                campaign.telegram_thread_id,
                            ),
                            &ctx,
                            res,
                        )
                        .await;
                    }
                    .instrument(span)
                    .await;
                }
            }
            Ok(_) => {}
            Err(err) => {
                if err.is_billing_exhausted() {
                    maybe_notify_admin_billing_exhausted(
                        &bot,
                        &ctx,
                        ChatTarget::from_db(0, None),
                        &err.to_string(),
                    )
                    .await;
                }
                tracing::warn!("sweep_expired_windows: {err}");
            }
        }

        send_deadline_reminders(&bot, &ctx, now_ms()).await;
        ctx.metrics.record_sweeper_tick(t0.elapsed().as_secs_f64());
    }
}

#[cfg(test)]
mod opening_tests {
    use super::*;
    use dnd_ai::mock::MockLlmProvider;
    use dnd_domain::scenario::{SceneId, starter_oneshot_ashen_dawn};
    use dnd_domain::window::WindowPreset;
    use dnd_engine::TurnCoordinator;
    use dnd_storage::{Storage, sqlite::SqliteStorage};
    use dnd_telemetry::Metrics;
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::TcpListener;

    async fn capture_opening(
        listener: TcpListener,
        chat_id: i64,
        is_private: bool,
    ) -> serde_json::Value {
        let (stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        assert!(
            line.to_ascii_lowercase()
                .starts_with("post /bot123:test/sendmessage "),
            "{line}"
        );
        let mut content_length = 0;
        loop {
            line.clear();
            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                content_length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; content_length];
        reader.read_exact(&mut body).await.unwrap();
        let chat = if is_private {
            json!({"id": chat_id, "type": "private", "first_name": "Test"})
        } else {
            json!({"id": chat_id, "type": "supergroup", "title": "Test"})
        };
        let response = json!({"ok": true, "result": {
            "message_id": 41, "date": 1, "chat": chat, "text": "Opening"
        }})
        .to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
            response.len()
        );
        reader
            .get_mut()
            .write_all(response.as_bytes())
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    fn loopback_bot(listener: &TcpListener, metrics: Arc<Metrics>) -> TgBot {
        let url = format!("http://{}", listener.local_addr().unwrap());
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let inner = Bot::with_client("123:test", client.clone()).set_api_url(url.parse().unwrap());
        let observer = Arc::new(crate::MetricsRawObserver { metrics });
        let raw = tg_raw::TgRaw::new(client, &url, "123:test", observer);
        tg_raw::StyledBot::new(inner, raw, Arc::new(crate::IronscribeButtonPolicy))
            .throttle(teloxide::adaptors::throttle::Limits::default())
    }

    #[tokio::test]
    async fn start_delivery_uses_public_opening_in_private_and_group_chats() {
        let bundled = starter_oneshot_ashen_dawn();
        let generated_intro = format!(
            "Река прорвала дамбу. Проверьте шлюз, чтобы спасти причал.\n\n{}",
            "Ветер поднимает брызги. ".repeat(18)
        );
        let legacy_intro = "За окном ливень. У камина спорят о пропавших учениках гильдии.";
        let bundled_hook = "расспросите собравшихся";
        let generated_hook = "Проверьте шлюз";
        let generated_scene = Some((true, generated_intro.as_str()));
        for (chat_id, short, saved_scene, expected) in [
            (100, true, None, bundled_hook),
            (-100, true, generated_scene, generated_hook),
            (-101, false, Some((false, "")), bundled_hook),
            (101, false, generated_scene, generated_hook),
            (
                -102,
                true,
                Some((true, "")),
                "выясните, что здесь произошло",
            ),
            (102, true, Some((false, legacy_intro)), bundled_hook),
        ] {
            let storage = SqliteStorage::new("sqlite::memory:").await.unwrap();
            storage.migrate().await.unwrap();
            let coordinator = Arc::new(TurnCoordinator::new(
                Arc::new(storage),
                Arc::new(MockLlmProvider::new(Vec::new())),
                "mock".to_owned(),
                bundled.clone(),
            ));
            let (campaign, window) = coordinator
                .start_oneshot(
                    chat_id,
                    None,
                    UserId(1),
                    WindowPreset::LiveEvening15m,
                    1_000,
                )
                .await
                .unwrap();
            if let Some((generated, intro)) = saved_scene {
                let mut graph = bundled.clone();
                if generated {
                    graph.id = "gen-test-dam".to_owned();
                }
                let scene = graph
                    .scenes
                    .get_mut(&SceneId(window.scene_id.clone()))
                    .unwrap();
                scene.player_intro = intro.to_owned();
                scene.title = "HIDDEN_SCENE_TITLE".to_owned();
                scene.prompt_seed = "HIDDEN_GM_NOTE".to_owned();
                coordinator
                    .storage
                    .save_campaign_scenario(&campaign.id, &graph)
                    .await
                    .unwrap();
            }
            let metrics = Arc::new(Metrics::new("test", "sqlite"));
            let ctx = BotContext::new(coordinator, metrics).with_short_delivery_enabled(short);
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let bot = loopback_bot(&listener, ctx.metrics.clone());
            let private = chat_id > 0;
            let server = tokio::spawn(capture_opening(listener, chat_id, private));
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                send_started_oneshot(
                    &bot,
                    ChatTarget::from_db(chat_id, None),
                    &ctx,
                    &campaign,
                    &window,
                    private,
                    1_000,
                ),
            )
            .await
            .unwrap()
            .unwrap();
            let request = server.await.unwrap();
            let text = request["text"].as_str().unwrap();
            assert!(text.contains(expected), "{text}");
            let hint = if private {
                "напишите действие"
            } else {
                "ответьте"
            };
            assert!(text.to_lowercase().contains(hint), "{text}");
            assert!(!text.contains("HIDDEN_"));
            assert!(request["reply_markup"]["inline_keyboard"].is_array());
        }
    }

    #[tokio::test]
    async fn full_delivery_keeps_single_paragraph_intro_order() {
        let bundled = starter_oneshot_ashen_dawn();
        let first_sentence = "Первая строка ливня стучит по крыше гильдии.";
        let last_sentence = "У камина спорят о пропавших учениках и цене молчания.";
        let long_intro = format!(
            "{first_sentence} {}{last_sentence}",
            "Между строк повторяется одна и та же тревога. ".repeat(12)
        );
        for added in [first_sentence, last_sentence, long_intro.as_str()] {
            assert!(!added.contains('ё'), "added string has ё: {added}");
            assert!(!added.contains('Ё'), "added string has Ё: {added}");
            assert!(!added.contains('—'), "added string has em dash: {added}");
        }
        let storage = SqliteStorage::new("sqlite::memory:").await.unwrap();
        storage.migrate().await.unwrap();
        let coordinator = Arc::new(TurnCoordinator::new(
            Arc::new(storage),
            Arc::new(MockLlmProvider::new(Vec::new())),
            "mock".to_owned(),
            bundled.clone(),
        ));
        let (campaign, window) = coordinator
            .start_oneshot(103, None, UserId(1), WindowPreset::LiveEvening15m, 1_000)
            .await
            .unwrap();
        let mut graph = bundled.clone();
        let scene = graph
            .scenes
            .get_mut(&SceneId(window.scene_id.clone()))
            .unwrap();
        scene.player_intro = long_intro.clone();
        coordinator
            .storage
            .save_campaign_scenario(&campaign.id, &graph)
            .await
            .unwrap();
        let metrics = Arc::new(Metrics::new("test", "sqlite"));
        let ctx = BotContext::new(coordinator, metrics).with_short_delivery_enabled(false);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bot = loopback_bot(&listener, ctx.metrics.clone());
        let server = tokio::spawn(capture_opening(listener, 103, true));
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            send_started_oneshot(
                &bot,
                ChatTarget::from_db(103, None),
                &ctx,
                &campaign,
                &window,
                true,
                1_000,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let request = server.await.unwrap();
        let text = request["text"].as_str().unwrap();
        let first_pos = text
            .find(first_sentence)
            .expect("first sentence was lost in full delivery");
        let last_pos = text
            .find(last_sentence)
            .expect("last sentence was lost in full delivery");
        assert!(first_pos < last_pos, "intro order was reordered: {text}");
        assert!(text.contains("Что делаете?"));
        if let Some((intro_region, _)) = text.split_once("\n<b>Что делаете?</b>") {
            assert!(!intro_region.contains('ё'), "{intro_region}");
            assert!(!intro_region.contains('Ё'), "{intro_region}");
            assert!(!intro_region.contains('—'), "{intro_region}");
        }
    }
}

#[cfg(test)]
mod delivery_committed_tests {
    use super::*;
    use dnd_domain::model::CampaignTone;
    use dnd_storage::{PendingDelivery, sqlite::SqliteStorage};
    use dnd_telemetry::{Metrics, PlayEventLabel};

    fn test_resolution() -> WindowResolution {
        WindowResolution {
            window_id: WindowId("w-1".into()),
            campaign_id: CampaignId("camp-1".into()),
            narration: String::new(),
            roll_summaries: Vec::new(),
            next_scene_id: "bridge-scene".into(),
            next_window: None,
            is_campaign_finished: false,
            state_changes: Vec::new(),
            next_scene_intro: None,
            summary: None,
            outbox_delivery_id: None,
            delivered_secrets: Vec::new(),
            leveled_up_users: Vec::new(),
            advanced_to_act: None,
            turn_record_id: None,
            next_scene_kind: None,
            urgent_combat: false,
            nearest_counter: None,
            post_decision: None,
            public_story: None,
            card_version: 0,
            finish_outcome: None,
            finale_summary: None,
            choice_facts: Vec::new(),
            clock_shift: None,
            campaign_tone: CampaignTone::Classic,
            active_party_size: 3,
            overdue_close_lag_ms: Some(250),
            committed_at_ms: Some(1_000),
            deadline_dropped_slots: 0,
            auto_paused: false,
            items_spent_count: 0,
        }
    }

    #[tokio::test]
    async fn committed_emits_scene_once_through_storage_ack_gate() {
        use dnd_domain::model::{
            Campaign, CampaignMode, CampaignSettings, CombatMode, Locale, RulesetKind, TurnNumber,
            TurnTriggerMode, UserId,
        };
        use dnd_storage::Storage as _;

        let storage = SqliteStorage::new("sqlite::memory:").await.unwrap();
        storage.migrate().await.unwrap();
        let res = test_resolution();
        let camp = Campaign {
            id: res.campaign_id.clone(),
            telegram_chat_id: -1001,
            telegram_thread_id: None,
            name: "Test".into(),
            settings: CampaignSettings {
                ruleset: RulesetKind::Srd2014,
                combat_mode: CombatMode::TheaterOfTheMind,
                turn_trigger: TurnTriggerMode::Explicit,
                locale: Locale::Ru,
                show_en_terms_hint: false,
                window_preset: dnd_domain::window::WindowPreset::Standard12h,
                campaign_mode: CampaignMode::Oneshot,
                tone: CampaignTone::Classic,
            },
            owner: UserId(1),
            members: std::collections::BTreeMap::new(),
            turn: TurnNumber(1),
            version: 0,
            initiative_order: Vec::new(),
            active_character: None,
        };
        storage.upsert_campaign(&camp).await.unwrap();
        let delivery = PendingDelivery {
            id: "del-1".into(),
            campaign_id: res.campaign_id.clone(),
            chat_id: -1001,
            thread_id: None,
            payload_json: serde_json::to_value(&res).unwrap(),
            attempts: 0,
            next_attempt_at_ms: 1_000,
            sent_parts: 0,
        };
        storage.enqueue_pending_delivery(&delivery).await.unwrap();

        let metrics = Metrics::new("test", "sqlite");
        let now_done = 2_000;
        if storage
            .mark_delivery_succeeded("del-1", now_done)
            .await
            .unwrap()
        {
            record_delivery_committed(&metrics, &res, now_done, None);
        }
        if storage
            .mark_delivery_succeeded("del-1", now_done + 500)
            .await
            .unwrap()
        {
            record_delivery_committed(&metrics, &res, now_done + 500, None);
        }

        let out = metrics.encode_openmetrics();
        assert!(out.contains("event=\"SceneDelivered\"} 1"));
        assert!(out.contains("stage=\"CommitToDelivery\""));
        assert!(out.contains("stage=\"OverdueCloseLag\""));
    }

    #[test]
    fn transient_failure_records_delivery_failed_once() {
        let metrics = Metrics::new("test", "sqlite");
        record_system_event(&metrics, &test_resolution(), PlayEventLabel::DeliveryFailed);
        let out = metrics.encode_openmetrics();
        assert!(out.contains("event=\"DeliveryFailed\"} 1"));
    }

    fn test_campaign(id: &str, chat_id: i64) -> Campaign {
        use dnd_domain::model::{
            CampaignMode, CampaignSettings, CombatMode, Locale, RulesetKind, TurnNumber,
            TurnTriggerMode,
        };

        Campaign {
            id: CampaignId(id.to_owned()),
            telegram_chat_id: chat_id,
            telegram_thread_id: None,
            name: "Test".into(),
            settings: CampaignSettings {
                ruleset: RulesetKind::Srd2014,
                combat_mode: CombatMode::TheaterOfTheMind,
                turn_trigger: TurnTriggerMode::Explicit,
                locale: Locale::Ru,
                show_en_terms_hint: false,
                window_preset: dnd_domain::window::WindowPreset::Standard12h,
                campaign_mode: CampaignMode::Oneshot,
                tone: CampaignTone::Classic,
            },
            owner: UserId(1),
            members: std::collections::BTreeMap::from([(UserId(1), CampaignRole::Owner)]),
            turn: TurnNumber(1),
            version: 0,
            initiative_order: Vec::new(),
            active_character: None,
        }
    }

    fn test_window(id: &str, campaign_id: &str, status: WindowStatus) -> ActionWindow {
        ActionWindow {
            id: WindowId(id.to_owned()),
            campaign_id: CampaignId(campaign_id.to_owned()),
            scene_id: "bridge-scene".into(),
            kind: WindowKind::Action,
            status,
            opens_at_ms: 1_000,
            deadline_ms: 100_000,
            version: 0,
            scoreboard_message_id: None,
            slots: std::collections::BTreeMap::from([(UserId(1), PlayerSlotState::Pending)]),
            vote: None,
            closing_started_at_ms: None,
            resolve_attempts: 0,
            next_retry_at_ms: None,
            reminded_before_deadline: false,
        }
    }

    #[tokio::test]
    async fn abandon_chat_and_supersede_record_campaign_abandoned_at_most_once() {
        use dnd_storage::Storage as _;
        use dnd_telemetry::{InputSourceLabel, PartySizeLabel};

        let sqlite = SqliteStorage::new("sqlite::memory:").await.unwrap();
        sqlite.migrate().await.unwrap();
        let storage: Arc<dyn dnd_storage::Storage> = Arc::new(sqlite);
        let camp = test_campaign("camp-abandon-1", -1001);
        storage.upsert_campaign(&camp).await.unwrap();
        storage
            .upsert_window(&test_window(
                "w-open-1",
                "camp-abandon-1",
                WindowStatus::Open,
            ))
            .await
            .unwrap();

        let metrics = Metrics::new("test", "sqlite");
        tokio::join!(
            abandon_chat_and_mark_left(&storage, &metrics, -1001),
            abandon_chat_and_mark_left(&storage, &metrics, -1001),
            record_campaign_abandoned_once(
                &storage,
                &metrics,
                &camp.id,
                PartySizeLabel::Solo,
                InputSourceLabel::System,
            ),
        );
        abandon_chat_and_mark_left(&storage, &metrics, -1001).await;

        let out = metrics.encode_openmetrics();
        let lines: Vec<&str> = out
            .lines()
            .filter(|l| l.contains("event=\"CampaignAbandoned\""))
            .collect();
        assert_eq!(lines.len(), 1, "{out}");
        assert!(lines[0].ends_with(" 1"), "{lines:?}");
    }

    #[tokio::test]
    async fn unfinished_paused_campaign_party_distinguishes_states() {
        use dnd_domain::event::GameEvent;
        use dnd_domain::model::CharacterId;
        use dnd_rules::pregens::{PregenArchetype, build_pregen};
        use dnd_storage::Storage as _;
        use dnd_telemetry::PartySizeLabel;

        let sqlite = SqliteStorage::new("sqlite::memory:").await.unwrap();
        sqlite.migrate().await.unwrap();
        let storage: Arc<dyn dnd_storage::Storage> = Arc::new(sqlite);

        // (a) Open window -> None.
        let camp_open = test_campaign("camp-open", -1001);
        storage.upsert_campaign(&camp_open).await.unwrap();
        storage
            .upsert_window(&test_window("w-open", "camp-open", WindowStatus::Open))
            .await
            .unwrap();
        assert!(
            crate::bot::unfinished_paused_campaign_party(&storage, -1001)
                .await
                .is_none()
        );

        // (b) Closed window + CampaignFinished -> None.
        storage
            .close_open_windows_for_campaign(&camp_open.id)
            .await
            .unwrap();
        storage
            .append_event(
                &GameEvent::CampaignFinished {
                    campaign_id: camp_open.id.clone(),
                    outcome: "win".into(),
                    summary: "ok".into(),
                },
                1_000,
            )
            .await
            .unwrap();
        assert!(
            crate::bot::unfinished_paused_campaign_party(&storage, -1001)
                .await
                .is_none()
        );

        // (c) Closed window, no CampaignFinished, but TPK (all hp_current <= 0) -> None.
        let camp_tpk = test_campaign("camp-tpk", -1002);
        storage.upsert_campaign(&camp_tpk).await.unwrap();
        storage
            .upsert_window(&test_window("w-tpk", "camp-tpk", WindowStatus::Closed))
            .await
            .unwrap();
        let mut fallen = build_pregen(
            PregenArchetype::Fighter,
            CharacterId("hero-tpk".into()),
            camp_tpk.id.clone(),
            UserId(1),
        );
        fallen.hp_current = 0;
        storage.upsert_character(&fallen).await.unwrap();
        assert!(
            crate::bot::unfinished_paused_campaign_party(&storage, -1002)
                .await
                .is_none()
        );

        // (d) Closed window, alive hero, no CampaignFinished -> Some((id, Solo)).
        let camp_paused = test_campaign("camp-paused", -1003);
        storage.upsert_campaign(&camp_paused).await.unwrap();
        storage
            .upsert_window(&test_window(
                "w-paused",
                "camp-paused",
                WindowStatus::Closed,
            ))
            .await
            .unwrap();
        let mut alive = build_pregen(
            PregenArchetype::Fighter,
            CharacterId("hero-alive".into()),
            camp_paused.id.clone(),
            UserId(1),
        );
        alive.hp_current = 10;
        storage.upsert_character(&alive).await.unwrap();
        assert_eq!(
            crate::bot::unfinished_paused_campaign_party(&storage, -1003).await,
            Some((camp_paused.id, PartySizeLabel::Solo))
        );
    }

    #[tokio::test]
    async fn warm_reminder_timing_and_quorum_messaging() {
        use dnd_storage::Storage as _;
        let storage = SqliteStorage::new("sqlite::memory:").await.unwrap();
        storage.migrate().await.unwrap();
        let camp = test_campaign("camp-rem", -2001);
        storage.upsert_campaign(&camp).await.unwrap();
        storage
            .upsert_bot_chat(-2001, "supergroup", Some("Party"), "active", 1_000)
            .await
            .unwrap();

        let opens_at = 1_000_000_u64;
        let twelve_h = 12 * 60 * 60 * 1000_u64;
        let mut long_win = test_window("w-long", "camp-rem", WindowStatus::Open);
        long_win.opens_at_ms = opens_at;
        long_win.deadline_ms = opens_at + twelve_h;
        long_win.slots.insert(UserId(1), PlayerSlotState::Pending);
        long_win.slots.insert(UserId(2), PlayerSlotState::Pending);
        storage.upsert_window(&long_win).await.unwrap();

        // At +10m: SQL does not return the window yet.
        assert_eq!(
            storage
                .list_windows_needing_reminder(opens_at + 10 * 60 * 1000, REMINDER_HORIZON_MS)
                .await
                .unwrap()
                .len(),
            0
        );
        // At +25m with nobody ready: SQL returns it, but reminder_message_for_window defers (None).
        let at_25m = opens_at + 25 * 60 * 1000;
        let due = storage
            .list_windows_needing_reminder(at_25m, REMINDER_HORIZON_MS)
            .await
            .unwrap();
        assert_eq!(due.len(), 1);
        assert!(reminder_message_for_window(&due[0], "Ждем: А, Б", at_25m).is_none());

        // At +25m with one player ready: emits warm quorum nudge.
        let mut ready_win = due[0].clone();
        ready_win.slots.insert(
            UserId(1),
            PlayerSlotState::ActionRecorded {
                text: "Иду вперед".into(),
                action_rev: 1,
                source_message_id: 1,
                stakes: None,
                stakes_message_id: None,
                locked_roll: None,
                confirmed: true,
                ready: true,
            },
        );
        let msg = reminder_message_for_window(&ready_win, "Ждем: Б", at_25m).unwrap();
        assert!(msg.contains("часть отряда уже готова"), "got: {msg}");

        // At +46m with nobody ready: emits idle nudge.
        let at_46m = opens_at + 46 * 60 * 1000;
        let idle = reminder_message_for_window(&due[0], "Ждем: А, Б", at_46m).unwrap();
        assert!(idle.contains("Напоминание о ходе"), "got: {idle}");
        assert!(idle.contains("до автопаузы"), "got: {idle}");

        // Short 2h window keeps legacy 1h-before-deadline phrasing.
        let mut short_win = test_window("w-short", "camp-rem", WindowStatus::Open);
        short_win.opens_at_ms = opens_at;
        short_win.deadline_ms = opens_at + 2 * REMINDER_HORIZON_MS;
        let short_msg = reminder_message_for_window(
            &short_win,
            "Ждем: А",
            opens_at + REMINDER_HORIZON_MS + 1_000,
        )
        .unwrap();
        assert!(short_msg.contains("осталось"), "got: {short_msg}");
    }
}
