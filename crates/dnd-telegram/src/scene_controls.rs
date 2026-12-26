//! Shared scene keyboard vs personal action-slot controls (#41).
//!
//! Keeps the group keyboard compact (up to 3 rows of 2 buttons, zero buttons on
//! finale/pause), keeps every `callback_data` strictly `<= 64` bytes, responds to
//! callbacks immediately without awaiting the LLM, and isolates private menus and
//! author-only slot editing/cancellation.

pub(crate) mod published;

use std::collections::HashMap;
use std::sync::Arc;

use dnd_domain::model::{CharacterSheet, UserId};
use dnd_domain::window::{ActionWindow, PlayerSlotState, WindowKind, WindowStatus};
pub use dnd_engine::scene_actions::scene_input_from_state;
use dnd_engine::scene_actions::{
    PartitionedSceneActions, SceneAction, SceneActionCategory, SceneActionValidation,
    build_scene_actions, partition_scene_actions, validate_scene_action_click,
};
use teloxide::prelude::*;
use teloxide::types::{
    CallbackQuery, InlineKeyboardButton, InlineKeyboardMarkup, MessageId, ParseMode,
};

use crate::bot::{BotContext, schedule_service_cleanup};
use crate::private_delivery::{
    EphemeralEditOutcome, EphemeralPanelKind, PrivateHtml, PublicFallbackHtml,
    send_ephemeral_with_public_fallback_tracked, try_delete_ephemeral, try_edit_ephemeral_text,
};
use crate::render::escape_html;
use crate::target::{ChatTarget, send_text_html};
use crate::{
    CB_PREFIX_SCENE_ACT, CB_PREFIX_SCENE_BACK, CB_PREFIX_SCENE_FREE, CB_PREFIX_SCENE_MORE,
    CB_PREFIX_SCENE_PLAN, CB_PREFIX_SLOT_CANCEL, CB_PREFIX_SLOT_EDIT, TgBot, observe_tg,
};

/// Maximum Telegram Bot API `callback_data` size in bytes.
pub const MAX_CALLBACK_DATA_BYTES: usize = 64;

/// Deterministic 8-hex-char window short hash safe for compact `callback_data`.
#[must_use]
pub fn window_short_hash(window_id: &str) -> String {
    dnd_storage::short_window_hash(window_id)
}

/// Maps any action ID into a collision-resistant `<= 12` ASCII identifier.
fn compact_action_id(raw: &str) -> String {
    let all_safe_ascii = !raw.is_empty()
        && raw.len() <= 12
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if all_safe_ascii {
        raw.to_string()
    } else {
        dnd_storage::short_window_hash(raw)
    }
}

/// Formats `sa:<w_hash>:<act_id>:v<cond_ver>`, guaranteeing `<= 64` bytes.
#[must_use]
pub fn scene_action_callback_data(w_hash: &str, action_id: &str, condition_version: u32) -> String {
    let act = compact_action_id(action_id);
    let data = format!("{CB_PREFIX_SCENE_ACT}{w_hash}:{act}:v{condition_version}");
    debug_assert!(data.len() <= MAX_CALLBACK_DATA_BYTES);
    data
}

/// Builds the shared group scene keyboard for an active `Action` window (#41).
///
/// Rules:
/// - Finale, pause, non-open, or vote windows return `None` (no shared scene action buttons).
/// - At most 3 rows of 2 buttons: optional urgent-defense row, top-2 distinct actions row,
///   and bottom utility row `«Свой ход ↩»` + `«Еще»`.
#[must_use]
pub fn build_shared_scene_keyboard(
    window: &ActionWindow,
    is_campaign_finished: bool,
    partitioned: &PartitionedSceneActions,
) -> Option<InlineKeyboardMarkup> {
    if is_campaign_finished
        || window.status != WindowStatus::Open
        || window.kind != WindowKind::Action
    {
        return None;
    }
    let w_hash = window_short_hash(&window.id.0);
    let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::with_capacity(3);

    if let Some(urgent) = &partitioned.urgent_defense {
        rows.push(vec![InlineKeyboardButton::callback(
            format!("⚠ {}", urgent.label),
            scene_action_callback_data(&w_hash, &urgent.id, urgent.condition_version),
        )]);
    }

    if !partitioned.shared_top.is_empty() {
        let top_row: Vec<InlineKeyboardButton> = partitioned
            .shared_top
            .iter()
            .take(2)
            .map(|act| {
                InlineKeyboardButton::callback(
                    act.label.clone(),
                    scene_action_callback_data(&w_hash, &act.id, act.condition_version),
                )
            })
            .collect();
        rows.push(top_row);
    }

    rows.push(vec![
        InlineKeyboardButton::callback("Свой ход ↩", format!("{CB_PREFIX_SCENE_FREE}{w_hash}")),
        InlineKeyboardButton::callback("Еще", format!("{CB_PREFIX_SCENE_MORE}{w_hash}")),
    ]);

    debug_assert!(rows.len() <= 3);
    debug_assert!(rows.iter().all(|r| r.len() <= 2));
    Some(InlineKeyboardMarkup::new(rows))
}

/// Convenience builder for delivery paths that only have `window` and `characters`.
#[must_use]
pub fn build_shared_scene_keyboard_from_state(
    window: &ActionWindow,
    characters: &[CharacterSheet],
    is_campaign_finished: bool,
) -> Option<InlineKeyboardMarkup> {
    let input = scene_input_from_state(window, characters);
    let actions = build_scene_actions(&input);
    let partitioned = partition_scene_actions(input.urgent_defense_action, actions);
    build_shared_scene_keyboard(window, is_campaign_finished, &partitioned)
}

fn count_personal_more_item_offers(more_actions: &[SceneAction], actor: UserId) -> u64 {
    let self_plan_prefix = format!("plan:{}:", actor.0);
    u64::try_from(
        more_actions
            .iter()
            .filter(|act| {
                (act.allowed_users.is_empty() || act.allowed_users.contains(&actor))
                    && !(act.category == SceneActionCategory::AllyPlan
                        && act.source_id.starts_with(&self_plan_prefix))
                    && act.requires_item.is_some()
            })
            .count(),
    )
    .unwrap_or(0)
}

/// Builds the personal «Еще» drawer keyboard (items, support, party plan, back).
#[must_use]
pub fn build_personal_more_menu(
    window_id: &str,
    more_actions: &[SceneAction],
    actor: UserId,
) -> InlineKeyboardMarkup {
    let w_hash = window_short_hash(window_id);
    let self_plan_prefix = format!("plan:{}:", actor.0);
    let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();
    for act in more_actions {
        if !act.allowed_users.is_empty() && !act.allowed_users.contains(&actor) {
            continue;
        }
        if act.category == SceneActionCategory::AllyPlan
            && act.source_id.starts_with(&self_plan_prefix)
        {
            continue;
        }
        let label = match &act.price_label {
            Some(price) => format!("{} ({price})", act.label),
            None => act.label.clone(),
        };
        rows.push(vec![InlineKeyboardButton::callback(
            label,
            scene_action_callback_data(&w_hash, &act.id, act.condition_version),
        )]);
    }
    rows.push(vec![
        InlineKeyboardButton::callback("План отряда", format!("{CB_PREFIX_SCENE_PLAN}{w_hash}")),
        InlineKeyboardButton::callback("Назад", format!("{CB_PREFIX_SCENE_BACK}{w_hash}")),
    ]);
    InlineKeyboardMarkup::new(rows)
}

/// Renders open public intentions and readiness without leaking private stakes (#41).
#[must_use]
pub fn render_party_plan_html(window: &ActionWindow, characters: &[CharacterSheet]) -> String {
    let names: HashMap<UserId, &str> = characters
        .iter()
        .map(|c| (c.owner, c.name.as_str()))
        .collect();
    let mut lines = vec!["<b>План отряда</b>".to_string()];
    for (uid, slot) in &window.slots {
        let hero = escape_html(names.get(uid).copied().unwrap_or("Герой"));
        let status = match slot {
            PlayerSlotState::Pending => "думает над ходом",
            PlayerSlotState::Paused { .. } => "на паузе",
            PlayerSlotState::ActionRecorded { ready: true, .. } => "готов",
            PlayerSlotState::ActionRecorded {
                confirmed: true, ..
            } => "подтвердил план",
            PlayerSlotState::ActionRecorded { .. } => "выбирает действие",
        };
        lines.push(format!("• <b>{hero}</b>, {status}"));
    }
    lines.join("\n")
}

/// Returns `true` if `data` belongs to the v0.14 scene/slot control namespace.
#[must_use]
pub fn is_scene_control_callback(data: &str) -> bool {
    data.starts_with(CB_PREFIX_SCENE_ACT)
        || data.starts_with(CB_PREFIX_SCENE_FREE)
        || data.starts_with(CB_PREFIX_SCENE_MORE)
        || data.starts_with(CB_PREFIX_SCENE_PLAN)
        || data.starts_with(CB_PREFIX_SCENE_BACK)
        || data.starts_with(CB_PREFIX_SLOT_EDIT)
        || data.starts_with(CB_PREFIX_SLOT_CANCEL)
}

fn is_dm_drawer(regular_msg: Option<&teloxide::types::Message>) -> bool {
    regular_msg
        .and_then(|m| m.text())
        .is_some_and(|t| t.starts_with("Дополнительные действия") || t.starts_with("План отряда"))
}

async fn answer_toast(bot: &TgBot, ctx: &BotContext, q: &CallbackQuery, text: &str, alert: bool) {
    // Telegram caps callback answer text at 200 UTF-16 code units.
    let truncated = if text.encode_utf16().count() <= 200 {
        text.to_owned()
    } else {
        let mut out = String::with_capacity(199);
        let mut units = 0;
        for ch in text.chars() {
            if units + ch.len_utf16() > 199 {
                break;
            }
            out.push(ch);
            units += ch.len_utf16();
        }
        out.push('…');
        out
    };
    let _ = observe_tg(
        &ctx.metrics,
        "answerCallbackQuery",
        bot.answer_callback_query(q.id.clone())
            .text(truncated)
            .show_alert(alert)
            .send(),
    )
    .await;
}

/// Handles all shared scene and personal slot-control callbacks (#41).
///
/// Always answers the Telegram callback immediately without waiting for the LLM.
#[allow(clippy::too_many_lines)]
pub(crate) async fn handle_scene_callback(
    bot: &TgBot,
    q: &CallbackQuery,
    ctx: &Arc<BotContext>,
    data: &str,
    user: UserId,
) {
    if published::handle_callback(bot, q, ctx, data, user).await {
        return;
    }
    let Some(msg) = q.message.as_ref() else {
        let _ = observe_tg(
            &ctx.metrics,
            "answerCallbackQuery",
            bot.answer_callback_query(q.id.clone()).send(),
        )
        .await;
        return;
    };
    let regular_msg = msg.regular_message();
    let initial_target = regular_msg.map_or_else(
        || ChatTarget::from_db(msg.chat().id.0, None),
        ChatTarget::from_message,
    );
    let storage = &ctx.coordinator.storage;

    if let Some(token) = data.strip_prefix(CB_PREFIX_SLOT_EDIT) {
        let now = crate::bot::now_ms();
        let cb = storage.get_ui_callback(token, now).await.ok().flatten();
        let Some(cb) = cb else {
            answer_toast(bot, ctx, q, "Заявка устарела или уже завершена.", false).await;
            return;
        };
        if cb.user_id != user || cb.action_kind != "slot_edit" {
            answer_toast(
                bot,
                ctx,
                q,
                "Управлять этой заявкой может только ее автор.",
                false,
            )
            .await;
            return;
        }
        let open_matches = match storage.get_open_window(&cb.campaign_id).await {
            Ok(Some(w)) => {
                let expected_win = cb
                    .payload
                    .get("window_id")
                    .and_then(serde_json::Value::as_str);
                expected_win == Some(w.id.0.as_str())
                    && w.status == WindowStatus::Open
                    && now < w.deadline_ms
            }
            _ => false,
        };
        if !open_matches {
            answer_toast(bot, ctx, q, "Окно хода уже закрылось.", false).await;
            return;
        }
        answer_toast(
            bot,
            ctx,
            q,
            "Ответьте новым текстом на пост сцены, чтобы изменить ход.",
            true,
        )
        .await;
        return;
    }

    if let Some(token) = data.strip_prefix(CB_PREFIX_SLOT_CANCEL) {
        let ui_t0 = std::time::Instant::now();
        let now = crate::bot::now_ms();
        let cb = storage.get_ui_callback(token, now).await.ok().flatten();
        let Some(cb) = cb else {
            answer_toast(bot, ctx, q, "Заявка уже закрыта или отменена.", false).await;
            return;
        };
        if cb.user_id != user || cb.action_kind != "slot_cancel" {
            answer_toast(
                bot,
                ctx,
                q,
                "Отменить эту заявку может только ее автор.",
                false,
            )
            .await;
            return;
        }
        let campaign_matches_chat = storage
            .get_campaign(&cb.campaign_id)
            .await
            .ok()
            .flatten()
            .is_some_and(|c| c.telegram_chat_id == initial_target.chat_id.0);
        if !campaign_matches_chat {
            answer_toast(bot, ctx, q, "Эта кнопка относится к другому чату.", false).await;
            return;
        }
        let win_id = cb
            .payload
            .get("window_id")
            .and_then(serde_json::Value::as_str)
            .map(|s| dnd_domain::window::WindowId(s.to_string()));
        let expected_rev = cb
            .payload
            .get("action_rev")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let expected_src_msg = cb
            .payload
            .get("source_message_id")
            .and_then(serde_json::Value::as_i64);
        let cancel_res = match &win_id {
            Some(wid) => {
                ctx.coordinator
                    .cancel_unconfirmed_action(
                        &cb.campaign_id,
                        wid,
                        user,
                        expected_rev,
                        expected_src_msg,
                        now,
                    )
                    .await
            }
            None => Ok(false),
        };
        let cancelled = match cancel_res {
            Ok(flag) => flag,
            Err(err) => {
                tracing::warn!(error = %err, "cancel_unconfirmed_action failed");
                answer_toast(
                    bot,
                    ctx,
                    q,
                    "Не удалось отменить заявку, попробуйте еще раз.",
                    false,
                )
                .await;
                return;
            }
        };
        let notice = if cancelled {
            "Заявка отменена. Слот снова свободен."
        } else {
            "Заявка уже отменена или зафиксирована."
        };
        answer_toast(bot, ctx, q, notice, false).await;
        let party = match storage
            .get_open_window(&cb.campaign_id)
            .await
            .ok()
            .flatten()
        {
            Some(window) => crate::active_party_size(&window),
            None => dnd_telemetry::PartySizeLabel::Solo,
        };
        ctx.metrics.record_play_stage_duration(
            dnd_telemetry::GameModeLabel::D20,
            party,
            dnd_telemetry::PlayStageLabel::UiReply,
            ui_t0.elapsed().as_secs_f64(),
        );
        if cancelled {
            ctx.metrics.record_play_event(
                dnd_telemetry::GameModeLabel::D20,
                party,
                dnd_telemetry::InputSourceLabel::Callback,
                dnd_telemetry::PlayEventLabel::SlotCancelled,
            );
            if let Some(wid) = win_id {
                ctx.stakes_messages
                    .lock()
                    .await
                    .remove(&(cb.campaign_id.clone(), user, wid));
            }
            let msg_id = MessageId(msg.id().0);
            let _ = observe_tg(
                &ctx.metrics,
                "editMessageReplyMarkup",
                bot.edit_message_reply_markup(initial_target.chat_id, msg_id)
                    .reply_markup(InlineKeyboardMarkup::default())
                    .send(),
            )
            .await;
            schedule_service_cleanup(bot, ctx, initial_target.chat_id, msg_id).await;
        }
        return;
    }

    let Ok(Some(campaign)) = storage.get_campaign_by_chat(initial_target.chat_id.0).await else {
        answer_toast(bot, ctx, q, "В этом чате нет активной партии.", false).await;
        return;
    };
    let target = if regular_msg.is_some() {
        if campaign.telegram_thread_id != initial_target.thread_id_i32() {
            answer_toast(
                bot,
                ctx,
                q,
                "Эта кнопка относится к другой теме чата.",
                false,
            )
            .await;
            return;
        }
        initial_target
    } else {
        ChatTarget::from_db(campaign.telegram_chat_id, campaign.telegram_thread_id)
    };
    let Ok(Some(window)) = storage.get_open_window(&campaign.id).await else {
        answer_toast(
            bot,
            ctx,
            q,
            "Это окно хода уже закрылось. Ориентируйтесь на текущую сцену.",
            false,
        )
        .await;
        return;
    };
    let current_hash = window_short_hash(&window.id.0);

    if let Some(w_hash) = data.strip_prefix(CB_PREFIX_SCENE_FREE) {
        let msg_text = if w_hash == current_hash {
            "Ответьте текстом (реплаем) на пост сцены, чтобы записать свой ход."
        } else {
            "Это кнопка от прошлого окна. Ответьте реплаем на последний пост сцены."
        };
        answer_toast(bot, ctx, q, msg_text, true).await;
        return;
    }

    if let Some(w_hash) = data.strip_prefix(CB_PREFIX_SCENE_BACK) {
        let is_private_dm = target.chat_id.0 > 0 && campaign.telegram_chat_id == user.0;
        if !is_private_dm && regular_msg.is_none() {
            let uid_u64 = user.0.cast_unsigned();
            if let Some(eph_id) =
                ctx.ephemeral_panels
                    .get(target.chat_id.0, uid_u64, &EphemeralPanelKind::SceneMenu)
            {
                if try_delete_ephemeral(bot, &ctx.metrics, target.chat_id, uid_u64, eph_id).await {
                    let _ = ctx.ephemeral_panels.take_if(
                        target.chat_id.0,
                        uid_u64,
                        &EphemeralPanelKind::SceneMenu,
                        eph_id,
                    );
                    answer_toast(bot, ctx, q, "Меню закрыто.", false).await;
                } else {
                    answer_toast(
                        bot,
                        ctx,
                        q,
                        "Не удалось закрыть меню сейчас. Попробуйте еще раз.",
                        false,
                    )
                    .await;
                }
                return;
            }
        } else if is_private_dm && is_dm_drawer(regular_msg) {
            let _ = observe_tg(
                &ctx.metrics,
                "deleteMessage",
                bot.delete_message(target.chat_id, msg.id()).send(),
            )
            .await;
            answer_toast(bot, ctx, q, "Меню закрыто.", false).await;
            return;
        }
        let text = if w_hash == current_hash {
            "Закройте это меню и выберите действие на посте сцены."
        } else {
            "Окно обновилось. Откройте актуальную сцену."
        };
        answer_toast(bot, ctx, q, text, false).await;
        return;
    }

    let is_member = window.slots.contains_key(&user) || campaign.members.contains_key(&user);
    let characters = storage
        .list_characters(&campaign.id)
        .await
        .unwrap_or_default();
    let is_private_dm = target.chat_id.0 > 0 && campaign.telegram_chat_id == user.0;

    if let Some(w_hash) = data.strip_prefix(CB_PREFIX_SCENE_MORE) {
        if w_hash != current_hash {
            answer_toast(
                bot,
                ctx,
                q,
                "Окно обновилось. Откройте актуальную сцену.",
                false,
            )
            .await;
            return;
        }
        if !is_member {
            if target.chat_id.0 < 0 {
                if campaign.members.len() >= crate::bot::MAX_GROUP_PARTY_SIZE {
                    answer_toast(bot, ctx, q, "В этой партии уже максимум героев.", false).await;
                } else {
                    answer_toast(
                        bot,
                        ctx,
                        q,
                        "Выберите героя на карточке в чате, чтобы вступить в ход.",
                        false,
                    )
                    .await;
                    crate::bot::send_one_tap_join_prompt(
                        bot,
                        ctx,
                        target,
                        &campaign,
                        crate::bot::now_ms(),
                        regular_msg.map(|m| m.id),
                    )
                    .await;
                }
            } else {
                answer_toast(bot, ctx, q, "Вы не участвуете в текущей партии.", false).await;
            }
            return;
        }
        let input = scene_input_from_state(&window, &characters);
        let actions = build_scene_actions(&input);
        let part = partition_scene_actions(input.urgent_defense_action, actions);
        let item_offers = count_personal_more_item_offers(&part.more_menu, user);
        let kb = build_personal_more_menu(&window.id.0, &part.more_menu, user);
        let html = "<b>Дополнительные действия</b>\nВыберите вариант или откройте план отряда.";
        if is_private_dm {
            let _ = observe_tg(
                &ctx.metrics,
                "answerCallbackQuery",
                bot.answer_callback_query(q.id.clone()).send(),
            )
            .await;
            if is_dm_drawer(regular_msg) {
                let edit_res = observe_tg(
                    &ctx.metrics,
                    "editMessageText",
                    bot.edit_message_text(target.chat_id, msg.id(), html.to_string())
                        .parse_mode(ParseMode::Html)
                        .reply_markup(kb.clone())
                        .send(),
                )
                .await;
                if edit_res.is_ok() {
                    ctx.metrics.record_play_event_by(
                        dnd_telemetry::GameModeLabel::D20,
                        crate::active_party_size(&window),
                        dnd_telemetry::InputSourceLabel::Callback,
                        dnd_telemetry::PlayEventLabel::ItemOffered,
                        item_offers,
                    );
                    return;
                }
            }
            if send_text_html(bot, &ctx.metrics, target, html, Some(kb))
                .await
                .is_ok()
            {
                ctx.metrics.record_play_event_by(
                    dnd_telemetry::GameModeLabel::D20,
                    crate::active_party_size(&window),
                    dnd_telemetry::InputSourceLabel::Callback,
                    dnd_telemetry::PlayEventLabel::ItemOffered,
                    item_offers,
                );
            }
        } else {
            let uid_u64 = user.0.cast_unsigned();
            let private_html = PrivateHtml::new(html.to_string());
            if regular_msg.is_none()
                && let Some(eph_id) = ctx.ephemeral_panels.get(
                    target.chat_id.0,
                    uid_u64,
                    &EphemeralPanelKind::SceneMenu,
                )
            {
                match try_edit_ephemeral_text(
                    bot,
                    &ctx.metrics,
                    target.chat_id,
                    uid_u64,
                    eph_id,
                    &private_html,
                    Some(kb.clone()),
                )
                .await
                {
                    EphemeralEditOutcome::Edited => {
                        let _ = observe_tg(
                            &ctx.metrics,
                            "answerCallbackQuery",
                            bot.answer_callback_query(q.id.clone()).send(),
                        )
                        .await;
                        ctx.metrics.record_play_event_by(
                            dnd_telemetry::GameModeLabel::D20,
                            crate::active_party_size(&window),
                            dnd_telemetry::InputSourceLabel::Callback,
                            dnd_telemetry::PlayEventLabel::ItemOffered,
                            item_offers,
                        );
                        return;
                    }
                    EphemeralEditOutcome::Transient => {
                        answer_toast(
                            bot,
                            ctx,
                            q,
                            "Telegram временно ограничил обновления. Попробуйте через секунду.",
                            false,
                        )
                        .await;
                        return;
                    }
                    EphemeralEditOutcome::Stale => {
                        let _ = ctx.ephemeral_panels.take_if(
                            target.chat_id.0,
                            uid_u64,
                            &EphemeralPanelKind::SceneMenu,
                            eph_id,
                        );
                    }
                }
            }
            if regular_msg.is_some()
                && let Some(old_eph) = ctx.ephemeral_panels.take(
                    target.chat_id.0,
                    uid_u64,
                    &EphemeralPanelKind::SceneMenu,
                )
            {
                let _ =
                    try_delete_ephemeral(bot, &ctx.metrics, target.chat_id, uid_u64, old_eph).await;
            }
            let _ = observe_tg(
                &ctx.metrics,
                "answerCallbackQuery",
                bot.answer_callback_query(q.id.clone()).send(),
            )
            .await;
            let fallback_html = PublicFallbackHtml::static_notice(
                "Личное меню недоступно. Ответьте реплаем на пост сцены или используйте /status.",
            );
            let (fb_msg, sent_eph) = send_ephemeral_with_public_fallback_tracked(
                bot,
                &ctx.metrics,
                target,
                uid_u64,
                &private_html,
                &fallback_html,
                kb,
                InlineKeyboardMarkup::default(),
            )
            .await;
            if let Some(new_eph) = sent_eph {
                ctx.ephemeral_panels.put(
                    target.chat_id.0,
                    uid_u64,
                    EphemeralPanelKind::SceneMenu,
                    new_eph,
                );
                ctx.metrics.record_play_event_by(
                    dnd_telemetry::GameModeLabel::D20,
                    crate::active_party_size(&window),
                    dnd_telemetry::InputSourceLabel::Callback,
                    dnd_telemetry::PlayEventLabel::ItemOffered,
                    item_offers,
                );
            }
            if let Some(fb_msg) = fb_msg {
                schedule_service_cleanup(bot, ctx, target.chat_id, fb_msg).await;
            }
        }
        return;
    }

    if let Some(w_hash) = data.strip_prefix(CB_PREFIX_SCENE_PLAN) {
        if w_hash != current_hash {
            answer_toast(
                bot,
                ctx,
                q,
                "Окно обновилось. Откройте актуальную сцену.",
                false,
            )
            .await;
            return;
        }
        if !is_member {
            if target.chat_id.0 < 0 {
                if campaign.members.len() >= crate::bot::MAX_GROUP_PARTY_SIZE {
                    answer_toast(bot, ctx, q, "В этой партии уже максимум героев.", false).await;
                } else {
                    answer_toast(
                        bot,
                        ctx,
                        q,
                        "Выберите героя на карточке в чате, чтобы вступить в ход.",
                        false,
                    )
                    .await;
                    crate::bot::send_one_tap_join_prompt(
                        bot,
                        ctx,
                        target,
                        &campaign,
                        crate::bot::now_ms(),
                        regular_msg.map(|m| m.id),
                    )
                    .await;
                }
            } else {
                answer_toast(bot, ctx, q, "Вы не участвуете в текущей партии.", false).await;
            }
            return;
        }
        let plan_html = render_party_plan_html(&window, &characters);
        let plan_kb = InlineKeyboardMarkup::new(vec![vec![
            InlineKeyboardButton::callback("Еще", format!("{CB_PREFIX_SCENE_MORE}{current_hash}")),
            InlineKeyboardButton::callback(
                "Назад",
                format!("{CB_PREFIX_SCENE_BACK}{current_hash}"),
            ),
        ]]);
        if is_private_dm {
            let _ = observe_tg(
                &ctx.metrics,
                "answerCallbackQuery",
                bot.answer_callback_query(q.id.clone()).send(),
            )
            .await;
            if is_dm_drawer(regular_msg) {
                let edit_res = observe_tg(
                    &ctx.metrics,
                    "editMessageText",
                    bot.edit_message_text(target.chat_id, msg.id(), plan_html.clone())
                        .parse_mode(ParseMode::Html)
                        .reply_markup(plan_kb.clone())
                        .send(),
                )
                .await;
                if edit_res.is_ok() {
                    return;
                }
            }
            let _ = send_text_html(bot, &ctx.metrics, target, &plan_html, Some(plan_kb)).await;
        } else {
            let uid_u64 = user.0.cast_unsigned();
            let private_html = PrivateHtml::new(plan_html);
            if regular_msg.is_none()
                && let Some(eph_id) = ctx.ephemeral_panels.get(
                    target.chat_id.0,
                    uid_u64,
                    &EphemeralPanelKind::SceneMenu,
                )
            {
                match try_edit_ephemeral_text(
                    bot,
                    &ctx.metrics,
                    target.chat_id,
                    uid_u64,
                    eph_id,
                    &private_html,
                    Some(plan_kb.clone()),
                )
                .await
                {
                    EphemeralEditOutcome::Edited => {
                        let _ = observe_tg(
                            &ctx.metrics,
                            "answerCallbackQuery",
                            bot.answer_callback_query(q.id.clone()).send(),
                        )
                        .await;
                        return;
                    }
                    EphemeralEditOutcome::Transient => {
                        answer_toast(
                            bot,
                            ctx,
                            q,
                            "Telegram временно ограничил обновления. Попробуйте через секунду.",
                            false,
                        )
                        .await;
                        return;
                    }
                    EphemeralEditOutcome::Stale => {
                        let _ = ctx.ephemeral_panels.take_if(
                            target.chat_id.0,
                            uid_u64,
                            &EphemeralPanelKind::SceneMenu,
                            eph_id,
                        );
                    }
                }
            }
            if regular_msg.is_some()
                && let Some(old_eph) = ctx.ephemeral_panels.take(
                    target.chat_id.0,
                    uid_u64,
                    &EphemeralPanelKind::SceneMenu,
                )
            {
                let _ =
                    try_delete_ephemeral(bot, &ctx.metrics, target.chat_id, uid_u64, old_eph).await;
            }
            let _ = observe_tg(
                &ctx.metrics,
                "answerCallbackQuery",
                bot.answer_callback_query(q.id.clone()).send(),
            )
            .await;
            let fallback_html = PublicFallbackHtml::static_notice(
                "План отряда доступен в личном меню или по команде /status.",
            );
            let (fb_msg, sent_eph) = send_ephemeral_with_public_fallback_tracked(
                bot,
                &ctx.metrics,
                target,
                uid_u64,
                &private_html,
                &fallback_html,
                plan_kb,
                InlineKeyboardMarkup::default(),
            )
            .await;
            if let Some(new_eph) = sent_eph {
                ctx.ephemeral_panels.put(
                    target.chat_id.0,
                    uid_u64,
                    EphemeralPanelKind::SceneMenu,
                    new_eph,
                );
            }
            if let Some(fb_msg) = fb_msg {
                schedule_service_cleanup(bot, ctx, target.chat_id, fb_msg).await;
            }
        }
        return;
    }

    if let Some(rest) = data.strip_prefix(CB_PREFIX_SCENE_ACT) {
        let mut parts = rest.split(':');
        let (Some(w_hash), Some(act_id), Some(ver_raw)) =
            (parts.next(), parts.next(), parts.next())
        else {
            answer_toast(
                bot,
                ctx,
                q,
                "Кнопка повреждена. Откройте актуальную сцену.",
                false,
            )
            .await;
            return;
        };
        let Some(cond_ver) = ver_raw
            .strip_prefix('v')
            .and_then(|s| s.parse::<u32>().ok())
        else {
            answer_toast(
                bot,
                ctx,
                q,
                "Кнопка устарела. Откройте актуальную сцену.",
                false,
            )
            .await;
            return;
        };
        if w_hash != current_hash {
            answer_toast(
                bot,
                ctx,
                q,
                "Эта кнопка относится к прошлому окну. Откройте текущую сцену.",
                false,
            )
            .await;
            return;
        }
        if !window.slots.contains_key(&user) {
            if campaign.members.contains_key(&user) {
                answer_toast(
                    bot,
                    ctx,
                    q,
                    "Ваш герой сейчас на паузе (/resume) или не участвует в этом окне.",
                    false,
                )
                .await;
            } else if target.chat_id.0 < 0 {
                if campaign.members.len() >= crate::bot::MAX_GROUP_PARTY_SIZE {
                    answer_toast(bot, ctx, q, "В этой партии уже максимум героев.", false).await;
                } else {
                    answer_toast(
                        bot,
                        ctx,
                        q,
                        "Выберите героя на карточке в чате, чтобы вступить в ход.",
                        false,
                    )
                    .await;
                    crate::bot::send_one_tap_join_prompt(
                        bot,
                        ctx,
                        target,
                        &campaign,
                        crate::bot::now_ms(),
                        regular_msg.map(|m| m.id),
                    )
                    .await;
                }
            } else {
                answer_toast(bot, ctx, q, "Вы не участвуете в текущей партии.", false).await;
            }
            return;
        }
        let input = scene_input_from_state(&window, &characters);
        let actions = build_scene_actions(&input);
        let Some(action) = actions.iter().find(|a| compact_action_id(&a.id) == act_id) else {
            answer_toast(bot, ctx, q, "Эта возможность больше недоступна.", false).await;
            return;
        };
        let self_plan_prefix = format!("plan:{}:", user.0);
        if action.category == SceneActionCategory::AllyPlan
            && action.source_id.starts_with(&self_plan_prefix)
        {
            answer_toast(bot, ctx, q, "Нельзя помогать собственному плану.", false).await;
            return;
        }
        let validation = validate_scene_action_click(action, user, cond_ver, &input);
        if validation != SceneActionValidation::Ok {
            answer_toast(bot, ctx, q, validation.user_message_ru(), false).await;
            return;
        }
        let hint = format!(
            "Выбрано: «{}». Ответьте реплаем на пост сцены: {}",
            action.label, action.action_text
        );
        answer_toast(bot, ctx, q, &hint, true).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dnd_domain::model::CampaignId;
    use std::collections::BTreeMap;

    fn sample_window(kind: WindowKind, status: WindowStatus) -> ActionWindow {
        let mut slots = BTreeMap::new();
        slots.insert(UserId(1), PlayerSlotState::Pending);
        slots.insert(
            UserId(2),
            PlayerSlotState::ActionRecorded {
                text: "Крадусь за ключом".into(),
                source_message_id: 1,
                stakes: None,
                confirmed: false,
                locked_roll: None,
                ready: true,
                action_rev: 1,
                stakes_message_id: None,
            },
        );
        ActionWindow {
            id: dnd_domain::window::WindowId("window-abc-123".into()),
            campaign_id: CampaignId("camp-1".into()),
            scene_id: "s1".into(),
            kind,
            status,
            opens_at_ms: 100,
            deadline_ms: 1000,
            version: 1,
            scoreboard_message_id: None,
            slots,
            vote: None,
            closing_started_at_ms: None,
            resolve_attempts: 0,
            next_retry_at_ms: None,
            reminded_before_deadline: false,
        }
    }

    #[test]
    fn shared_keyboard_respects_callback_budget_and_finale_guard() {
        let win = sample_window(WindowKind::Action, WindowStatus::Open);
        let input = scene_input_from_state(&win, &[]);
        let actions = build_scene_actions(&input);
        let part = partition_scene_actions(None, actions);
        let kb = build_shared_scene_keyboard(&win, false, &part).unwrap();
        assert!(kb.inline_keyboard.len() <= 3);
        for row in &kb.inline_keyboard {
            assert!(row.len() <= 2);
            for btn in row {
                assert!(!btn.text.contains('ё'));
                assert!(!btn.text.contains('—'));
                assert!(!btn.text.contains('\u{202f}'));
                if let teloxide::types::InlineKeyboardButtonKind::CallbackData(data) = &btn.kind {
                    assert!(
                        data.len() <= MAX_CALLBACK_DATA_BYTES,
                        "callback too long: {data}"
                    );
                }
            }
        }
        assert!(build_shared_scene_keyboard(&win, true, &part).is_none());
        let closed = sample_window(WindowKind::Action, WindowStatus::Closed);
        assert!(build_shared_scene_keyboard(&closed, false, &part).is_none());
    }

    #[test]
    fn party_plan_never_leaks_private_stakes_text_or_bad_typography() {
        let win = sample_window(WindowKind::Action, WindowStatus::Open);
        let html = render_party_plan_html(&win, &[]);
        assert!(html.contains("План отряда"));
        assert!(html.contains("готов"));
        assert!(!html.contains("Крадусь за ключом"));
        assert!(!html.contains('ё'));
        assert!(!html.contains('—'));
        assert!(!html.contains('\u{202f}'));
    }

    #[test]
    fn compact_action_id_hashes_non_ascii_and_long_ids() {
        assert_eq!(compact_action_id("scout"), "scout");
        let a = compact_action_id("улика");
        let b = compact_action_id("ключ");
        assert_ne!(a, b);
        assert!(a.is_ascii() && a.len() <= 12);
        assert!(b.is_ascii() && b.len() <= 12);
    }

    #[test]
    fn ally_plan_does_not_leak_unconfirmed_text_and_blocks_self_help() {
        let mut win = sample_window(WindowKind::Action, WindowStatus::Open);
        win.slots.insert(
            UserId(3),
            PlayerSlotState::ActionRecorded {
                text: "СЕКРЕТНЫЙ ТЕКСТ ЗАЯВКИ".into(),
                source_message_id: 2,
                stakes: None,
                confirmed: false,
                locked_roll: None,
                ready: false,
                action_rev: 2,
                stakes_message_id: None,
            },
        );
        let input = scene_input_from_state(&win, &[]);
        assert_eq!(input.ally_plans.len(), 1);
        assert!(
            !input.ally_plans[0]
                .support_action_text
                .contains("СЕКРЕТНЫЙ")
        );
        let actions = build_scene_actions(&input);
        let self_menu = build_personal_more_menu(&win.id.0, &actions, UserId(3));
        assert!(
            self_menu
                .inline_keyboard
                .iter()
                .flatten()
                .all(|b| !b.text.starts_with("Помочь:"))
        );
    }

    #[test]
    fn count_personal_more_item_offers_filters_by_actor_and_item() {
        let base = SceneAction {
            id: "base".into(),
            label: "Осмотреться".into(),
            category: SceneActionCategory::PrimaryPath,
            effect_tag: "scout".into(),
            source_id: "src:1".into(),
            allowed_users: Vec::new(),
            fallback_path: None,
            one_shot: false,
            no_risk: false,
            urgent_defense: false,
            condition_version: 1,
            price_label: None,
            expires_after_window: false,
            action_text: "Осматриваюсь".into(),
            requires_item: None,
            requires_min_charges: 0,
            requires_spirit_present: false,
            quick_check: None,
        };
        let mut own_item = base.clone();
        own_item.id = "own_potion".into();
        own_item.allowed_users = vec![UserId(7)];
        own_item.requires_item = Some("potion".into());

        let mut other_item = base.clone();
        other_item.id = "other_potion".into();
        other_item.allowed_users = vec![UserId(99)];
        other_item.requires_item = Some("potion".into());

        let mut own_plan_item = base.clone();
        own_plan_item.id = "own_plan".into();
        own_plan_item.category = SceneActionCategory::AllyPlan;
        own_plan_item.source_id = "plan:7:1".into();
        own_plan_item.requires_item = Some("rope".into());

        let actions = vec![base, own_item, other_item, own_plan_item];
        // User 7 sees own_item only (own_plan_item excluded as self-plan, other_item excluded by owner).
        assert_eq!(count_personal_more_item_offers(&actions, UserId(7)), 1);
        // User 42 sees the shared AllyPlan item only.
        assert_eq!(count_personal_more_item_offers(&actions, UserId(42)), 1);
        // User 99 sees other_item and the shared AllyPlan item.
        assert_eq!(count_personal_more_item_offers(&actions, UserId(99)), 2);
    }
}
