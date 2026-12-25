//! Quick actions attached to a specific published Telegram post.

use super::{answer_toast, scene_input_from_state};
use crate::TgBot;
use crate::bot::{BotContext, SHARED_BUTTON_USER, now_ms, short_token, stakes_buttons};
use crate::delivery::callback_expiry_for_window;
use crate::render::escape_html;
use crate::target::{ChatTarget, send_text_html_reply};
use dnd_domain::memory::{EntryKind, EpistemicEntry, EpistemicStatus};
use dnd_domain::model::{CharacterSheet, UserId};
use dnd_domain::scenario::{SceneId, SceneKind};
use dnd_domain::window::{ActionWindow, PlayerSlotState, WindowKind, WindowStatus};
use dnd_engine::coordinator::{EngineError, SubmitOutcome};
use dnd_engine::scene_actions::{
    FreshLeadFact, SceneAction, SceneActionCategory, SceneActionInput, SceneActionValidation,
    build_scene_actions, partition_scene_actions, validate_scene_action_click,
};
use dnd_storage::UiCallback;
use serde::{Deserialize, Serialize};
use serde_json::json;
use teloxide::prelude::{Request as _, Requester as _};
use teloxide::types::{
    CallbackQuery, InlineKeyboardButton, InlineKeyboardMarkup, MessageId, ParseMode,
};
use tg_raw::{BotApi10Ext as _, EphemeralMessageParameters, SendEphemeralMessageSetters as _};

#[cfg(test)]
mod tests;

const ACTION_PREFIX: &str = "sa:p:";
const MORE_PREFIX: &str = "sm:p:";
const STAKES_PREFIX: &str = "sa:s:";

#[derive(Serialize, Deserialize)]
struct PublishedMenu {
    window_id: String,
    scene_id: String,
    shared_count: usize,
    actions: Vec<SceneAction>,
    lead_id: Option<String>,
}

fn contextual_input(
    window: &ActionWindow,
    party: &[CharacterSheet],
    kind: SceneKind,
) -> SceneActionInput {
    let mut input = scene_input_from_state(window, party);
    // Character inventories do not carry a public visibility flag or reliable charges.
    input.items.clear();
    let inspect = input.primary_paths.into_iter().next();
    let paths: &[(&str, &str, &str)] = match kind {
        SceneKind::Social => &[
            (
                "ask",
                "Расспросить",
                "Расспрашиваю собеседников о том, что здесь произошло.",
            ),
            (
                "offer",
                "Предложить помощь",
                "Спрашиваю, нужна ли присутствующим помощь.",
            ),
        ],
        SceneKind::Combat | SceneKind::BossFinale => &[
            (
                "cover",
                "Искать укрытие",
                "Ищу укрытие от противников поблизости.",
            ),
            (
                "threat",
                "Оценить угрозу",
                "Пытаюсь понять, откуда исходит главная угроза.",
            ),
        ],
        SceneKind::Chase => &[(
            "shortcut",
            "Искать срез",
            "Ищу короткий путь, чтобы сократить расстояние в погоне.",
        )],
        SceneKind::Heist => &[(
            "sneak",
            "Красться дальше",
            "Продвигаюсь дальше, стараясь остаться незамеченным.",
        )],
        SceneKind::Rest => &[(
            "watch",
            "Держать дозор",
            "Встаю на дозор, пока остальные отдыхают.",
        )],
        SceneKind::Explore => &[(
            "advance",
            "Идти дальше",
            "Осторожно продвигаюсь дальше и слежу за обстановкой.",
        )],
    };
    input.primary_paths = paths
        .iter()
        .map(|(id, label, text)| FreshLeadFact {
            lead_id: (*id).into(),
            label: (*label).into(),
            effect_tag: (*id).into(),
            action_text: (*text).into(),
            one_shot: false,
            no_risk: false,
            condition_version: 1,
        })
        .chain(inspect)
        .collect();
    input
}

async fn load_input(
    ctx: &BotContext,
    window: &ActionWindow,
    party: &[CharacterSheet],
) -> Option<SceneActionInput> {
    let graph = ctx
        .coordinator
        .scenario_for_campaign(&window.campaign_id)
        .await
        .ok()?;
    let scene = graph.scenes.get(&SceneId(window.scene_id.clone()))?;
    Some(contextual_input(window, party, scene.kind))
}

fn button(token: &str, index: usize, action: &SceneAction) -> InlineKeyboardButton {
    let short: String = action
        .label
        .split_whitespace()
        .take(2)
        .map(|word| word.trim_end_matches(':'))
        .collect::<Vec<_>>()
        .join(" ");
    let label = crate::render::truncate_preview(&short.replace('ё', "е").replace('Ё', "Е"), 22);
    InlineKeyboardButton::callback(label, format!("{ACTION_PREFIX}{token}:{index}"))
}

async fn public_lead(
    ctx: &BotContext,
    window: &ActionWindow,
    matches: impl Fn(&EpistemicEntry) -> bool,
) -> Option<EpistemicEntry> {
    ctx.coordinator
        .storage
        .get_latest_episode_summary(&window.campaign_id)
        .await
        .ok()??
        .entries
        .into_iter()
        .rev()
        .find(|entry| {
            entry.status == EpistemicStatus::ObservedFact
                && entry.pinned
                && !entry.resolved
                && !entry.contested
                && matches!(entry.kind, EntryKind::Intel | EntryKind::Lead)
                && !entry.text.trim().is_empty()
                && matches(entry)
        })
}

fn add_public_lead(input: &mut SceneActionInput, entry: &EpistemicEntry) {
    input.fresh_leads.push(FreshLeadFact {
        lead_id: format!("l{}", dnd_storage::short_window_hash(&entry.id)),
        label: "Проверить улику".into(),
        effect_tag: "check_lead".into(),
        action_text: format!("Проверяю открытую зацепку: {}", entry.text),
        one_shot: false,
        no_risk: false,
        condition_version: 1,
    });
}

pub(crate) async fn publish_keyboard(
    ctx: &BotContext,
    window: &ActionWindow,
    party: &[CharacterSheet],
    public_html: Option<&str>,
) -> Option<InlineKeyboardMarkup> {
    if window.kind != WindowKind::Action
        || window.status != WindowStatus::Open
        || now_ms() >= window.deadline_ms
    {
        return None;
    }
    let mut input = load_input(ctx, window, party).await?;
    let lead_id = if let Some(html) = public_html
        && let Some(entry) = public_lead(ctx, window, |entry| {
            html.contains(&escape_html(&entry.text))
        })
        .await
    {
        add_public_lead(&mut input, &entry);
        Some(entry.id)
    } else {
        None
    };
    let part = partition_scene_actions(None, build_scene_actions(&input));
    let shared_count = usize::from(part.urgent_defense.is_some()) + part.shared_top.len();
    let menu = PublishedMenu {
        window_id: window.id.0.clone(),
        scene_id: window.scene_id.clone(),
        shared_count,
        lead_id,
        actions: part
            .urgent_defense
            .into_iter()
            .chain(part.shared_top)
            .chain(part.more_menu)
            .collect(),
    };
    let token = short_token();
    ctx.coordinator
        .storage
        .put_ui_callback(&UiCallback {
            token: token.clone(),
            campaign_id: window.campaign_id.clone(),
            user_id: SHARED_BUTTON_USER,
            action_kind: "scene_menu".into(),
            payload: serde_json::to_value(&menu).ok()?,
            expires_at_ms: callback_expiry_for_window(window, now_ms()),
        })
        .await
        .ok()?;
    let mut buttons = menu.actions[..menu.shared_count]
        .iter()
        .enumerate()
        .map(|(i, action)| button(&token, i, action))
        .collect::<Vec<_>>();
    let mut rows = Vec::new();
    if menu
        .actions
        .first()
        .is_some_and(|action| action.urgent_defense)
    {
        rows.push(vec![buttons.remove(0)]);
    }
    if !buttons.is_empty() {
        rows.push(buttons);
    }
    if menu.actions.len() > menu.shared_count {
        rows.push(vec![InlineKeyboardButton::callback(
            "Еще",
            format!("{MORE_PREFIX}{token}"),
        )]);
    }
    Some(InlineKeyboardMarkup::new(rows))
}

fn can_use(action: &SceneAction, user: UserId, input: &SceneActionInput) -> bool {
    validate_scene_action_click(action, user, action.condition_version, input)
        == SceneActionValidation::Ok
        && !(action.category == SceneActionCategory::AllyPlan
            && action.source_id.starts_with(&format!("plan:{}:", user.0)))
}

#[allow(clippy::too_many_lines)]
pub(super) async fn handle_callback(
    bot: &TgBot,
    q: &CallbackQuery,
    ctx: &BotContext,
    data: &str,
    user: UserId,
) -> bool {
    let request = if let Some(token) = data.strip_prefix(MORE_PREFIX) {
        Some((token, None, false))
    } else if let Some((token, index)) = data
        .strip_prefix(ACTION_PREFIX)
        .and_then(|s| s.split_once(':'))
    {
        index
            .parse::<usize>()
            .ok()
            .map(|index| (token, Some(index), false))
    } else {
        data.strip_prefix(STAKES_PREFIX)
            .and_then(|s| s.split_once(':'))
            .and_then(|(token, branch)| {
                branch
                    .parse::<usize>()
                    .ok()
                    .map(|branch| (token, Some(branch), true))
            })
    };
    let Some((token, index, stakes_view)) = request else {
        return false;
    };
    let Some(msg) = q.message.as_ref().and_then(|msg| msg.regular_message()) else {
        answer_toast(bot, ctx, q, "Откройте актуальный пост сцены.", false).await;
        return true;
    };
    let target = ChatTarget::from_message(msg);
    let storage = &ctx.coordinator.storage;
    let now = now_ms();
    let (Ok(Some(cb)), Ok(Some(campaign))) = (
        storage.get_ui_callback(token, now).await,
        storage.get_campaign_by_chat(target.chat_id.0).await,
    ) else {
        answer_toast(bot, ctx, q, "Откройте актуальный пост сцены.", false).await;
        return true;
    };
    if cb.campaign_id != campaign.id || campaign.telegram_thread_id != target.thread_id_i32() {
        answer_toast(
            bot,
            ctx,
            q,
            "Эта кнопка относится к другой партии или теме.",
            false,
        )
        .await;
        return true;
    }
    let Ok(Some(window)) = storage.get_open_window(&campaign.id).await else {
        answer_toast(bot, ctx, q, "Этот ход уже закрыт.", false).await;
        return true;
    };
    if window.status != WindowStatus::Open
        || now >= window.deadline_ms
        || window.kind != WindowKind::Action
    {
        answer_toast(bot, ctx, q, "Этот ход уже закрыт.", false).await;
        return true;
    }
    if stakes_view {
        show_stakes(bot, q, ctx, target, user, &cb, &window, index == Some(1)).await;
        return true;
    }
    let Ok(menu) = serde_json::from_value::<PublishedMenu>(cb.payload) else {
        return false;
    };
    if cb.action_kind != "scene_menu"
        || menu.window_id != window.id.0
        || menu.scene_id != window.scene_id
    {
        answer_toast(bot, ctx, q, "Эта кнопка от прошлого хода.", false).await;
        return true;
    }
    let Some(slot) = window.slots.get(&user) else {
        answer_toast(bot, ctx, q, "Вы не участвуете в текущей партии.", false).await;
        return true;
    };
    let Ok(party) = storage.list_characters(&campaign.id).await else {
        answer_toast(
            bot,
            ctx,
            q,
            "Не удалось проверить действие. Попробуйте еще раз.",
            false,
        )
        .await;
        return true;
    };
    let Some(mut input) = load_input(ctx, &window, &party).await else {
        answer_toast(bot, ctx, q, "Эта сцена недоступна.", false).await;
        return true;
    };
    if let Some(lead_id) = &menu.lead_id
        && let Some(entry) = public_lead(ctx, &window, |entry| &entry.id == lead_id).await
    {
        add_public_lead(&mut input, &entry);
    }
    let current = build_scene_actions(&input);
    let available =
        |action: &SceneAction| can_use(action, user, &input) && current.contains(action);
    if let Some(index) = index {
        let Some(action) = menu.actions.get(index) else {
            answer_toast(bot, ctx, q, "Это действие недоступно.", false).await;
            return true;
        };
        let validity = validate_scene_action_click(action, user, action.condition_version, &input);
        if validity != SceneActionValidation::Ok {
            answer_toast(bot, ctx, q, validity.user_message_ru(), false).await;
        } else if !available(action) {
            answer_toast(bot, ctx, q, "Эта возможность больше недоступна.", false).await;
        } else if !matches!(slot, PlayerSlotState::Pending) {
            answer_toast(bot, ctx, q, "У вас уже есть заявка на этот ход.", false).await;
        } else {
            let hero = party
                .iter()
                .find(|hero| hero.owner == user)
                .map_or("Герой", |hero| hero.name.as_str());
            submit(bot, q, ctx, target, msg.id, &window, user, hero, action).await;
        }
    } else {
        let part = partition_scene_actions(None, build_scene_actions(&input));
        let mut extra: Vec<SceneAction> = part
            .more_menu
            .into_iter()
            .filter(|action| can_use(action, user, &input))
            .collect();
        // Always include live ally-support plans in «Еще» even when they rank into shared_top
        // relative to the old published snapshot.
        for ally_action in part.shared_top.iter().filter(|action| {
            action.category == SceneActionCategory::AllyPlan && can_use(action, user, &input)
        }) {
            if !extra.iter().any(|existing| existing.id == ally_action.id) {
                extra.insert(0, ally_action.clone());
            }
        }
        if extra.is_empty() {
            extra = part
                .shared_top
                .into_iter()
                .filter(|action| can_use(action, user, &input))
                .collect();
        }
        if extra.is_empty() {
            answer_toast(bot, ctx, q, "Дополнительных действий сейчас нет.", false).await;
            return true;
        }
        let fresh_token = short_token();
        let fresh_menu = PublishedMenu {
            window_id: window.id.0.clone(),
            scene_id: window.scene_id.clone(),
            shared_count: 0,
            lead_id: menu.lead_id.clone(),
            actions: extra,
        };
        if storage
            .put_ui_callback(&UiCallback {
                token: fresh_token.clone(),
                campaign_id: window.campaign_id.clone(),
                user_id: SHARED_BUTTON_USER,
                action_kind: "scene_menu".into(),
                payload: serde_json::to_value(&fresh_menu).unwrap_or_default(),
                expires_at_ms: callback_expiry_for_window(&window, now),
            })
            .await
            .is_err()
        {
            answer_toast(
                bot,
                ctx,
                q,
                "Не удалось открыть меню. Попробуйте еще раз.",
                false,
            )
            .await;
            return true;
        }
        let kb = InlineKeyboardMarkup::new(
            fresh_menu
                .actions
                .iter()
                .enumerate()
                .map(|(index, action)| vec![button(&fresh_token, index, action)])
                .collect::<Vec<_>>(),
        );
        if target.chat_id.0 < 0 {
            let sent = bot
                .send_ephemeral_message(
                    EphemeralMessageParameters::for_callback_query(q.id.clone()),
                    "<b>Дополнительные действия</b>".to_owned(),
                )
                .chat_id(target.chat_id)
                .parse_mode(ParseMode::Html)
                .reply_markup(kb.clone())
                .send()
                .await;
            let delivered = match sent {
                Ok(m) if m.is_ephemeral() => true,
                Ok(non_eph) => {
                    if non_eph.message_id.0 > 0 {
                        let _ = crate::observe_tg(
                            &ctx.metrics,
                            "deleteMessage",
                            bot.delete_message(target.chat_id, non_eph.message_id)
                                .send(),
                        )
                        .await;
                    }
                    false
                }
                Err(_) => false,
            };
            if delivered {
                answer_toast(bot, ctx, q, "", false).await;
            } else if let Ok(sent) = send_text_html_reply(
                bot,
                &ctx.metrics,
                target,
                "<b>Дополнительные действия</b>",
                Some(kb),
                Some(msg.id),
            )
            .await
            {
                crate::bot::schedule_service_cleanup(bot, ctx, target.chat_id, sent.id).await;
            }
        } else {
            answer_toast(bot, ctx, q, "Дополнительные действия", false).await;
            let _ = send_text_html_reply(
                bot,
                &ctx.metrics,
                target,
                "<b>Дополнительные действия</b>",
                Some(kb),
                Some(msg.id),
            )
            .await;
        }
    }
    true
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn submit(
    bot: &TgBot,
    q: &CallbackQuery,
    ctx: &BotContext,
    target: ChatTarget,
    reply: MessageId,
    window: &ActionWindow,
    user: UserId,
    hero: &str,
    action: &SceneAction,
) {
    let ui_t0 = std::time::Instant::now();
    let party = crate::active_party_size(window);
    answer_toast(bot, ctx, q, "Проверяем действие…", false).await;
    ctx.metrics.record_play_stage_duration(
        dnd_telemetry::GameModeLabel::D20,
        party,
        dnd_telemetry::PlayStageLabel::UiReply,
        ui_t0.elapsed().as_secs_f64(),
    );
    let (action_rev, stakes) = match ctx
        .coordinator
        .submit_scene_action(
            &window.campaign_id,
            &window.id,
            user,
            action.action_text.clone(),
            now_ms(),
        )
        .await
    {
        Ok(SubmitOutcome::ActionRecorded {
            action_rev, stakes, ..
        }) => (action_rev, stakes),
        Err(EngineError::QuickActionSlotTaken) => return,
        Err(EngineError::QuickActionInFlight) => {
            answer_toast(bot, ctx, q, "Уже проверяем действие…", false).await;
            return;
        }
        Err(error) => {
            let _ = crate::bot::report_error_with_ctx(bot, target, ctx, error).await;
            return;
        }
        Ok(_) => {
            let _ = send_text_html_reply(
                bot,
                &ctx.metrics,
                target,
                "Не удалось принять действие.",
                None,
                Some(reply),
            )
            .await;
            return;
        }
    };
    let is_private = target.chat_id.0 > 0;
    let Ok(keyboard) =
        confirmation_keyboard(ctx, window, user, action_rev, reply, &stakes, !is_private).await
    else {
        let _ = ctx
            .coordinator
            .cancel_unconfirmed_action(
                &window.campaign_id,
                &window.id,
                user,
                Some(action_rev),
                Some(0),
                now_ms(),
            )
            .await;
        let _ = send_text_html_reply(
            bot,
            &ctx.metrics,
            target,
            "Не удалось открыть карточку. Попробуйте еще раз.",
            None,
            Some(reply),
        )
        .await;
        return;
    };
    let mut text = format!(
        "<b>{}</b> · Заявка принята\n{}",
        escape_html(hero),
        escape_html(&action.action_text)
    );
    if is_private {
        text.push('\n');
        text.push_str(&crate::render::format_stakes_card(
            Some(hero),
            &stakes,
            stakes.requires_roll() && !stakes.safe_fallback.trim().is_empty(),
        ));
    } else if stakes.requires_roll() {
        text.push_str("\nОткройте условия перед подтверждением.");
    }
    if let Ok(sent) = send_text_html_reply(
        bot,
        &ctx.metrics,
        target,
        &text,
        Some(keyboard),
        Some(reply),
    )
    .await
    {
        ctx.stakes_messages.lock().await.insert(
            (window.campaign_id.clone(), user, window.id.clone()),
            sent.id,
        );
        ctx.metrics.record_turn_submitted();
        ctx.metrics.record_play_event(
            dnd_telemetry::GameModeLabel::D20,
            party,
            dnd_telemetry::InputSourceLabel::SceneButton,
            dnd_telemetry::PlayEventLabel::ProposalSelected,
        );
        if crate::bot::should_record_slot_started(false, false, action_rev) {
            ctx.metrics.record_play_event(
                dnd_telemetry::GameModeLabel::D20,
                party,
                dnd_telemetry::InputSourceLabel::SceneButton,
                dnd_telemetry::PlayEventLabel::SlotStarted,
            );
        }
        dnd_telemetry::log_biz_event(
            "turn_submitted",
            target.chat_id.0,
            None,
            Some(&window.campaign_id.0),
            "source=scene_button",
        );
    } else {
        let _ = ctx
            .coordinator
            .cancel_unconfirmed_action(
                &window.campaign_id,
                &window.id,
                user,
                Some(action_rev),
                Some(0),
                now_ms(),
            )
            .await;
        tracing::warn!(
            outcome = "card_send_failed",
            "quick action card send failed; rolled back"
        );
        let _ = send_text_html_reply(
            bot,
            &ctx.metrics,
            target,
            "Не удалось открыть карточку. Попробуйте еще раз.",
            None,
            Some(reply),
        )
        .await;
    }
}

async fn confirmation_keyboard(
    ctx: &BotContext,
    window: &ActionWindow,
    user: UserId,
    action_rev: u32,
    reply: MessageId,
    stakes: &dnd_domain::window::StakesProposal,
    private_stakes: bool,
) -> dnd_storage::Result<InlineKeyboardMarkup> {
    let expiry = callback_expiry_for_window(window, now_ms());
    let controls = stakes_buttons(
        ctx,
        &window.campaign_id,
        &window.id,
        user,
        action_rev,
        reply,
        stakes,
        expiry,
        private_stakes,
    )
    .await?;
    if !stakes.requires_roll() {
        return Ok(InlineKeyboardMarkup::new(vec![controls]));
    }
    let token = short_token();
    ctx.coordinator
        .storage
        .put_ui_callback(&UiCallback {
            token: token.clone(),
            campaign_id: window.campaign_id.clone(),
            user_id: user,
            action_kind: "scene_stakes".into(),
            expires_at_ms: expiry,
            payload: json!({"window_id": window.id.0, "action_rev": action_rev}),
        })
        .await?;
    let mut previews = vec![InlineKeyboardButton::callback(
        "Цена риска",
        format!("{STAKES_PREFIX}{token}:0"),
    )];
    if controls.len() > 1 {
        previews.push(InlineKeyboardButton::callback(
            "Условия обхода",
            format!("{STAKES_PREFIX}{token}:1"),
        ));
    }
    Ok(InlineKeyboardMarkup::new(vec![previews, controls]))
}

#[allow(clippy::too_many_arguments)]
async fn show_stakes(
    bot: &TgBot,
    q: &CallbackQuery,
    ctx: &BotContext,
    target: ChatTarget,
    user: UserId,
    cb: &UiCallback,
    window: &ActionWindow,
    safe: bool,
) {
    if cb.user_id != user || cb.action_kind != "scene_stakes" {
        answer_toast(
            bot,
            ctx,
            q,
            "Эта карточка принадлежит другому игроку.",
            false,
        )
        .await;
        return;
    }
    if cb.payload["window_id"] == window.id.0
        && let Some(PlayerSlotState::ActionRecorded {
            stakes: Some(stakes),
            action_rev,
            source_message_id: 0,
            ready: false,
            ..
        }) = window.slots.get(&user)
        && cb.payload["action_rev"] == *action_rev
    {
        let mut parts: Vec<String> = Vec::new();
        if let Some(label) = stakes.check_label.as_deref() {
            parts.push(label.to_owned());
        }
        if let Some(formula) = &stakes.formula {
            parts.push(formula.to_string());
        }
        if let Some(dc) = stakes.dc {
            parts.push(format!("DC {dc}"));
        }
        parts.push(if safe {
            stakes.safe_fallback.clone()
        } else if stakes.failure_cost.trim().is_empty() {
            "Конкретное последствие провала не указано.".to_owned()
        } else {
            stakes.failure_cost.clone()
        });
        let plain = parts.join("\n");
        if plain.encode_utf16().count() <= 200 {
            answer_toast(bot, ctx, q, &plain, true).await;
        } else {
            let sent = bot
                .send_ephemeral_message(
                    EphemeralMessageParameters::for_callback_query(q.id.clone()),
                    escape_html(&plain),
                )
                .chat_id(target.chat_id)
                .parse_mode(ParseMode::Html)
                .send()
                .await;
            let delivered = match sent {
                Ok(m) if m.is_ephemeral() => true,
                Ok(non_eph) => {
                    if non_eph.message_id.0 > 0 {
                        let _ = crate::observe_tg(
                            &ctx.metrics,
                            "deleteMessage",
                            bot.delete_message(target.chat_id, non_eph.message_id)
                                .send(),
                        )
                        .await;
                    }
                    false
                }
                Err(_) => false,
            };
            if delivered {
                answer_toast(bot, ctx, q, "", false).await;
            } else {
                answer_toast(bot, ctx, q, &plain, true).await;
            }
        }
    } else {
        answer_toast(bot, ctx, q, "Эта карточка устарела.", false).await;
    }
}
