//! Grounded contextual scene actions engine for Ironscribe (#40).
//!
//! Replaces generic "Attack" buttons with validated, fact-backed actions derived
//! from rescue opportunities, open ally plans, fresh clues/items, and primary paths.
//! Models cannot invent arbitrary effects outside the engine's supported action catalog.

use std::collections::{HashMap, HashSet};

use dnd_domain::model::{CharacterSheet, UserId};
use dnd_domain::window::{ActionWindow, PlayerSlotState};
use serde::{Deserialize, Serialize};

/// Priority category for grounded scene actions (#40). Lower ordinal ranks higher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SceneActionCategory {
    /// Immediate ally rescue or urgent defense.
    Rescue,
    /// Cooperative hook tied to an ally's open declared plan.
    AllyPlan,
    /// Newly discovered clue, evidence press, or contextual item usage.
    FreshLead,
    /// Main scene path forward.
    PrimaryPath,
}

impl SceneActionCategory {
    #[must_use]
    pub const fn rank(self) -> u8 {
        match self {
            Self::Rescue => 0,
            Self::AllyPlan => 1,
            Self::FreshLead => 2,
            Self::PrimaryPath => 3,
        }
    }
}

/// Builds a compact [`SceneActionInput`] from currently persisted window + party state.
#[must_use]
pub fn scene_input_from_state(
    window: &ActionWindow,
    characters: &[CharacterSheet],
) -> SceneActionInput {
    let names: HashMap<UserId, &str> = characters
        .iter()
        .map(|c| (c.owner, c.name.as_str()))
        .collect();
    let mut downed_allies = Vec::new();
    let mut downed_users = Vec::new();
    let mut paused_users = Vec::new();
    let mut ally_plans = Vec::new();
    let mut items = Vec::new();

    let active_slot_count = window
        .slots
        .values()
        .filter(|s| !matches!(s, PlayerSlotState::Paused { .. }))
        .count();

    for (char_idx, c) in characters.iter().enumerate() {
        if c.is_unconscious() {
            downed_users.push(c.owner);
            downed_allies.push(DownedAllyFact {
                user: c.owner,
                hero_name: c.name.clone(),
                condition_version: 1,
            });
        }
        for (idx, item) in c.inventory.iter().enumerate() {
            let item_name = item.name.trim();
            if item_name.is_empty() {
                continue;
            }
            items.push(PartyItemFact {
                item_id: format!("i{char_idx}_{idx}"),
                label: item_name.to_string(),
                owner: c.owner,
                charges: 1,
                requires_spirit: false,
                condition_version: 1,
            });
        }
    }

    for (uid, slot) in &window.slots {
        match slot {
            PlayerSlotState::Paused { .. } => paused_users.push(*uid),
            PlayerSlotState::ActionRecorded {
                confirmed: false,
                ready: false,
                action_rev,
                ..
            } if active_slot_count >= 2 => {
                let owner_name = names.get(uid).copied().unwrap_or("Союзник");
                let short_id = format!("p{}", dnd_storage::short_window_hash(&uid.0.to_string()));
                ally_plans.push(AllyPlanFact {
                    owner: *uid,
                    owner_name: owner_name.to_string(),
                    plan_id: short_id,
                    support_label: format!("Помочь: {owner_name}"),
                    // Never embed raw unconfirmed draft text in shared callback popups.
                    support_action_text: format!("Помогаю {owner_name} в текущем действии"),
                    condition_version: (*action_rev).max(1),
                });
            }
            PlayerSlotState::Pending | PlayerSlotState::ActionRecorded { .. } => {}
        }
    }

    let primary_paths = vec![
        FreshLeadFact {
            lead_id: "scout".to_string(),
            label: "Осмотреть сцену".to_string(),
            effect_tag: "inspect".to_string(),
            action_text: "Внимательно осматриваю сцену и ищу зацепки".to_string(),
            one_shot: false,
            no_risk: true,
            condition_version: 1,
            quick_check: None,
        },
        FreshLeadFact {
            lead_id: "press".to_string(),
            label: "Продвинуться вперед".to_string(),
            effect_tag: "advance".to_string(),
            action_text: "Продвигаюсь вперед по основной цели сцены".to_string(),
            one_shot: false,
            no_risk: false,
            condition_version: 1,
            quick_check: None,
        },
    ];

    SceneActionInput {
        downed_allies,
        ally_plans,
        fresh_leads: Vec::new(),
        items,
        primary_paths,
        spirit_present: false,
        used_one_shot_ids: Vec::new(),
        paused_users,
        downed_users,
        urgent_defense_action: None,
    }
}

/// Pre-baked check specification enabling zero-LLM 1-tap dice rolls on scene buttons.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuickCheckSpec {
    pub ability: dnd_domain::model::Ability,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<dnd_domain::model::Skill>,
    #[serde(default)]
    pub is_save: bool,
    #[serde(default)]
    pub adaptive_attack: bool,
    pub dc: u8,
    pub check_label: String,
    pub failure_cost: String,
}

/// A validated, fact-backed scene action button/entry offered to players.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct SceneAction {
    /// Compact stable action ID (`<= 12` ASCII chars for compact `callback_data`).
    pub id: String,
    /// Short Russian button label (no `ё`, `—`, or `U+202F`).
    pub label: String,
    /// Category governing sort priority.
    pub category: SceneActionCategory,
    /// Distinct effect class; the top 2 shared buttons MUST differ in `effect_tag`.
    pub effect_tag: String,
    /// Public fact, item, clue, or ally slot ID backing this action.
    pub source_id: String,
    /// Users eligible to click this action. Empty means any active participant.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_users: Vec<UserId>,
    /// Safe/fallback narrative label shown if the primary condition lapses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_path: Option<String>,
    /// Removed immediately after first successful use (e.g. pressing a clue or inspecting a vent).
    #[serde(default)]
    pub one_shot: bool,
    /// True when the action resolves safely without risking HP.
    #[serde(default)]
    pub no_risk: bool,
    /// True when the action must occupy a dedicated urgent-defense row.
    #[serde(default)]
    pub urgent_defense: bool,
    /// Monotonic version of the conditions (price/cost/target/charge) required to confirm this click.
    /// A counter tick alone does not bump this; a price or target change does.
    pub condition_version: u32,
    /// Optional concise cost/price hint shown next to the label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_label: Option<String>,
    /// Action expires when leaving the current window.
    #[serde(default)]
    pub expires_after_window: bool,
    /// Exact plain-text intent handed to the turn coordinator if confirmed.
    pub action_text: String,
    /// Optional required item name/ID in the hero's inventory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_item: Option<String>,
    /// Optional minimum remaining charges required on `requires_item`.
    #[serde(default)]
    pub requires_min_charges: u32,
    /// Optional guard: requires an active spirit/ghost presence in the scene.
    #[serde(default)]
    pub requires_spirit_present: bool,
    /// Optional pre-baked roll spec for instant 1-tap button execution without an LLM round trip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quick_check: Option<QuickCheckSpec>,
}

/// Public snapshot of an item held by an active hero.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartyItemFact {
    pub item_id: String,
    pub label: String,
    pub owner: UserId,
    pub charges: u32,
    pub requires_spirit: bool,
    pub condition_version: u32,
}

/// Public snapshot of an ally's open unconfirmed plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllyPlanFact {
    pub owner: UserId,
    pub owner_name: String,
    pub plan_id: String,
    pub support_label: String,
    pub support_action_text: String,
    pub condition_version: u32,
}

/// Public snapshot of a discovered clue or fresh scene fact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FreshLeadFact {
    pub lead_id: String,
    pub label: String,
    pub effect_tag: String,
    pub action_text: String,
    pub one_shot: bool,
    pub no_risk: bool,
    pub condition_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quick_check: Option<QuickCheckSpec>,
}

/// Public snapshot of an ally currently unconscious (`0 HP`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownedAllyFact {
    pub user: UserId,
    pub hero_name: String,
    pub condition_version: u32,
}

/// Full input to [`build_scene_actions`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SceneActionInput {
    pub downed_allies: Vec<DownedAllyFact>,
    pub ally_plans: Vec<AllyPlanFact>,
    pub fresh_leads: Vec<FreshLeadFact>,
    pub items: Vec<PartyItemFact>,
    pub primary_paths: Vec<FreshLeadFact>,
    pub spirit_present: bool,
    pub used_one_shot_ids: Vec<String>,
    pub paused_users: Vec<UserId>,
    pub downed_users: Vec<UserId>,
    /// Optional urgent defense prompt (placed on its own dedicated row above ordinary buttons).
    pub urgent_defense_action: Option<SceneAction>,
}

/// Partitioned result separating the shared group keyboard from the «Еще» menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionedSceneActions {
    /// Optional dedicated urgent-defense row (shown first when present).
    pub urgent_defense: Option<SceneAction>,
    /// At most 2 shared buttons with distinct `effect_tag` values.
    pub shared_top: Vec<SceneAction>,
    /// Remaining validated actions routed into the personal «Еще» drawer.
    pub more_menu: Vec<SceneAction>,
}

/// Validation result when a player clicks a scene action button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SceneActionValidation {
    Ok,
    AlreadyUsed,
    StaleCondition,
    PlayerPaused,
    HeroDown,
    Unauthorized,
    MissingItem,
    NoCharges,
    MissingSpirit,
}

impl SceneActionValidation {
    #[must_use]
    pub const fn user_message_ru(self) -> &'static str {
        match self {
            Self::Ok => "Действие доступно.",
            Self::AlreadyUsed => "Эта возможность уже использована.",
            Self::StaleCondition => "Условия или цена изменились. Откройте актуальную сцену.",
            Self::PlayerPaused => "Вы сейчас на паузе. Снимите паузу, чтобы действовать.",
            Self::HeroDown => "Герой без сознания (0 HP). Попросите союзников о помощи.",
            Self::Unauthorized => "Это действие доступно другому участнику отряда.",
            Self::MissingItem => "Нужный предмет сейчас недоступен.",
            Self::NoCharges => "У предмета не осталось зарядов.",
            Self::MissingSpirit => "Дух покинул сцену, действие больше не применимо.",
        }
    }
}

/// Builds a deduplicated, prioritized list of grounded scene actions (#40).
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn build_scene_actions(input: &SceneActionInput) -> Vec<SceneAction> {
    let used: HashSet<&str> = input.used_one_shot_ids.iter().map(String::as_str).collect();
    let mut actions = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut seen_sources: HashSet<(String, String)> = HashSet::new();

    let mut push_unique = |action: SceneAction| {
        if action.one_shot && used.contains(action.id.as_str()) {
            return;
        }
        if action.one_shot && used.contains(action.source_id.as_str()) {
            return;
        }
        let source_key = (action.source_id.clone(), action.effect_tag.clone());
        if seen_ids.contains(&action.id) || seen_sources.contains(&source_key) {
            return;
        }
        seen_ids.insert(action.id.clone());
        seen_sources.insert(source_key);
        actions.push(action);
    };

    // 1. Rescue actions (highest priority).
    for ally in &input.downed_allies {
        let id = format!("rev{}", ally.user.0.unsigned_abs() % 1_000_000);
        push_unique(SceneAction {
            id,
            label: format!("Спасти {}", ally.hero_name),
            category: SceneActionCategory::Rescue,
            effect_tag: "rescue".to_string(),
            source_id: format!("downed:{}", ally.user.0),
            allowed_users: Vec::new(),
            fallback_path: None,
            one_shot: true,
            no_risk: false,
            urgent_defense: true,
            condition_version: ally.condition_version,
            price_label: Some("за ход".to_string()),
            expires_after_window: true,
            action_text: format!("Бросаюсь спасти {}", ally.hero_name),
            requires_item: None,
            requires_min_charges: 0,
            requires_spirit_present: false,
            quick_check: None,
        });
    }

    // 2. Open ally plans (support hook for another participant).
    for plan in &input.ally_plans {
        if input.paused_users.contains(&plan.owner) {
            continue;
        }
        push_unique(SceneAction {
            id: plan.plan_id.clone(),
            label: plan.support_label.clone(),
            category: SceneActionCategory::AllyPlan,
            effect_tag: "ally_support".to_string(),
            source_id: format!("plan:{}:{}", plan.owner.0, plan.plan_id),
            allowed_users: Vec::new(),
            fallback_path: None,
            one_shot: false,
            no_risk: true,
            urgent_defense: false,
            condition_version: plan.condition_version,
            price_label: Some("за ход".to_string()),
            expires_after_window: true,
            action_text: plan.support_action_text.clone(),
            requires_item: None,
            requires_min_charges: 0,
            requires_spirit_present: false,
            quick_check: None,
        });
    }

    // 3. Fresh leads / clues.
    for lead in &input.fresh_leads {
        push_unique(SceneAction {
            id: lead.lead_id.clone(),
            label: lead.label.clone(),
            category: SceneActionCategory::FreshLead,
            effect_tag: lead.effect_tag.clone(),
            source_id: lead.lead_id.clone(),
            allowed_users: Vec::new(),
            fallback_path: None,
            one_shot: lead.one_shot,
            no_risk: lead.no_risk,
            urgent_defense: false,
            condition_version: lead.condition_version,
            price_label: None,
            expires_after_window: false,
            action_text: lead.action_text.clone(),
            requires_item: None,
            requires_min_charges: 0,
            requires_spirit_present: false,
            quick_check: lead.quick_check.clone(),
        });
    }

    // 4. Contextual items (only when charges > 0 and spirit condition holds).
    for item in &input.items {
        if item.charges == 0 {
            continue;
        }
        if item.requires_spirit && !input.spirit_present {
            continue;
        }
        push_unique(SceneAction {
            id: item.item_id.clone(),
            label: item.label.clone(),
            category: SceneActionCategory::FreshLead,
            effect_tag: "item".to_string(),
            source_id: format!("item:{}", item.item_id),
            allowed_users: vec![item.owner],
            fallback_path: None,
            one_shot: true,
            no_risk: true,
            urgent_defense: false,
            condition_version: item.condition_version,
            price_label: Some(format!("{} зар.", item.charges)),
            expires_after_window: false,
            action_text: format!("Использую «{}»", item.label),
            requires_item: Some(item.item_id.clone()),
            requires_min_charges: 1,
            requires_spirit_present: item.requires_spirit,
            quick_check: None,
        });
    }

    // 5. Primary paths forward.
    for path in &input.primary_paths {
        push_unique(SceneAction {
            id: path.lead_id.clone(),
            label: path.label.clone(),
            category: SceneActionCategory::PrimaryPath,
            effect_tag: path.effect_tag.clone(),
            source_id: path.lead_id.clone(),
            allowed_users: Vec::new(),
            fallback_path: None,
            one_shot: path.one_shot,
            no_risk: path.no_risk,
            urgent_defense: false,
            condition_version: path.condition_version,
            price_label: None,
            expires_after_window: false,
            action_text: path.action_text.clone(),
            requires_item: None,
            requires_min_charges: 0,
            requires_spirit_present: false,
            quick_check: path.quick_check.clone(),
        });
    }

    actions.sort_by_key(|a| a.category.rank());
    actions
}

/// Splits validated actions into: optional urgent-defense row, top-2 distinct `effect_tag`
/// shared buttons, and overflow routed into the personal «Еще» menu (#40/#41).
#[must_use]
pub fn partition_scene_actions(
    mut urgent_defense_action: Option<SceneAction>,
    actions: Vec<SceneAction>,
) -> PartitionedSceneActions {
    let mut shared_top = Vec::with_capacity(2);
    let mut seen_effects: HashSet<String> = HashSet::new();
    let mut more_menu = Vec::new();

    for action in actions {
        let is_shared = action.allowed_users.is_empty();
        if is_shared && action.urgent_defense && urgent_defense_action.is_none() {
            urgent_defense_action = Some(action);
        } else if is_shared
            && shared_top.len() < 2
            && seen_effects.insert(action.effect_tag.clone())
        {
            shared_top.push(action);
        } else {
            more_menu.push(action);
        }
    }

    PartitionedSceneActions {
        urgent_defense: urgent_defense_action,
        shared_top,
        more_menu,
    }
}

/// Re-validates a clicked action against current state before executing or locking (#40/#41).
#[must_use]
pub fn validate_scene_action_click(
    action: &SceneAction,
    actor: UserId,
    clicked_condition_version: u32,
    input: &SceneActionInput,
) -> SceneActionValidation {
    if input.paused_users.contains(&actor) {
        return SceneActionValidation::PlayerPaused;
    }
    if input.downed_users.contains(&actor) {
        return SceneActionValidation::HeroDown;
    }
    if !action.allowed_users.is_empty() && !action.allowed_users.contains(&actor) {
        return SceneActionValidation::Unauthorized;
    }
    if action.one_shot
        && (input.used_one_shot_ids.contains(&action.id)
            || input.used_one_shot_ids.contains(&action.source_id))
    {
        return SceneActionValidation::AlreadyUsed;
    }
    if clicked_condition_version != action.condition_version {
        return SceneActionValidation::StaleCondition;
    }
    if action.requires_spirit_present && !input.spirit_present {
        return SceneActionValidation::MissingSpirit;
    }
    if let Some(req_item) = &action.requires_item {
        let Some(item) = input.items.iter().find(|it| &it.item_id == req_item) else {
            return SceneActionValidation::MissingItem;
        };
        if item.charges < action.requires_min_charges.max(1) {
            return SceneActionValidation::NoCharges;
        }
    }
    SceneActionValidation::Ok
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lead(id: &str, label: &str, effect: &str, one_shot: bool) -> FreshLeadFact {
        FreshLeadFact {
            lead_id: id.to_string(),
            label: label.to_string(),
            effect_tag: effect.to_string(),
            action_text: label.to_string(),
            one_shot,
            no_risk: false,
            condition_version: 1,
            quick_check: None,
        }
    }

    #[test]
    fn prioritizes_rescue_ally_plan_fresh_lead_primary_and_deduplicates() {
        let input = SceneActionInput {
            downed_allies: vec![DownedAllyFact {
                user: UserId(10),
                hero_name: "Брам".into(),
                condition_version: 2,
            }],
            ally_plans: vec![AllyPlanFact {
                owner: UserId(20),
                owner_name: "Нора".into(),
                plan_id: "pl1".into(),
                support_label: "Отвлечь гуся".into(),
                support_action_text: "Отвлекаю гуся".into(),
                condition_version: 1,
            }],
            fresh_leads: vec![
                lead("cl1", "Прижать уликой", "leverage", true),
                lead("cl1", "Дубликат улики", "leverage", true),
                lead("cl2", "Еще одна улика", "leverage", false),
            ],
            items: vec![
                PartyItemFact {
                    item_id: "cnd".into(),
                    label: "Зажечь свечу".into(),
                    owner: UserId(30),
                    charges: 1,
                    requires_spirit: true,
                    condition_version: 1,
                },
                PartyItemFact {
                    item_id: "empty".into(),
                    label: "Пустая фляга".into(),
                    owner: UserId(30),
                    charges: 0,
                    requires_spirit: false,
                    condition_version: 1,
                },
            ],
            primary_paths: vec![lead("p1", "Войти в зал", "advance", false)],
            spirit_present: true,
            ..Default::default()
        };

        let built = build_scene_actions(&input);
        assert_eq!(built[0].category, SceneActionCategory::Rescue);
        assert_eq!(built[1].category, SceneActionCategory::AllyPlan);
        assert_eq!(built[2].id, "cl1");
        assert!(built.iter().all(|a| a.id != "empty"));
        assert_eq!(built.last().unwrap().id, "p1");

        let part = partition_scene_actions(None, built);
        assert_eq!(part.shared_top.len(), 2);
        assert_ne!(part.shared_top[0].effect_tag, part.shared_top[1].effect_tag);
        assert!(part.more_menu.iter().any(|a| a.id == "cl2"));
    }

    #[test]
    fn validates_spirit_charges_pause_downed_one_shot_and_condition_version() {
        let candle = PartyItemFact {
            item_id: "cnd".into(),
            label: "Зажечь свечу".into(),
            owner: UserId(30),
            charges: 1,
            requires_spirit: true,
            condition_version: 3,
        };
        let input = SceneActionInput {
            items: vec![candle],
            spirit_present: true,
            paused_users: vec![UserId(40)],
            downed_users: vec![UserId(50)],
            ..Default::default()
        };
        let actions = build_scene_actions(&input);
        assert_eq!(actions.len(), 1);
        let act = &actions[0];

        assert_eq!(
            validate_scene_action_click(act, UserId(30), 3, &input),
            SceneActionValidation::Ok
        );
        assert_eq!(
            validate_scene_action_click(act, UserId(99), 3, &input),
            SceneActionValidation::Unauthorized
        );
        assert_eq!(
            validate_scene_action_click(act, UserId(40), 3, &input),
            SceneActionValidation::PlayerPaused
        );
        assert_eq!(
            validate_scene_action_click(act, UserId(50), 3, &input),
            SceneActionValidation::HeroDown
        );
        assert_eq!(
            validate_scene_action_click(act, UserId(30), 2, &input),
            SceneActionValidation::StaleCondition
        );

        let mut no_spirit = input.clone();
        no_spirit.spirit_present = false;
        assert_eq!(
            validate_scene_action_click(act, UserId(30), 3, &no_spirit),
            SceneActionValidation::MissingSpirit
        );

        let mut used = input.clone();
        used.used_one_shot_ids.push("cnd".into());
        assert_eq!(
            validate_scene_action_click(act, UserId(30), 3, &used),
            SceneActionValidation::AlreadyUsed
        );

        let mut zero_charge = input;
        zero_charge.items[0].charges = 0;
        assert_eq!(
            validate_scene_action_click(act, UserId(30), 3, &zero_charge),
            SceneActionValidation::NoCharges
        );
    }

    #[test]
    fn hides_ally_plan_when_owner_paused_and_keeps_distinct_effects_on_top() {
        let input = SceneActionInput {
            ally_plans: vec![AllyPlanFact {
                owner: UserId(20),
                owner_name: "Нора".into(),
                plan_id: "pl1".into(),
                support_label: "Отвлечь".into(),
                support_action_text: "Отвлекаю".into(),
                condition_version: 1,
            }],
            fresh_leads: vec![
                lead("l1", "Осмотреть щель", "inspect", true),
                lead("l2", "Осмотреть ящик", "inspect", true),
                lead("l3", "Уговорить стража", "social", false),
            ],
            paused_users: vec![UserId(20)],
            ..Default::default()
        };
        let built = build_scene_actions(&input);
        assert!(built.iter().all(|a| a.id != "pl1"));
        let part = partition_scene_actions(None, built);
        assert_eq!(part.shared_top.len(), 2);
        assert_eq!(part.shared_top[0].id, "l1");
        assert_eq!(part.shared_top[1].id, "l3");
        assert_eq!(part.more_menu.len(), 1);
        assert_eq!(part.more_menu[0].id, "l2");
    }
}
