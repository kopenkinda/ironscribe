//! Quick actions attached to a specific published Telegram post.

use super::{answer_toast, scene_input_from_state};
use crate::TgBot;
use crate::bot::{BotContext, SHARED_BUTTON_USER, now_ms, short_token};
use crate::delivery::callback_expiry_for_window;
use crate::render::escape_html;
use crate::target::{ChatTarget, send_text_html_reply};
use dnd_domain::memory::{EntryKind, EpistemicEntry, EpistemicStatus};
use dnd_domain::model::{Ability, CampaignProjection, CharacterSheet, Skill, UserId};
use dnd_domain::scenario::{SceneId, SceneKind, SceneNode};
use dnd_domain::window::{ActionWindow, PlayerSlotState, RollOutcome, WindowKind, WindowStatus};
use dnd_engine::coordinator::EngineError;
use dnd_engine::scene_actions::{
    FreshLeadFact, QuickCheckSpec, SceneAction, SceneActionCategory, SceneActionInput,
    SceneActionValidation, build_scene_actions, partition_scene_actions,
    validate_scene_action_click,
};
use dnd_storage::UiCallback;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use teloxide::prelude::{Request as _, Requester as _};
use teloxide::types::{
    CallbackQuery, InlineKeyboardButton, InlineKeyboardMarkup, MessageId, ParseMode,
};
use tg_raw::{BotApi10Ext as _, EphemeralMessageParameters, SendEphemeralMessageSetters as _};

#[cfg(test)]
mod tests;

const ACTION_PREFIX: &str = "sa:p:";
const MORE_PREFIX: &str = "sm:p:";

#[derive(Serialize, Deserialize)]
struct PublishedMenu {
    window_id: String,
    scene_id: String,
    shared_count: usize,
    actions: Vec<SceneAction>,
    lead_id: Option<String>,
}

fn short_enemy_name(full: &str) -> String {
    let first = full
        .split_whitespace()
        .next()
        .unwrap_or(full)
        .trim_end_matches(['.', ',', '!', '?', ':', ';', '"', '«', '»']);
    crate::render::truncate_preview(&first.replace('ё', "е").replace('Ё', "Е"), 14)
}

fn path_fact(id: &str, label: String, action_text: String, qc: QuickCheckSpec) -> FreshLeadFact {
    FreshLeadFact {
        lead_id: id.into(),
        label,
        effect_tag: id.into(),
        action_text,
        one_shot: false,
        no_risk: false,
        condition_version: 1,
        quick_check: Some(qc),
    }
}

#[allow(clippy::too_many_arguments)]
fn fixed_path(
    id: &str,
    label: &str,
    action_text: &str,
    ability: Ability,
    skill: Skill,
    dc: u8,
    check_label: &str,
    failure_cost: &str,
) -> FreshLeadFact {
    path_fact(
        id,
        label.into(),
        action_text.into(),
        QuickCheckSpec {
            ability,
            skill: Some(skill),
            is_save: false,
            adaptive_attack: false,
            dc,
            check_label: check_label.into(),
            failure_cost: failure_cost.into(),
        },
    )
}

#[allow(clippy::too_many_lines)]
fn contextual_input(
    window: &ActionWindow,
    party: &[CharacterSheet],
    scene: &SceneNode,
    projection: Option<&CampaignProjection>,
) -> SceneActionInput {
    let mut input = scene_input_from_state(window, party);
    // Character inventories do not carry a public visibility flag or reliable charges.
    input.items.clear();
    let enemies = match projection {
        Some(p) if p.current_scene_id == window.scene_id => p.active_enemies.as_slice(),
        Some(_) => &[],
        None => scene.enemies.as_slice(),
    };

    if let Some((enemy, tel)) = enemies
        .iter()
        .filter(|e| e.is_alive())
        .find_map(|e| e.telegraphed_attack.as_ref().map(|t| (e, t)))
    {
        input.urgent_defense_action = Some(SceneAction {
            id: "dodge_tel".into(),
            label: "Уклониться от удара".into(),
            category: SceneActionCategory::Rescue,
            effect_tag: "urgent_dodge".into(),
            source_id: format!("tel:{}", enemy.id),
            allowed_users: Vec::new(),
            fallback_path: None,
            one_shot: true,
            no_risk: false,
            urgent_defense: true,
            condition_version: 1,
            price_label: None,
            expires_after_window: true,
            action_text: format!("Уклоняюсь от атаки «{}» ({})", tel.name, enemy.name),
            requires_item: None,
            requires_min_charges: 0,
            requires_spirit_present: false,
            quick_check: Some(QuickCheckSpec {
                ability: tel.save_ability,
                skill: None,
                is_save: true,
                adaptive_attack: false,
                dc: tel.save_dc,
                check_label: "Спасбросок".into(),
                failure_cost: format!("полный удар «{}»", tel.name),
            }),
        });
    }

    let inspect = input.primary_paths.into_iter().next();
    let first_alive = enemies.iter().find(|e| e.is_alive());
    let paths: Vec<FreshLeadFact> = match scene.kind {
        SceneKind::Combat | SceneKind::BossFinale => {
            if let Some(enemy) = first_alive {
                vec![
                    path_fact(
                        "strike",
                        format!("Ударить ({})", short_enemy_name(&enemy.name)),
                        format!("Атакую противника ({}) в открытую.", enemy.name),
                        QuickCheckSpec {
                            ability: Ability::Str,
                            skill: None,
                            is_save: false,
                            adaptive_attack: true,
                            dc: enemy.ac.clamp(10, 16),
                            check_label: "Атака".into(),
                            failure_cost: format!("ответный удар ({})", enemy.name),
                        },
                    ),
                    path_fact(
                        "flank",
                        "Маневр в брешь".into(),
                        format!("Ищу брешь в защите ({}) и захожу с фланга.", enemy.name),
                        QuickCheckSpec {
                            ability: Ability::Dex,
                            skill: Some(Skill::Acrobatics),
                            is_save: false,
                            adaptive_attack: false,
                            dc: enemy.ac.saturating_sub(1).clamp(10, 15),
                            check_label: "Акробатика".into(),
                            failure_cost: "потеря позиции под ударом".into(),
                        },
                    ),
                ]
            } else {
                vec![
                    fixed_path(
                        "press",
                        "Занять позицию",
                        "Занимаю выгодную позицию перед угрозой.",
                        Ability::Str,
                        Skill::Athletics,
                        11,
                        "Атлетика",
                        "потеря инициативы",
                    ),
                    fixed_path(
                        "scan",
                        "Найти засаду",
                        "Проверяю укрытия и пути отхода.",
                        Ability::Wis,
                        Skill::Perception,
                        12,
                        "Внимательность",
                        "упущенная деталь",
                    ),
                ]
            }
        }
        SceneKind::Social => vec![
            fixed_path(
                "press_npc",
                "Разговорить зал",
                "Вытягиваю у очевидцев конкретные имена и детали.",
                Ability::Cha,
                Skill::Persuasion,
                11,
                "Убеждение",
                "собеседники замыкаются",
            ),
            fixed_path(
                "spot_tell",
                "Поймать на лжи",
                "Слежу за жестами и ищу скрытую улику рядом.",
                Ability::Wis,
                Skill::Insight,
                12,
                "Проницательность",
                "лишние подозрения",
            ),
        ],
        SceneKind::Chase => vec![
            fixed_path(
                "shortcut",
                "Срезать угол",
                "Рву вперед через опасный срез, чтобы сократить дистанцию.",
                Ability::Dex,
                Skill::Acrobatics,
                12,
                "Акробатика",
                "ушиб на бегу",
            ),
            fixed_path(
                "intercept",
                "Перехватить цель",
                "Читаю маршрут и иду наперерез беглецу.",
                Ability::Wis,
                Skill::Perception,
                13,
                "Внимательность",
                "цель отрывается на шаг",
            ),
        ],
        SceneKind::Heist => vec![
            fixed_path(
                "sneak",
                "Скользнуть в тени",
                "Пробираюсь мимо охраны в слепой зоне.",
                Ability::Dex,
                Skill::Stealth,
                12,
                "Скрытность",
                "рост тревоги",
            ),
            fixed_path(
                "bypass",
                "Вскрыть обход",
                "Ищу черный ход, засов или слабый узел.",
                Ability::Dex,
                Skill::SleightOfHand,
                12,
                "Ловкость рук",
                "шум у преграды",
            ),
        ],
        SceneKind::Explore => vec![
            fixed_path(
                "search_clue",
                "Найти улику",
                "Обыскиваю ключевые точки сцены в поисках зацепки.",
                Ability::Int,
                Skill::Investigation,
                11,
                "Расследование",
                "потеря времени",
            ),
            fixed_path(
                "push_ahead",
                "Пробиться дальше",
                "Решительно веду отряд вперед к следующему рубежу.",
                Ability::Str,
                Skill::Athletics,
                12,
                "Атлетика",
                "шум и усталость",
            ),
        ],
        SceneKind::Rest => vec![fixed_path(
            "watch",
            "Держать дозор",
            "Встаю на дозор, пока отряд переводит дух.",
            Ability::Wis,
            Skill::Perception,
            10,
            "Внимательность",
            "тревожный шорох у лагеря",
        )],
    };
    input.primary_paths = paths.into_iter().chain(inspect).collect();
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
    let projection = match ctx
        .coordinator
        .storage
        .get_campaign_projection(&window.campaign_id)
        .await
    {
        Ok(proj) => proj,
        Err(err) => {
            tracing::warn!(
                campaign_id = %window.campaign_id.0,
                error = %err,
                "failed to load campaign projection for scene buttons"
            );
            return None;
        }
    };
    Some(contextual_input(window, party, scene, projection.as_ref()))
}

fn button(token: &str, index: usize, action: &SceneAction) -> InlineKeyboardButton {
    let short: String = action
        .label
        .split_whitespace()
        .take(3)
        .map(|word| word.trim_end_matches(':'))
        .collect::<Vec<_>>()
        .join(" ");
    let label = crate::render::truncate_preview(&short.replace('ё', "е").replace('Ё', "Е"), 26);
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
        action_text: format!("Проверяю открытую зацепку ({}).", entry.text),
        one_shot: false,
        no_risk: false,
        condition_version: 1,
        quick_check: Some(QuickCheckSpec {
            ability: Ability::Int,
            skill: Some(Skill::Investigation),
            is_save: false,
            adaptive_attack: false,
            dc: 11,
            check_label: "Расследование".into(),
            failure_cost: "зацепка ускользает".into(),
        }),
    });
}

pub(crate) async fn publish_keyboard_with_item_count(
    ctx: &BotContext,
    window: &ActionWindow,
    party: &[CharacterSheet],
    public_html: Option<&str>,
) -> Option<(InlineKeyboardMarkup, u64)> {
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
    let urgent = input.urgent_defense_action.take();
    let part = partition_scene_actions(urgent, build_scene_actions(&input));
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
    let item_offers = count_item_actions(&menu.actions[..menu.shared_count]);
    Some((InlineKeyboardMarkup::new(rows), item_offers))
}

pub(crate) fn count_item_actions(actions: &[SceneAction]) -> u64 {
    u64::try_from(actions.iter().filter(|a| a.requires_item.is_some()).count()).unwrap_or(0)
}

#[cfg(test)]
pub(crate) async fn publish_keyboard(
    ctx: &BotContext,
    window: &ActionWindow,
    party: &[CharacterSheet],
    public_html: Option<&str>,
) -> Option<InlineKeyboardMarkup> {
    publish_keyboard_with_item_count(ctx, window, party, public_html)
        .await
        .map(|(kb, _)| kb)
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
    ctx: &Arc<BotContext>,
    data: &str,
    user: UserId,
) -> bool {
    if data.starts_with("sa:s:") {
        answer_toast(bot, ctx, q, "Эта карточка устарела.", false).await;
        return true;
    }
    let request = if let Some(token) = data.strip_prefix(MORE_PREFIX) {
        Some((token, None))
    } else {
        data.strip_prefix(ACTION_PREFIX)
            .and_then(|s| s.split_once(':'))
            .and_then(|(token, index)| {
                index
                    .parse::<usize>()
                    .ok()
                    .map(|index| (token, Some(index)))
            })
    };
    let Some((token, index)) = request else {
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
                    now,
                    Some(msg.id),
                )
                .await;
            }
        } else {
            answer_toast(bot, ctx, q, "Вы не участвуете в текущей партии.", false).await;
        }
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
        let urgent = input.urgent_defense_action.take();
        let part = partition_scene_actions(urgent, build_scene_actions(&input));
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
        let item_offers = count_item_actions(&fresh_menu.actions);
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
                ctx.metrics.record_play_event_by(
                    dnd_telemetry::GameModeLabel::D20,
                    crate::active_party_size(&window),
                    dnd_telemetry::InputSourceLabel::Callback,
                    dnd_telemetry::PlayEventLabel::ItemOffered,
                    item_offers,
                );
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
                ctx.metrics.record_play_event_by(
                    dnd_telemetry::GameModeLabel::D20,
                    crate::active_party_size(&window),
                    dnd_telemetry::InputSourceLabel::Callback,
                    dnd_telemetry::PlayEventLabel::ItemOffered,
                    item_offers,
                );
            }
        } else {
            answer_toast(bot, ctx, q, "Дополнительные действия", false).await;
            if send_text_html_reply(
                bot,
                &ctx.metrics,
                target,
                "<b>Дополнительные действия</b>",
                Some(kb),
                Some(msg.id),
            )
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
        }
    }
    true
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn submit(
    bot: &TgBot,
    q: &CallbackQuery,
    ctx: &Arc<BotContext>,
    target: ChatTarget,
    reply: MessageId,
    window: &ActionWindow,
    user: UserId,
    _hero: &str,
    action: &SceneAction,
) {
    let ui_t0 = std::time::Instant::now();
    let party = crate::active_party_size(window);
    let outcome = match ctx
        .coordinator
        .execute_quick_scene_action(&window.campaign_id, &window.id, user, action, now_ms())
        .await
    {
        Ok(outcome) => outcome,
        Err(EngineError::QuickActionSlotTaken) => {
            answer_toast(bot, ctx, q, "У вас уже есть заявка на этот ход.", false).await;
            return;
        }
        Err(EngineError::QuickActionInFlight) => {
            answer_toast(bot, ctx, q, "Уже бросаем кубик…", false).await;
            return;
        }
        Err(EngineError::InvalidToolArgs(msg)) => {
            answer_toast(bot, ctx, q, &msg, true).await;
            return;
        }
        Err(EngineError::NoOpenWindow) => {
            answer_toast(bot, ctx, q, "Этот ход уже закрыт.", false).await;
            return;
        }
        Err(error) => {
            answer_toast(
                bot,
                ctx,
                q,
                "Не удалось выполнить действие. Попробуйте еще раз.",
                false,
            )
            .await;
            let _ = crate::bot::report_error_with_ctx(bot, target, ctx, error).await;
            return;
        }
    };

    let (toast, html) = if let (Some(roll), Some(dc), Some(verdict)) =
        (&outcome.roll, outcome.stakes.dc, outcome.outcome)
    {
        let (emoji, tag) = match verdict {
            RollOutcome::CriticalSuccess => ("💥", "КРИТ!"),
            RollOutcome::FullSuccess => ("🎲", "ЕСТЬ!"),
            RollOutcome::PartialSuccess => ("🎲", "С ЦЕНОЙ"),
            RollOutcome::Failure => ("🎲", "МИМО"),
        };
        let risk = match verdict {
            RollOutcome::PartialSuccess | RollOutcome::Failure
                if !outcome.stakes.failure_cost.trim().is_empty() =>
            {
                format!(
                    " · Риск: {}",
                    escape_html(outcome.stakes.failure_cost.trim())
                )
            }
            _ => String::new(),
        };
        let wait = if outcome.waiting_names.is_empty() {
            String::new()
        } else {
            let joined = outcome
                .waiting_names
                .iter()
                .map(|n| escape_html(n))
                .collect::<Vec<_>>()
                .join(", ");
            format!("\n<i>Ждем ход от {joined}</i>")
        };
        let card = format!(
            "{emoji} <b>{}</b> · <b>{}</b> против {dc} · <b>{tag}</b>\n{} (<code>{}</code>){risk}{wait}",
            escape_html(&outcome.hero_name),
            roll.total,
            escape_html(&action.action_text),
            escape_html(&roll.to_string()),
        );
        (format!("🎲 {} против {dc} · {tag}", roll.total), card)
    } else {
        let wait = if outcome.waiting_names.is_empty() {
            String::new()
        } else {
            let joined = outcome
                .waiting_names
                .iter()
                .map(|n| escape_html(n))
                .collect::<Vec<_>>()
                .join(", ");
            format!("\n<i>Ждем ход от {joined}</i>")
        };
        (
            format!("✅ {}", action.label),
            format!(
                "✅ <b>{}</b> · {}{wait}",
                escape_html(&outcome.hero_name),
                escape_html(&action.action_text),
            ),
        )
    };

    answer_toast(bot, ctx, q, &toast, false).await;
    ctx.metrics.record_play_stage_duration(
        dnd_telemetry::GameModeLabel::D20,
        party,
        dnd_telemetry::PlayStageLabel::UiReply,
        ui_t0.elapsed().as_secs_f64(),
    );
    ctx.metrics.record_turn_submitted();
    if let Some(roll) = &outcome.roll {
        ctx.metrics
            .record_roll(crate::render::extract_natural_d20(roll));
    }
    ctx.metrics.record_play_event(
        dnd_telemetry::GameModeLabel::D20,
        party,
        dnd_telemetry::InputSourceLabel::SceneButton,
        dnd_telemetry::PlayEventLabel::ProposalSelected,
    );
    if crate::bot::should_record_slot_started(false, false, outcome.action_rev) {
        ctx.metrics.record_play_event(
            dnd_telemetry::GameModeLabel::D20,
            party,
            dnd_telemetry::InputSourceLabel::SceneButton,
            dnd_telemetry::PlayEventLabel::SlotStarted,
        );
    }
    ctx.metrics.record_play_event(
        dnd_telemetry::GameModeLabel::D20,
        party,
        dnd_telemetry::InputSourceLabel::SceneButton,
        dnd_telemetry::PlayEventLabel::SlotConfirmed,
    );
    let _ = ctx
        .coordinator
        .storage
        .increment_chat_activity(
            target.chat_id.0,
            1,
            i64::from(outcome.roll.is_some()),
            0,
            now_ms(),
        )
        .await;
    dnd_telemetry::log_biz_event(
        "turn_submitted",
        target.chat_id.0,
        None,
        Some(&window.campaign_id.0),
        "source=scene_button_one_tap",
    );

    if let Err(err) =
        send_text_html_reply(bot, &ctx.metrics, target, &html, None, Some(reply)).await
    {
        tracing::warn!(
            campaign_id = %window.campaign_id.0,
            error = %err,
            "failed to send one-tap roll reply card"
        );
    }
    if outcome.ready_to_resolve {
        crate::delivery::spawn_window_resolution(
            bot.clone(),
            target,
            ctx.clone(),
            window.campaign_id.clone(),
            outcome.window.id.clone(),
            None,
            "resolved",
        );
    }
}
