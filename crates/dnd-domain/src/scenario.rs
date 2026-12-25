//! Scenario graphs: scene nodes with edges, a front clock, and structural
//! validation (start/finale counts, edge targets, finale reachability).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::model::{Ability, CampaignMode};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SceneKind {
    #[default]
    Explore,
    Combat,
    Social,
    Chase,
    Heist,
    Rest,
    BossFinale,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegraphedAttack {
    pub name: String,
    pub damage_formula: String,
    pub save_ability: Ability,
    pub save_dc: u8,
    pub description: String,
}

const fn default_phase() -> u8 {
    1
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CombatEnemy {
    pub id: String,
    pub name: String,
    pub hp_current: i32,
    pub hp_max: u16,
    pub ac: u8,
    pub to_hit: i8,
    pub damage_formula: String,
    pub damage_type: String,
    #[serde(default)]
    pub is_boss: bool,
    #[serde(default = "default_phase")]
    pub phase: u8,
    #[serde(default = "default_phase")]
    pub max_phases: u8,
    #[serde(default)]
    pub telegraphed_attack: Option<TelegraphedAttack>,
    #[serde(default)]
    pub defeated: bool,
}

impl CombatEnemy {
    #[must_use]
    pub const fn is_alive(&self) -> bool {
        !self.defeated && self.hp_current > 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SceneTrackKind {
    Resolve,
    Distance,
    Alert,
}

impl SceneTrackKind {
    #[must_use]
    pub const fn label_ru(self) -> &'static str {
        match self {
            Self::Resolve => "Решимость",
            Self::Distance => "Дистанция",
            Self::Alert => "Тревога",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SceneTrack {
    pub kind: SceneTrackKind,
    pub label: String,
    #[serde(default)]
    pub current: u8,
    pub max: u8,
    #[serde(default)]
    pub flashbacks_left: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactionStanding {
    pub id: String,
    pub name: String,
    pub score: i8,
}

const fn default_act() -> u8 {
    1
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SceneId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SceneEdge {
    pub to: SceneId,
    pub label: String,
    pub requires_vote: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SceneNode {
    pub id: SceneId,
    pub title: String,
    pub is_start: bool,
    pub is_finale: bool,
    pub required: bool,
    /// The observable opening shown to players when they enter this scene.
    #[serde(default)]
    pub player_intro: String,
    pub prompt_seed: String,
    pub clues: Vec<String>,
    pub edges: Vec<SceneEdge>,
    pub no_vote_world_event: Option<String>,
    #[serde(default)]
    pub kind: SceneKind,
    #[serde(default)]
    pub enemies: Vec<CombatEnemy>,
    #[serde(default = "default_act")]
    pub act: u8,
    #[serde(default)]
    pub track: Option<SceneTrack>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontClock {
    pub name: String,
    pub current: u8,
    pub max: u8,
    pub escalation_steps: Vec<String>,
}

impl FrontClock {
    pub fn tick(&mut self) -> Option<&str> {
        if self.current >= self.max {
            return None;
        }
        self.current = self.current.saturating_add(1);
        let idx = usize::from(self.current - 1);
        self.escalation_steps.get(idx).map(String::as_str)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScenarioError {
    #[error("expected exactly one start scene, found none")]
    NoStart,
    #[error("expected exactly one start scene, found {count}")]
    MultipleStarts { count: usize },
    #[error("expected at least one finale scene")]
    NoFinale,
    #[error("scene {from} has an edge to unknown scene {to}")]
    UnknownEdgeTarget { from: String, to: String },
    #[error("scene {scene} cannot reach any finale")]
    NoPathToFinale { scene: String },
    #[error("scenario id is empty")]
    EmptyId,
    #[error("scenario title is empty")]
    EmptyTitle,
    #[error("scenario version must be >= 1")]
    InvalidVersion,
    #[error("scenario must have at least 3 scenes, found {count}")]
    TooFewScenes { count: usize },
    #[error("front clock must have name and max >= 2")]
    InvalidClock,
    #[error("scene {scene} has empty player_intro")]
    EmptyPlayerIntro { scene: String },
    #[error("scene {scene} has empty prompt_seed")]
    EmptyPromptSeed { scene: String },
    #[error("scene {scene} cannot be both start and finale")]
    StartIsFinale { scene: String },
    #[error("scene {scene} is unreachable from start")]
    UnreachableFromStart { scene: String },
    #[error("scene {scene} has invalid id format")]
    InvalidSceneId { scene: String },
    #[error("scene {scene} mixes vote and non-vote edges")]
    MixedVoteEdges { scene: String },
    #[error("vote scene {scene} must have at least 2 distinct targets and labels")]
    InvalidVoteFork { scene: String },
    #[error("scenario must have at least one vote fork scene")]
    MissingVoteFork,
    #[error("front clock escalation_steps length must equal max")]
    ClockStepsMismatch,
    #[error("field {field} exceeds max length")]
    FieldTooLong { field: String },
    #[error("story hook {hook}: {reason}")]
    InvalidStoryHook { hook: String, reason: String },
    #[error("scene map key {key} does not match node id {id}")]
    SceneKeyMismatch { key: String, id: String },
    #[error("start scene {scene} cannot be a vote-only fork")]
    StartCannotBeVoteFork { scene: String },
    #[error("invalid pregen: {reason}")]
    InvalidPregen { reason: String },
}

const fn default_scenario_version() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScenarioPregen {
    /// Archetype key: `"fighter"`, `"rogue"`, `"cleric"`, or `"wizard"`.
    pub archetype: String,
    /// Character name fitting the scenario setting.
    pub name: String,
    /// Optional short role label fitting the setting (e.g. "штурман-абордажник").
    #[serde(default)]
    pub role_label: String,
    /// Thematic starting equipment items.
    #[serde(default)]
    pub gear: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScenarioConcept {
    #[serde(default)]
    pub setting: String,
    #[serde(default)]
    pub atmosphere: String,
    #[serde(default)]
    pub conflict: String,
    #[serde(default)]
    pub antagonist: String,
    #[serde(default)]
    pub tone: String,
    /// Positive sensory cues guiding DM narration for this world.
    #[serde(default)]
    pub palette: Vec<String>,
    /// Axis tags chosen by the seed deck for draw-without-replacement across chat history.
    #[serde(default)]
    pub seed_tags: Vec<String>,
    /// DM-only secret reality behind the visible threat (never shown to players, never logged).
    #[serde(default)]
    pub hidden_truth: String,
    /// DM-only: what unfolds if the party naively spares, saves, or trusts the threat (never logged).
    #[serde(default)]
    pub catastrophe_outcome: String,
    /// True when the generator rolled a mandatory dark twist for this scenario.
    #[serde(default)]
    pub dark_twist_active: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookKind {
    #[default]
    Item,
    CodeOrIntel,
    PlanOrMap,
    NpcDebt,
    Secret,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoryHook {
    /// Short slug (`a-z`, `0-9`, `-`).
    pub id: String,
    #[serde(default)]
    pub kind: HookKind,
    pub title: String,
    /// Scene where the party can discover this detail (`None` if carried as starting gear).
    #[serde(default)]
    pub setup_scene: Option<SceneId>,
    /// Optional pregen archetype carrying this item at game start (`fighter`, `rogue`, `cleric`, `wizard`).
    #[serde(default)]
    pub pregen_archetype: Option<String>,
    #[serde(default)]
    pub setup_hint: String,
    /// One or more scenes where this detail pays off.
    #[serde(default)]
    pub payoff_scenes: Vec<SceneId>,
    #[serde(default)]
    pub payoff_effect: String,
    /// Soft-gating fallback if the party arrives without this detail.
    #[serde(default)]
    pub fallback_note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScenarioGraph {
    pub id: String,
    #[serde(default = "default_scenario_version")]
    pub version: u32,
    pub title: String,
    pub max_windows: u16,
    pub front: FrontClock,
    pub scenes: BTreeMap<SceneId, SceneNode>,
    #[serde(default)]
    pub pregens: Vec<ScenarioPregen>,
    #[serde(default)]
    pub concept: Option<ScenarioConcept>,
    #[serde(default)]
    pub story_hooks: Vec<StoryHook>,
    #[serde(default)]
    pub mode: CampaignMode,
    #[serde(default = "default_act")]
    pub total_acts: u8,
    #[serde(default = "default_act")]
    pub current_act: u8,
    #[serde(default)]
    pub factions: Vec<FactionStanding>,
}

impl ScenarioGraph {
    pub fn validate(&self) -> Result<(), Vec<ScenarioError>> {
        let mut errors = Vec::new();

        let start_count = self.scenes.values().filter(|node| node.is_start).count();
        match start_count {
            0 => errors.push(ScenarioError::NoStart),
            1 => {}
            count => errors.push(ScenarioError::MultipleStarts { count }),
        }

        if !self.scenes.values().any(|node| node.is_finale) {
            errors.push(ScenarioError::NoFinale);
        }

        for (key, node) in &self.scenes {
            if key != &node.id {
                errors.push(ScenarioError::SceneKeyMismatch {
                    key: key.0.clone(),
                    id: node.id.0.clone(),
                });
            }
            for edge in &node.edges {
                if !self.scenes.contains_key(&edge.to) {
                    errors.push(ScenarioError::UnknownEdgeTarget {
                        from: node.id.0.clone(),
                        to: edge.to.0.clone(),
                    });
                }
            }
        }

        let mut reverse: BTreeMap<&SceneId, Vec<&SceneId>> = BTreeMap::new();
        for (source_id, node) in &self.scenes {
            for edge in &node.edges {
                if self.scenes.contains_key(&edge.to) {
                    reverse.entry(&edge.to).or_default().push(source_id);
                }
            }
        }

        let mut reached: BTreeSet<&SceneId> = BTreeSet::new();
        let mut stack: Vec<&SceneId> = Vec::new();
        for node in self.scenes.values() {
            if node.is_finale && reached.insert(&node.id) {
                stack.push(&node.id);
            }
        }
        while let Some(current) = stack.pop() {
            let preds: &[&SceneId] = reverse.get(current).map_or(&[], Vec::as_slice);
            for &pred in preds {
                if reached.insert(pred) {
                    stack.push(pred);
                }
            }
        }

        for node in self.scenes.values() {
            if !reached.contains(&node.id) {
                errors.push(ScenarioError::NoPathToFinale {
                    scene: node.id.0.clone(),
                });
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Strict validation for dynamically generated one-shot scenarios.
    #[allow(clippy::too_many_lines)]
    pub fn validate_generated(&self) -> Result<(), Vec<ScenarioError>> {
        let mut errors = match self.validate() {
            Ok(()) => Vec::new(),
            Err(errs) => errs,
        };
        if self.id.trim().is_empty() {
            errors.push(ScenarioError::EmptyId);
        }
        if self.version == 0 {
            errors.push(ScenarioError::InvalidVersion);
        }
        if self.title.trim().is_empty() {
            errors.push(ScenarioError::EmptyTitle);
        }
        if self.scenes.len() < 3 {
            errors.push(ScenarioError::TooFewScenes {
                count: self.scenes.len(),
            });
        }
        if self.front.name.trim().is_empty() || self.front.max < 2 {
            errors.push(ScenarioError::InvalidClock);
        }
        if self.front.escalation_steps.len() != usize::from(self.front.max) {
            errors.push(ScenarioError::ClockStepsMismatch);
        }
        if self.title.chars().count() > 80 {
            errors.push(ScenarioError::FieldTooLong {
                field: "title".into(),
            });
        }

        let mut vote_forks = 0_usize;
        for node in self.scenes.values() {
            let sid = &node.id.0;
            let valid_id = !sid.is_empty()
                && sid.len() <= 32
                && !sid.starts_with('-')
                && !sid.ends_with('-')
                && sid
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
            if !valid_id {
                errors.push(ScenarioError::InvalidSceneId { scene: sid.clone() });
            }
            if node.is_start && node.is_finale {
                errors.push(ScenarioError::StartIsFinale { scene: sid.clone() });
            }
            if node.title.chars().count() > 80 {
                errors.push(ScenarioError::FieldTooLong {
                    field: format!("{sid}.title"),
                });
            }
            if node.player_intro.trim().is_empty() {
                errors.push(ScenarioError::EmptyPlayerIntro { scene: sid.clone() });
            } else if node.player_intro.chars().count() > 800 {
                errors.push(ScenarioError::FieldTooLong {
                    field: format!("{sid}.player_intro"),
                });
            }
            if node.prompt_seed.trim().is_empty() {
                errors.push(ScenarioError::EmptyPromptSeed { scene: sid.clone() });
            } else if node.prompt_seed.chars().count() > 2000 {
                errors.push(ScenarioError::FieldTooLong {
                    field: format!("{sid}.prompt_seed"),
                });
            }
            if node.clues.len() > 8 || node.clues.iter().any(|c| c.chars().count() > 200) {
                errors.push(ScenarioError::FieldTooLong {
                    field: format!("{sid}.clues"),
                });
            }
            let vote_edges = node.edges.iter().filter(|e| e.requires_vote).count();
            if vote_edges > 0 && node.is_start {
                errors.push(ScenarioError::StartCannotBeVoteFork { scene: sid.clone() });
            }
            if vote_edges > 0 && vote_edges < node.edges.len() {
                errors.push(ScenarioError::MixedVoteEdges { scene: sid.clone() });
            } else if vote_edges > 0 {
                let unique_targets: BTreeSet<&str> =
                    node.edges.iter().map(|e| e.to.0.as_str()).collect();
                let unique_labels: BTreeSet<&str> =
                    node.edges.iter().map(|e| e.label.trim()).collect();
                if node.edges.len() < 2
                    || unique_targets.len() != node.edges.len()
                    || unique_labels.len() != node.edges.len()
                {
                    errors.push(ScenarioError::InvalidVoteFork { scene: sid.clone() });
                } else {
                    vote_forks += 1;
                }
            }
        }
        if vote_forks == 0 {
            errors.push(ScenarioError::MissingVoteFork);
        }

        // Verify all scenes are reachable forward from start.
        if let Some(start) = self.scenes.values().find(|n| n.is_start) {
            let mut visited: BTreeSet<&SceneId> = BTreeSet::new();
            let mut stack = vec![&start.id];
            visited.insert(&start.id);
            while let Some(cur) = stack.pop() {
                if let Some(node) = self.scenes.get(cur) {
                    for edge in &node.edges {
                        if self.scenes.contains_key(&edge.to) && visited.insert(&edge.to) {
                            stack.push(&edge.to);
                        }
                    }
                }
            }
            for node in self.scenes.values() {
                if !visited.contains(&node.id) {
                    errors.push(ScenarioError::UnreachableFromStart {
                        scene: node.id.0.clone(),
                    });
                }
            }
        }

        // Validate Chekhov's gun story hooks (if present).
        if self.story_hooks.len() > 6 {
            errors.push(ScenarioError::FieldTooLong {
                field: "story_hooks".into(),
            });
        }
        let mut seen_hooks: BTreeSet<&str> = BTreeSet::new();
        for hook in &self.story_hooks {
            let valid_id = !hook.id.is_empty()
                && hook.id.len() <= 32
                && !hook.id.starts_with('-')
                && !hook.id.ends_with('-')
                && hook
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
            if !valid_id {
                errors.push(ScenarioError::InvalidStoryHook {
                    hook: hook.id.clone(),
                    reason: "invalid slug id".into(),
                });
            } else if !seen_hooks.insert(hook.id.as_str()) {
                errors.push(ScenarioError::InvalidStoryHook {
                    hook: hook.id.clone(),
                    reason: "duplicate hook id".into(),
                });
            }
            if hook.title.trim().is_empty() || hook.payoff_effect.trim().is_empty() {
                errors.push(ScenarioError::InvalidStoryHook {
                    hook: hook.id.clone(),
                    reason: "title and payoff_effect must be non-empty".into(),
                });
            }
            if hook.payoff_scenes.is_empty() {
                errors.push(ScenarioError::InvalidStoryHook {
                    hook: hook.id.clone(),
                    reason: "payoff_scenes must not be empty".into(),
                });
            }
            if let Some(setup) = &hook.setup_scene {
                match self.scenes.get(setup) {
                    None => {
                        errors.push(ScenarioError::InvalidStoryHook {
                            hook: hook.id.clone(),
                            reason: format!("unknown setup_scene '{}'", setup.0),
                        });
                    }
                    Some(setup_node) if setup_node.edges.iter().any(|e| e.requires_vote) => {
                        errors.push(ScenarioError::InvalidStoryHook {
                            hook: hook.id.clone(),
                            reason: format!(
                                "setup_scene '{}' is a vote-only fork and has no Action window",
                                setup.0
                            ),
                        });
                    }
                    Some(_) => {}
                }
            }
            if let Some(arch) = &hook.pregen_archetype {
                let norm = arch.trim().to_ascii_lowercase();
                if !matches!(norm.as_str(), "fighter" | "rogue" | "cleric" | "wizard") {
                    errors.push(ScenarioError::InvalidStoryHook {
                        hook: hook.id.clone(),
                        reason: format!("unknown pregen_archetype '{arch}'"),
                    });
                }
            }
            for payoff in &hook.payoff_scenes {
                if !self.scenes.contains_key(payoff) {
                    errors.push(ScenarioError::InvalidStoryHook {
                        hook: hook.id.clone(),
                        reason: format!("unknown payoff_scene '{}'", payoff.0),
                    });
                } else if let Some(setup) = &hook.setup_scene
                    && self.scenes.contains_key(setup)
                    && !self.is_reachable(setup, payoff)
                {
                    errors.push(ScenarioError::InvalidStoryHook {
                        hook: hook.id.clone(),
                        reason: format!(
                            "payoff_scene '{}' is not reachable from setup_scene '{}'",
                            payoff.0, setup.0
                        ),
                    });
                }
            }
        }

        for pregen in &self.pregens {
            let norm = pregen.archetype.trim().to_ascii_lowercase();
            if !matches!(norm.as_str(), "fighter" | "rogue" | "cleric" | "wizard") {
                errors.push(ScenarioError::InvalidPregen {
                    reason: format!("unknown archetype '{}'", pregen.archetype),
                });
            }
            if pregen.name.trim().is_empty() {
                errors.push(ScenarioError::InvalidPregen {
                    reason: format!("empty name for archetype '{}'", pregen.archetype),
                });
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// True if `target` is reachable from `from` along directed scene edges (including `from == target`).
    #[must_use]
    pub fn is_reachable(&self, from: &SceneId, target: &SceneId) -> bool {
        if from == target {
            return true;
        }
        let mut visited: BTreeSet<&SceneId> = BTreeSet::new();
        let mut stack = vec![from];
        visited.insert(from);
        while let Some(cur) = stack.pop() {
            if let Some(node) = self.scenes.get(cur) {
                for edge in &node.edges {
                    if &edge.to == target {
                        return true;
                    }
                    if self.scenes.contains_key(&edge.to) && visited.insert(&edge.to) {
                        stack.push(&edge.to);
                    }
                }
            }
        }
        false
    }
}

/// Five-scene starter one-shot with guaranteed finale reachability and a front clock.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn starter_oneshot_ashen_dawn() -> ScenarioGraph {
    let tavern = SceneId("tavern".into());
    let west_arch = SceneId("west-arch".into());
    let ambush = SceneId("ambush".into());
    let negotiation = SceneId("negotiation".into());
    let finale = SceneId("finale".into());

    let mut scenes = BTreeMap::new();
    scenes.insert(
        tavern.clone(),
        SceneNode {
            id: tavern.clone(),
            title: "Таверна «Сломанное весло»: вход".into(),
            is_start: true,
            is_finale: false,
            required: true,
            player_intro: "Пропали ученики гильдии. У камина спорят о пропаже: расспросите собравшихся, чтобы узнать, где учеников видели в последний раз.\n\nЗа окнами портовой таверны шумит ливень.".into(),
            prompt_seed: "Ливень накрывает портовый квартал: герои заходят в таверну, где у камина обсуждают пропавших учеников гильдии.".into(),
            clues: vec![
                "У слуги татуировка ворона с седьмым пером".into(),
                "Заказчик платит золотом с печатью «Пепельного рассвета»".into(),
            ],
            edges: vec![SceneEdge {
                to: west_arch.clone(),
                label: "Выйти к западной арке".into(),
                requires_vote: false,
                hint: None,
            }],
            no_vote_world_event: Some("Пока герои спорят, трактирщик гасит свечи и закрывает зал.".into()),
            kind: SceneKind::Social,
            enemies: Vec::new(),
            act: 1,
            track: None,
        },
    );
    scenes.insert(
        west_arch.clone(),
        SceneNode {
            id: west_arch.clone(),
            title: "Западная арка: развилка".into(),
            is_start: false,
            is_finale: false,
            required: true,
            player_intro: "Под западной аркой развилка. Слева темный ход, справа мост.".into(),
            prompt_seed: "Западная арка уводит в два места: темный ход под стеной и мост к стражникам банды «Ржавых ключей».".into(),
            clues: vec![
                "У моста дежурит дозорный из банды «Ржавых ключей»".into(),
                "Из темного хода тянет сыростью и гарью".into(),
            ],
            edges: vec![
                SceneEdge {
                    to: ambush.clone(),
                    label: "Свернуть в темный ход".into(),
                    requires_vote: true,
                    hint: Some("Тянет сыростью и гарью, часовых не видно, но впереди темно.".into()),
                },
                SceneEdge {
                    to: negotiation.clone(),
                    label: "Выйти к дозорному у моста".into(),
                    requires_vote: true,
                    hint: Some("Можно договориться с дозорным «Ржавых ключей», риск привлечь внимание.".into()),
                },
            ],
            no_vote_world_event: Some("Пока группа медлит на развилке, патруль «Ржавых ключей» выходит первым.".into()),
            kind: SceneKind::Explore,
            enemies: Vec::new(),
            act: 1,
            track: None,
        },
    );
    scenes.insert(
        ambush.clone(),
        SceneNode {
            id: ambush.clone(),
            title: "Засада в нише".into(),
            is_start: false,
            is_finale: false,
            required: false,
            player_intro: "Ход под стеной сужается. Впереди в узкой нише вас поджидают бандиты с веревками и крючьями.".into(),
            prompt_seed: "В нише под стеной героев поджидают трое бандитов с веревками и крючьями."
                .into(),
            clues: vec![
                "У лидера на руке шрам в виде ключа".into(),
                "У одной из бандиток служебный жетон городской стражи".into(),
            ],
            edges: vec![SceneEdge {
                to: finale.clone(),
                label: "Пробиться к чердаку «Кривого ключа»".into(),
                requires_vote: false,
                hint: None,
            }],
            no_vote_world_event: Some("Бандиты переходят в атаку, если партия медлит.".into()),
            kind: SceneKind::Combat,
            enemies: vec![
                CombatEnemy {
                    id: "bandit-lead".into(),
                    name: "Атаман засады".into(),
                    hp_current: 15,
                    hp_max: 15,
                    ac: 13,
                    to_hit: 4,
                    damage_formula: "1d6+2".into(),
                    damage_type: "slashing".into(),
                    is_boss: false,
                    phase: 1,
                    max_phases: 1,
                    telegraphed_attack: None,
                    defeated: false,
                },
                CombatEnemy {
                    id: "bandit-lookout".into(),
                    name: "Дозорный с крюком".into(),
                    hp_current: 11,
                    hp_max: 11,
                    ac: 12,
                    to_hit: 3,
                    damage_formula: "1d6+1".into(),
                    damage_type: "piercing".into(),
                    is_boss: false,
                    phase: 1,
                    max_phases: 1,
                    telegraphed_attack: None,
                    defeated: false,
                },
            ],
            act: 1,
            track: None,
        },
    );
    scenes.insert(
        negotiation.clone(),
        SceneNode {
            id: negotiation.clone(),
            title: "Переговоры у моста".into(),
            is_start: false,
            is_finale: false,
            required: false,
            player_intro: "У моста вас встречает дозорный «Ржавых ключей». Он предлагает проводника к чердаку в обмен на услугу.".into(),
            prompt_seed: "Дозорный «Ржавых ключей» предлагает проводника к чердаку в обмен на услугу.".into(),
            clues: vec![
                "Проводник боится того, что происходит на чердаке".into(),
                "Его жетон совпадает с печатью городской стражи".into(),
            ],
            edges: vec![SceneEdge {
                to: finale.clone(),
                label: "Идти с проводником к чердаку".into(),
                requires_vote: false,
                hint: None,
            }],
            no_vote_world_event: Some("Проводник уходит, если решение затягивается.".into()),
            kind: SceneKind::Social,
            enemies: Vec::new(),
            act: 1,
            track: Some(SceneTrack {
                kind: SceneTrackKind::Resolve,
                label: "Доверие дозорного".into(),
                current: 1,
                max: 4,
                flashbacks_left: 0,
            }),
        },
    );
    scenes.insert(
        finale.clone(),
        SceneNode {
            id: finale,
            title: "Финал: чердак «Кривого ключа»".into(),
            is_start: false,
            is_finale: true,
            required: true,
            player_intro: "Вы поднимаетесь на чердак. Сквозь щели в крыше пробивается свет, в центре стоит алтарь «Пепельного рассвета», а в меловом круге заперты пропавшие ученики.".into(),
            prompt_seed: "На чердаке стоит алтарь «Пепельного рассвета», а пропавшие ученики заперты в меловом круге.".into(),
            clues: vec![
                "Печать на алтаре совпадает с татуировкой слуги".into(),
                "Из-за двери слышен скандированный гимн".into(),
            ],
            edges: vec![],
            no_vote_world_event: Some("Если партия медлит, культ завершает ритуал.".into()),
            kind: SceneKind::BossFinale,
            enemies: vec![CombatEnemy {
                id: "cult-warden".into(),
                name: "Хранитель алтаря".into(),
                hp_current: 32,
                hp_max: 32,
                ac: 14,
                to_hit: 5,
                damage_formula: "1d8+2".into(),
                damage_type: "necrotic".into(),
                is_boss: true,
                phase: 1,
                max_phases: 2,
                telegraphed_attack: None,
                defeated: false,
            }],
            act: 1,
            track: None,
        },
    );

    ScenarioGraph {
        id: "ashen-dawn".into(),
        version: 1,
        title: "Тень «Пепельного рассвета» (стартовый ваншот)".into(),
        max_windows: 12,
        front: FrontClock {
            name: "Часы ритуала".into(),
            current: 0,
            max: 4,
            escalation_steps: vec![
                "Банды открыто перекрывают западные переулки".into(),
                "Ночные патрули усиливают охрану у моста".into(),
                "На чердаке загораются сигнальные фонари ритуала".into(),
                "Культ «Пепельного рассвета» начинает финальную фазу".into(),
            ],
        },
        scenes,
        pregens: Vec::new(),
        concept: None,
        story_hooks: vec![
            StoryHook {
                id: "raven-seal".into(),
                kind: HookKind::CodeOrIntel,
                title: "Метка ворона и ритуальный шифр".into(),
                setup_scene: Some(SceneId("tavern".into())),
                pregen_archetype: None,
                setup_hint: "Осмотреть брошенную записку или примету курьера с татуировкой ворона в таверне.".into(),
                payoff_scenes: vec![SceneId("ambush".into()), SceneId("finale".into())],
                payoff_effect: "Позволяет выдать себя за посланника культа или ослабить печать алтаря (преимущество или -3 к DC).".into(),
                fallback_note: "Без шифра герои все равно прорываются силой или хитростью, но рискуют +1 к часам угрозы.".into(),
            },
            StoryHook {
                id: "watch-badge".into(),
                kind: HookKind::Item,
                title: "Старый жетон городской стражи".into(),
                setup_scene: Some(SceneId("tavern".into())),
                pregen_archetype: None,
                setup_hint: "Осмотреть забытый на стойке жетон или расспросить трактирщика о ночном патруле городской стражи.".into(),
                payoff_scenes: vec![SceneId("negotiation".into()), SceneId("finale".into())],
                payoff_effect: "Открывает быстрый проход через мост или дает рычаг давления на проводника и дозорных.".into(),
                fallback_note: "Без жетона приходится обходить патруль скрытно или договариваться ценой времени.".into(),
            },
        ],
        mode: CampaignMode::Oneshot,
        total_acts: 1,
        current_act: 1,
        factions: vec![
            FactionStanding {
                id: "city-watch".into(),
                name: "Городская стража".into(),
                score: 0,
            },
            FactionStanding {
                id: "rust-keys".into(),
                name: "Банда «Ржавые ключи»".into(),
                score: 0,
            },
        ],
    }
}

/// Formats a front clock name without duplicating a leading `«Часы»` word.
#[must_use]
pub fn format_clock_label(name: &str) -> String {
    let trimmed = name.trim();
    let lower = trimmed.to_lowercase();
    if let Some(rest) = lower.strip_prefix("часы")
        && rest.chars().next().is_none_or(|c| !c.is_alphanumeric())
    {
        return trimmed.to_owned();
    }
    format!("Часы «{trimmed}»")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, is_start: bool, is_finale: bool, edges: Vec<(&str, bool)>) -> SceneNode {
        SceneNode {
            id: SceneId(id.into()),
            title: id.to_string(),
            is_start,
            is_finale,
            required: true,
            player_intro: format!("intro {id}"),
            prompt_seed: format!("seed {id}"),
            clues: vec![],
            edges: edges
                .into_iter()
                .map(|(to, vote)| SceneEdge {
                    to: SceneId(to.into()),
                    label: "edge".into(),
                    requires_vote: vote,
                    hint: None,
                })
                .collect(),
            no_vote_world_event: None,
            kind: SceneKind::Explore,
            enemies: Vec::new(),
            act: 1,
            track: None,
        }
    }

    fn graph(scenes: Vec<SceneNode>) -> ScenarioGraph {
        ScenarioGraph {
            id: "test".into(),
            version: 1,
            title: "test".into(),
            max_windows: 4,
            front: FrontClock {
                name: "t".into(),
                current: 0,
                max: 3,
                escalation_steps: vec!["a".into(), "b".into(), "c".into()],
            },
            scenes: scenes
                .into_iter()
                .map(|node| (node.id.clone(), node))
                .collect(),
            pregens: Vec::new(),
            concept: None,
            story_hooks: Vec::new(),
            mode: CampaignMode::Oneshot,
            total_acts: 1,
            current_act: 1,
            factions: Vec::new(),
        }
    }

    #[test]
    fn starter_oneshot_is_valid() {
        let mut game = starter_oneshot_ashen_dawn();
        assert_eq!(game.scenes.len(), 5);
        assert!(game.validate().is_ok());
        assert_eq!(
            game.front.tick(),
            Some("Банды открыто перекрывают западные переулки")
        );
    }

    #[test]
    fn dead_end_and_broken_edge_are_rejected() {
        let dead_end = graph(vec![
            node(
                "start",
                true,
                false,
                vec![("middle", false), ("finale", false)],
            ),
            node("middle", false, false, vec![]),
            node("finale", false, true, vec![]),
        ]);
        assert_eq!(
            dead_end.validate().unwrap_err(),
            vec![ScenarioError::NoPathToFinale {
                scene: "middle".into()
            }]
        );

        let broken = graph(vec![
            node(
                "start",
                true,
                false,
                vec![("ghost", false), ("finale", false)],
            ),
            node("finale", false, true, vec![]),
        ]);
        assert!(
            broken
                .validate()
                .unwrap_err()
                .contains(&ScenarioError::UnknownEdgeTarget {
                    from: "start".into(),
                    to: "ghost".into(),
                })
        );
    }

    #[test]
    fn format_clock_label_avoids_duplicate_prefix() {
        assert_eq!(format_clock_label("Часы ритуала"), "Часы ритуала");
        assert_eq!(format_clock_label("часы тревоги"), "часы тревоги");
        assert_eq!(format_clock_label("Часы"), "Часы");
        assert_eq!(format_clock_label("  Обвал  "), "Часы «Обвал»");
    }
}
