//! Procedural scenario generation, pregen construction, and tool-schema validation.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use uuid::Uuid;

use crate::coordinator::{EngineError, TurnCoordinator};
use crate::dm_prompt::tool_message;
use crate::scenario_gen;
use dnd_ai::provider::{
    ChatMessage, CompletionRequest, LlmError, LlmStage, ToolChoice, ToolDefinition,
};
use dnd_domain::model::{
    Ability, CampaignId, CampaignTone, CharacterId, CharacterSheet, Item, ItemStatus, Skill, UserId,
};
use dnd_domain::scenario::{
    FrontClock, HookKind, ScenarioConcept, ScenarioGraph, ScenarioPregen, SceneEdge, SceneId,
    SceneNode, StoryHook,
};
use dnd_rules::pregens::{PregenArchetype, build_themed_pregen};

impl TurnCoordinator {
    pub async fn generate_scenario(
        &self,
        chat_id: i64,
        theme: Option<&str>,
    ) -> Result<ScenarioGraph, EngineError> {
        self.generate_scenario_with_tone(chat_id, theme, CampaignTone::Classic)
            .await
    }

    #[allow(clippy::too_many_lines)]
    pub async fn generate_scenario_with_tone(
        &self,
        chat_id: i64,
        theme: Option<&str>,
        tone: CampaignTone,
    ) -> Result<ScenarioGraph, EngineError> {
        let sanitized_theme = theme.map(sanitize_theme).filter(|t| !t.is_empty());
        let recent = self
            .storage
            .list_recent_chat_scenarios(chat_id, 6)
            .await
            .unwrap_or_default();
        let (selection, dark_twist_active) = {
            let mut rng = rand::rng();
            let selection =
                scenario_gen::draw_seed_selection(&recent, sanitized_theme.is_some(), &mut rng);
            (selection, scenario_gen::roll_dark_twist(tone, &mut rng))
        };
        let seed_tags = selection.seed_tags();

        // Stage 1: divergent premise pitching, then novelty-weighted selection in Rust.
        let builder_effort = self
            .builder_reasoning_effort
            .clone()
            .or_else(|| self.dm_reasoning_effort.clone());
        let pitch_messages = scenario_gen::build_pitch_messages(
            sanitized_theme.as_deref(),
            &selection,
            &recent,
            tone,
            dark_twist_active,
        );
        let chosen_premise = match self
            .llm
            .complete(CompletionRequest {
                model: self.builder_model.clone(),
                stage: LlmStage::ScenarioPitch,
                chat_id: Some(chat_id),
                messages: pitch_messages,
                tools: vec![scenario_gen::propose_premises_tool()],
                tool_choice: Some(ToolChoice::Function("propose_premises".into())),
                max_tokens: 4096,
                reasoning_effort: builder_effort.clone(),
            })
            .await
        {
            Ok(pitch_response) => pitch_response
                .tool_calls
                .iter()
                .find(|call| call.name == "propose_premises")
                .and_then(|call| scenario_gen::parse_premises(&call.arguments).ok())
                .and_then(|premises| {
                    let mut rng = rand::rng();
                    scenario_gen::select_novel_premise(&premises, &recent, &mut rng)
                }),
            Err(err @ LlmError::BillingExhausted(_)) => return Err(err.into()),
            Err(err) => {
                tracing::warn!(
                    chat_id,
                    error = %err,
                    "stage 1 premise pitch failed, falling back to direct create_scenario"
                );
                None
            }
        };

        // Stage 2: synthesize validated ScenarioGraph from the chosen premise (up to 3 attempts).
        let mut messages = scenario_gen::build_scenario_messages(
            chosen_premise.as_ref(),
            sanitized_theme.as_deref(),
            &selection,
            &recent,
            tone,
            dark_twist_active,
        );
        let mut last_reason = "сценарий не прошел проверку".to_owned();
        for attempt in 0..3 {
            let response = match self
                .llm
                .complete(CompletionRequest {
                    model: self.builder_model.clone(),
                    stage: LlmStage::ScenarioGraph,
                    chat_id: Some(chat_id),
                    messages: messages.clone(),
                    tools: vec![create_scenario_tool()],
                    tool_choice: Some(ToolChoice::Function("create_scenario".into())),
                    max_tokens: 8192,
                    reasoning_effort: builder_effort.clone(),
                })
                .await
            {
                Ok(r) => r,
                Err(LlmError::Truncated(reason)) if attempt < 2 => {
                    last_reason = format!("обрыв генерации ({reason})");
                    messages.push(ChatMessage {
                        role: "user".into(),
                        content: "Прошлый ответ оборвался. Сократи описания и верни валидный вызов create_scenario."
                            .into(),
                        tool_call_id: None,
                        tool_calls: Vec::new(),
                    });
                    continue;
                }
                Err(err) => return Err(err.into()),
            };
            let matched_call = response
                .tool_calls
                .iter()
                .find(|call| call.name == "create_scenario");
            let parsed = matched_call.map_or_else(
                || Err("модель не вызвала инструмент create_scenario".to_owned()),
                |call| {
                    let first =
                        parse_generated_scenario_with_twist(&call.arguments, dark_twist_active);
                    match first {
                        Err(ref reason)
                            if attempt == 2
                                && dark_twist_active
                                && (reason.starts_with("hidden_truth:")
                                    || reason.starts_with("catastrophe_outcome:")) =>
                        {
                            parse_generated_scenario_with_twist(&call.arguments, false)
                                .map(|r| (r, false))
                        }
                        other => other.map(|r| (r, dark_twist_active)),
                    }
                },
            );
            match parsed {
                Ok(((mut graph, hidden_truth, catastrophe_outcome), effective_twist)) => {
                    let mut concept = chosen_premise.map_or_else(
                        || ScenarioConcept {
                            atmosphere: selection
                                .atmosphere
                                .map(|(_, s)| s.to_owned())
                                .unwrap_or_default(),
                            antagonist: selection
                                .antagonist
                                .map(|(_, s)| s.to_owned())
                                .unwrap_or_default(),
                            seed_tags: seed_tags.clone(),
                            ..ScenarioConcept::default()
                        },
                        |premise| premise.into_concept(seed_tags.clone()),
                    );
                    concept.hidden_truth = hidden_truth;
                    concept.catastrophe_outcome = catastrophe_outcome;
                    concept.dark_twist_active = effective_twist;
                    // Spoiler safety: never log hidden_truth / catastrophe_outcome.
                    tracing::info!(
                        chat_id,
                        title = %graph.title,
                        scenes = graph.scenes.len(),
                        seed_tags = ?concept.seed_tags,
                        palette = ?concept.palette,
                        tone = tone.code(),
                        dark_twist_active = effective_twist,
                        "generated scenario"
                    );
                    graph.concept = Some(concept);
                    return Ok(graph);
                }
                Err(reason) => {
                    last_reason = reason;
                    if attempt < 2 {
                        if let Some(call) = matched_call {
                            messages.push(ChatMessage {
                                role: "assistant".into(),
                                content: response.text.clone().unwrap_or_default(),
                                tool_call_id: None,
                                tool_calls: vec![call.clone()],
                            });
                            messages.push(tool_message(
                                call,
                                &json!({ "error": last_reason, "instruction": "Исправь указанные ошибки графа и заново вызови create_scenario." }),
                            ));
                        } else {
                            messages.push(ChatMessage {
                                role: "user".into(),
                                content: format!(
                                    "Ошибка: {last_reason}. Вызови инструмент create_scenario с валидным графом."
                                ),
                                tool_call_id: None,
                                tool_calls: Vec::new(),
                            });
                        }
                    }
                }
            }
        }
        Err(EngineError::ScenarioGenerationFailed(last_reason))
    }

    pub(crate) async fn find_character(
        &self,
        campaign_id: &CampaignId,
        user: UserId,
    ) -> Result<CharacterSheet, EngineError> {
        self.storage
            .list_characters(campaign_id)
            .await?
            .into_iter()
            .find(|sheet| sheet.owner == user)
            .ok_or_else(|| {
                EngineError::InvalidToolArgs(format!("character for user {} not found", user.0))
            })
    }

    pub(crate) async fn find_character_id_or_fallback(
        &self,
        campaign_id: &CampaignId,
        user: UserId,
    ) -> Result<CharacterId, EngineError> {
        Ok(self
            .storage
            .list_characters(campaign_id)
            .await?
            .into_iter()
            .find(|sheet| sheet.owner == user)
            .map_or_else(|| CharacterId(format!("user-{}", user.0)), |s| s.id))
    }
}

/// Короткая публичная связь персонажа с открывающим крюком сцены (без секретов мастера).
fn hook_note_for(
    scenario: &ScenarioGraph,
    archetype: PregenArchetype,
    themed_pregen: Option<&ScenarioPregen>,
) -> Option<String> {
    let hook = scenario
        .story_hooks
        .iter()
        .find(|hook| {
            hook.pregen_archetype
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(archetype.id()))
        })
        .filter(|hook| !hook.setup_hint.trim().is_empty() || !hook.title.trim().is_empty());
    if let Some(hook) = hook {
        let title = truncate_chars(&sanitize_prompt_data(hook.title.trim()), 80);
        let setup = truncate_chars(&sanitize_prompt_data(hook.setup_hint.trim()), 120);
        let raw = if title.is_empty() {
            setup
        } else if setup.is_empty() {
            format!("Связано с «{title}».")
        } else {
            format!("Связано с «{title}». {setup}")
        };
        let note = crate::storyteller::normalize_ru_summary(&raw);
        return (!note.is_empty()).then(|| truncate_chars(&note, 160));
    }
    if let Some(pregen) = themed_pregen {
        let role = sanitize_prompt_data(pregen.role_label.trim());
        if !role.is_empty() {
            let note =
                crate::storyteller::normalize_ru_summary(&format!("Роль в истории, {role}."));
            return (!note.is_empty()).then(|| truncate_chars(&note, 160));
        }
    }
    if scenario.id == "ashen-dawn" {
        let tie = match archetype {
            PregenArchetype::Fighter => {
                "Взялся разыскать пропавших учеников гильдии ради долга перед ремесленниками."
            }
            PregenArchetype::Rogue => "Слышал в портовых закоулках, куда увели учеников гильдии.",
            PregenArchetype::Cleric => "Обещал семьям вернуть учеников гильдии невредимыми.",
            PregenArchetype::Wizard => "Ищет записи, которые унесли вместе с учениками гильдии.",
        };
        return Some(tie.to_owned());
    }
    None
}

pub(crate) fn build_pregen_for_scenario(
    scenario: &ScenarioGraph,
    archetype: PregenArchetype,
    id: CharacterId,
    campaign_id: CampaignId,
    owner: UserId,
    seed: u64,
) -> CharacterSheet {
    let themed = scenario
        .pregens
        .iter()
        .find(|p| p.archetype.eq_ignore_ascii_case(archetype.id()));
    let custom_name = themed.map(|p| p.name.as_str());
    let custom_gear: &[String] = themed.map_or(&[], |p| p.gear.as_slice());
    let mut sheet = build_themed_pregen(
        archetype,
        id,
        campaign_id,
        owner,
        custom_name,
        custom_gear,
        seed,
    );
    // Attach any pregen-bound story_hook directly to this hero's starting gear.
    for hook in scenario.story_hooks.iter().filter(|h| {
        h.pregen_archetype
            .as_deref()
            .is_some_and(|a| a.eq_ignore_ascii_case(archetype.id()))
    }) {
        let title_l = hook.title.to_lowercase();
        let target_idx = sheet.inventory.iter().position(|item| {
            let name_l = item.name.to_lowercase();
            !name_l.is_empty() && (title_l.contains(&name_l) || name_l.contains(&title_l))
        });
        if let Some(idx) = target_idx {
            let item = &mut sheet.inventory[idx];
            item.is_key = true;
            item.hook_id = Some(hook.id.clone());
            if item.notes.is_none() && !hook.setup_hint.is_empty() {
                item.notes = Some(hook.setup_hint.clone());
            }
        } else {
            // Do not hijack unrelated starting gear (e.g. a sword) when no item matches the hook title.
            sheet.inventory.push(Item {
                name: hook.title.clone(),
                quantity: 1,
                notes: (!hook.setup_hint.is_empty()).then(|| hook.setup_hint.clone()),
                is_key: true,
                hook_id: Some(hook.id.clone()),
                status: ItemStatus::Active,
            });
        }
    }
    let mut hook_note = hook_note_for(scenario, archetype, themed);
    if let Some(concept) = scenario.concept.as_ref()
        && let Some(note) = hook_note.as_deref()
        && secret_leaks_into_intro(
            [
                concept.hidden_truth.as_str(),
                concept.catastrophe_outcome.as_str(),
            ],
            [note],
        )
    {
        hook_note = None;
    }
    sheet.hook_note = hook_note;
    sheet
}

pub(crate) fn sanitize_prompt_data(raw: &str) -> String {
    raw.chars()
        .filter(|c| {
            !matches!(
                c,
                '\u{200B}'..='\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{FEFF}'
            )
        })
        .map(|c| match c {
            '\r' | '\n' | '\t' => ' ',
            '<' | '＜' | '‹' | '〈' | '[' => '(',
            '>' | '＞' | '›' | '〉' | ']' => ')',
            '|' => '/',
            other if other.is_control() => ' ',
            other => other,
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn sanitize_hero_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(40)
        .collect()
}

pub(crate) fn parse_scenario_pregens(raw: Option<&Value>) -> Vec<ScenarioPregen> {
    let Some(items) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items.iter().take(4) {
        let Some(arch) = item
            .get("archetype")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| matches!(s.as_str(), "fighter" | "rogue" | "cleric" | "wizard"))
        else {
            continue;
        };
        let Some(name) = item
            .get("name")
            .and_then(Value::as_str)
            .map(sanitize_hero_name)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let role_label = item
            .get("role_label")
            .and_then(Value::as_str)
            .map(sanitize_hero_name)
            .unwrap_or_default();
        let gear = item
            .get("gear")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| {
                        s.chars()
                            .map(|c| if c.is_control() { ' ' } else { c })
                            .collect::<String>()
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ")
                            .chars()
                            .take(50)
                            .collect::<String>()
                    })
                    .filter(|s| !s.is_empty())
                    .take(3)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if !out.iter().any(|p: &ScenarioPregen| p.archetype == arch) {
            out.push(ScenarioPregen {
                archetype: arch,
                name,
                role_label,
                gear,
            });
        }
    }
    out
}

pub(crate) fn normalize_scene_id(raw: &str) -> String {
    raw.trim().to_ascii_lowercase().replace('_', "-")
}

pub(crate) fn pregen_name_seed(campaign_id: &CampaignId, user: UserId) -> u64 {
    campaign_id
        .0
        .bytes()
        .fold(user.0.cast_unsigned(), |acc, b| {
            acc.wrapping_mul(31).wrapping_add(u64::from(b))
        })
}

pub(crate) fn sanitize_theme(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(200).collect()
}

pub(crate) fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out = String::with_capacity(keep + 3);
    out.extend(s.chars().take(keep));
    out.push_str("...");
    out
}

pub(crate) fn parse_ability(raw: &str) -> Option<Ability> {
    match raw.trim().to_lowercase().as_str() {
        "str" | "strength" | "сила" => Some(Ability::Str),
        "dex" | "dexterity" | "ловкость" => Some(Ability::Dex),
        "con" | "constitution" | "телосложение" => Some(Ability::Con),
        "int" | "intelligence" | "интеллект" => Some(Ability::Int),
        "wis" | "wisdom" | "мудрость" => Some(Ability::Wis),
        "cha" | "charisma" | "харизма" => Some(Ability::Cha),
        _ => None,
    }
}

pub(crate) fn parse_skill(raw: &str) -> Option<Skill> {
    match raw.trim().to_lowercase().replace(['-', ' '], "_").as_str() {
        "acrobatics" => Some(Skill::Acrobatics),
        "animal_handling" => Some(Skill::AnimalHandling),
        "arcana" => Some(Skill::Arcana),
        "athletics" => Some(Skill::Athletics),
        "deception" => Some(Skill::Deception),
        "history" => Some(Skill::History),
        "insight" => Some(Skill::Insight),
        "intimidation" => Some(Skill::Intimidation),
        "investigation" => Some(Skill::Investigation),
        "medicine" => Some(Skill::Medicine),
        "nature" => Some(Skill::Nature),
        "perception" => Some(Skill::Perception),
        "performance" => Some(Skill::Performance),
        "persuasion" => Some(Skill::Persuasion),
        "religion" => Some(Skill::Religion),
        "sleight_of_hand" => Some(Skill::SleightOfHand),
        "stealth" => Some(Skill::Stealth),
        "survival" => Some(Skill::Survival),
        _ => None,
    }
}

#[allow(clippy::too_many_lines)]
pub(crate) fn create_scenario_tool() -> ToolDefinition {
    ToolDefinition {
        name: "create_scenario".into(),
        description:
            "Создать ваншот: граф из 4–6 сцен с часами угрозы, уликами, развилкой и финалом.".into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "title": { "type": "string" },
                "hidden_truth": {
                    "type": "string",
                    "description": "Только для мастера: тайная правда за видимой угрозой. Никогда не раскрывай ее в player_intro."
                },
                "catastrophe_outcome": {
                    "type": "string",
                    "description": "Только для мастера: что ужасного случится, если герои наивно пощадят, спасут угрозу или доверятся ей."
                },
                "front_clock": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string" },
                        "max": { "type": "integer", "minimum": 3, "maximum": 5 },
                        "escalation_steps": {
                            "type": "array",
                            "items": { "type": "string" }
                        }
                    },
                    "required": ["name", "max", "escalation_steps"]
                },
                "scenes": {
                    "type": "array",
                    "minItems": 4,
                    "maxItems": 6,
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": { "type": "string" },
                            "title": { "type": "string" },
                            "is_start": { "type": "boolean" },
                            "is_finale": { "type": "boolean" },
                            "player_intro": { "type": "string" },
                            "prompt_seed": { "type": "string" },
                            "clues": {
                                "type": "array",
                                "items": { "type": "string" }
                            },
                            "edges": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "to": { "type": "string" },
                                        "label": { "type": "string" },
                                        "requires_vote": { "type": "boolean" },
                                        "hint": {
                                            "type": "string",
                                            "description": "Короткая публичная подсказка для игрока о видимом шансе, риске или цене маршрута (без спойлеров и секретов мастера)"
                                        }
                                    },
                                    "required": ["to", "label", "requires_vote"]
                                }
                            }
                        },
                        "required": [
                            "id",
                            "title",
                            "is_start",
                            "is_finale",
                            "player_intro",
                            "prompt_seed",
                            "clues",
                            "edges"
                        ]
                    }
                },
                "pregens": {
                    "type": "array",
                    "description": "4 тематических героя под сеттинг (fighter, rogue, cleric, wizard)",
                    "items": {
                        "type": "object",
                        "properties": {
                            "archetype": {
                                "type": "string",
                                "enum": ["fighter", "rogue", "cleric", "wizard"]
                            },
                            "name": { "type": "string" },
                            "role_label": { "type": "string" },
                            "gear": {
                                "type": "array",
                                "items": { "type": "string" }
                            }
                        },
                        "required": ["archetype", "name", "role_label", "gear"]
                    }
                },
                "story_hooks": {
                    "type": "array",
                    "description": "2-4 сюжетных ружья (находка/код/план/стартовый предмет -> где и как срабатывает)",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": { "type": "string" },
                            "kind": {
                                "type": "string",
                                "enum": ["item", "code_or_intel", "plan_or_map", "npc_debt", "secret"]
                            },
                            "title": { "type": "string" },
                            "setup_scene": { "type": ["string", "null"] },
                            "pregen_archetype": {
                                "type": ["string", "null"],
                                "enum": ["fighter", "rogue", "cleric", "wizard", null]
                            },
                            "setup_hint": { "type": "string" },
                            "payoff_scenes": {
                                "type": "array",
                                "items": { "type": "string" }
                            },
                            "payoff_effect": { "type": "string" },
                            "fallback_note": { "type": "string" }
                        },
                        "required": ["id", "kind", "title", "setup_hint", "payoff_scenes", "payoff_effect", "fallback_note"]
                    }
                }
            },
            "required": ["title", "front_clock", "scenes", "pregens", "story_hooks"]
        }),
    }
}

#[allow(dead_code)]
pub(crate) fn parse_generated_scenario(args: &Value) -> Result<ScenarioGraph, String> {
    parse_generated_scenario_with_twist(args, false).map(|(graph, _, _)| graph)
}

/// True when a DM-only secret (>= 12 chars, case-insensitive) appears verbatim in any intro.
pub(crate) fn secret_leaks_into_intro<'a>(
    secrets: [&str; 2],
    intros: impl IntoIterator<Item = &'a str>,
) -> bool {
    let needles: Vec<String> = secrets
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| s.chars().count() >= 12)
        .collect();
    intros.into_iter().any(|intro| {
        let intro = intro.to_lowercase();
        needles.iter().any(|n| intro.contains(n.as_str()))
    })
}

/// DM-only free text from the generator: sanitized, trimmed, capped to 500 chars.
fn parse_dm_only_text(raw: Option<&Value>) -> String {
    raw.and_then(Value::as_str)
        .map(|s| truncate_chars(&sanitize_prompt_data(s), 500))
        .unwrap_or_default()
}

/// Parses `create_scenario` args into a validated graph plus DM-only `hidden_truth` and
/// `catastrophe_outcome`. With `dark_twist_active` both strings must be non-empty.
#[allow(clippy::too_many_lines)]
pub(crate) fn parse_generated_scenario_with_twist(
    args: &Value,
    dark_twist_active: bool,
) -> Result<(ScenarioGraph, String, String), String> {
    let title = args
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("title: ожидается непустая строка")?;

    let front = args
        .get("front_clock")
        .ok_or("front_clock: ожидается объект")?;
    let clock_name = front
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("front_clock.name: ожидается непустая строка")?;
    let clock_max_raw = front
        .get("max")
        .and_then(Value::as_u64)
        .ok_or("front_clock.max: ожидается целое число 3..=5")?;
    if !(3..=5).contains(&clock_max_raw) {
        return Err(format!("front_clock.max: {clock_max_raw}, допустимо 3..=5"));
    }
    let clock_max = u8::try_from(clock_max_raw).unwrap_or(4);
    let escalation_steps = front
        .get("escalation_steps")
        .and_then(Value::as_array)
        .ok_or("front_clock.escalation_steps: ожидается массив строк")?
        .iter()
        .enumerate()
        .map(|(i, step)| {
            step.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| format!("front_clock.escalation_steps[{i}]: ожидается строка"))
        })
        .collect::<Result<Vec<_>, String>>()?;

    let scenes_raw = args
        .get("scenes")
        .and_then(Value::as_array)
        .ok_or("scenes: ожидается массив из 4–6 сцен")?;
    if !(4..=6).contains(&scenes_raw.len()) {
        return Err(format!(
            "scenes: {} сцен, допустимо 4..=6",
            scenes_raw.len()
        ));
    }

    let mut scenes: BTreeMap<SceneId, SceneNode> = BTreeMap::new();
    for (i, scene) in scenes_raw.iter().enumerate() {
        let loc = format!("scenes[{i}]");
        let id = scene
            .get("id")
            .and_then(Value::as_str)
            .map(normalize_scene_id)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("{loc}.id: ожидается непустая строка"))?;
        let scene_id = SceneId(id.clone());
        if scenes.contains_key(&scene_id) {
            return Err(format!("{loc}.id: дубликат «{id}»"));
        }
        let edges = match scene.get("edges") {
            None => Vec::new(),
            Some(raw) => raw
                .as_array()
                .ok_or_else(|| format!("{loc}.edges: ожидается массив"))?
                .iter()
                .enumerate()
                .map(|(j, edge)| {
                    let eloc = format!("{loc}.edges[{j}]");
                    Ok(SceneEdge {
                        to: SceneId(
                            edge.get("to")
                                .and_then(Value::as_str)
                                .map(normalize_scene_id)
                                .filter(|s| !s.is_empty())
                                .ok_or_else(|| format!("{eloc}.to: ожидается id сцены"))?,
                        ),
                        label: edge
                            .get("label")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| format!("{eloc}.label: ожидается строка"))?
                            .to_owned(),
                        requires_vote: edge
                            .get("requires_vote")
                            .and_then(Value::as_bool)
                            .ok_or_else(|| format!("{eloc}.requires_vote: ожидается bool"))?,
                        hint: edge
                            .get("hint")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|s| {
                                let cleaned = truncate_chars(&sanitize_prompt_data(s), 160);
                                crate::storyteller::normalize_ru_summary(&cleaned)
                            })
                            .filter(|s| !s.is_empty()),
                    })
                })
                .collect::<Result<Vec<_>, String>>()?,
        };
        let clues = match scene.get("clues") {
            None => Vec::new(),
            Some(raw) => raw
                .as_array()
                .ok_or_else(|| format!("{loc}.clues: ожидается массив"))?
                .iter()
                .enumerate()
                .map(|(k, clue)| {
                    clue.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .ok_or_else(|| format!("{loc}.clues[{k}]: ожидается строка"))
                })
                .collect::<Result<Vec<_>, String>>()?,
        };
        let is_start = scene
            .get("is_start")
            .and_then(Value::as_bool)
            .ok_or_else(|| format!("{loc}.is_start: ожидается bool"))?;
        let is_finale = scene
            .get("is_finale")
            .and_then(Value::as_bool)
            .ok_or_else(|| format!("{loc}.is_finale: ожидается bool"))?;
        let node = SceneNode {
            id: scene_id.clone(),
            title: scene
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("{loc}.title: ожидается строка"))?
                .to_owned(),
            is_start,
            is_finale,
            required: is_start || is_finale,
            player_intro: scene
                .get("player_intro")
                .and_then(Value::as_str)
                .map(str::trim)
                .ok_or_else(|| format!("{loc}.player_intro: ожидается строка"))?
                .to_owned(),
            prompt_seed: scene
                .get("prompt_seed")
                .and_then(Value::as_str)
                .map(str::trim)
                .ok_or_else(|| format!("{loc}.prompt_seed: ожидается строка"))?
                .to_owned(),
            clues,
            edges,
            no_vote_world_event: None,
            kind: dnd_domain::scenario::SceneKind::Explore,
            enemies: Vec::new(),
            act: 1,
            track: None,
        };
        scenes.insert(scene_id, node);
    }

    let pregens = parse_scenario_pregens(args.get("pregens"));
    let story_hooks = parse_story_hooks(args.get("story_hooks"));
    let graph = ScenarioGraph {
        id: format!("gen-{}", Uuid::new_v4().simple()),
        version: 1,
        title: title.to_owned(),
        max_windows: 12,
        front: FrontClock {
            name: clock_name.to_owned(),
            current: 0,
            max: clock_max,
            escalation_steps,
        },
        scenes,
        pregens,
        concept: None,
        story_hooks,
        mode: dnd_domain::model::CampaignMode::Oneshot,
        total_acts: 1,
        current_act: 1,
        factions: Vec::new(),
    };
    graph.validate_generated().map_err(|errors| {
        errors
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ")
    })?;
    let hidden_truth = parse_dm_only_text(args.get("hidden_truth"));
    let catastrophe_outcome = parse_dm_only_text(args.get("catastrophe_outcome"));
    if dark_twist_active {
        if hidden_truth.is_empty() {
            return Err(
                "hidden_truth: ожидается непустая строка (темный поворот активен)".to_owned(),
            );
        }
        if catastrophe_outcome.is_empty() {
            return Err(
                "catastrophe_outcome: ожидается непустая строка (темный поворот активен)"
                    .to_owned(),
            );
        }
    }
    if secret_leaks_into_intro(
        [&hidden_truth, &catastrophe_outcome],
        graph.scenes.values().map(|n| n.player_intro.as_str()),
    ) {
        return Err(
            "player_intro: содержит текст hidden_truth/catastrophe_outcome; убери спойлер из вступления сцены"
                .to_owned(),
        );
    }
    Ok((graph, hidden_truth, catastrophe_outcome))
}

pub(crate) fn parse_story_hooks(raw: Option<&Value>) -> Vec<StoryHook> {
    let Some(arr) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut hooks = Vec::new();
    for item in arr.iter().take(6) {
        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .map(normalize_scene_id)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(title) = item
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let kind = match item.get("kind").and_then(Value::as_str) {
            Some("code_or_intel") => HookKind::CodeOrIntel,
            Some("plan_or_map") => HookKind::PlanOrMap,
            Some("npc_debt") => HookKind::NpcDebt,
            Some("secret") => HookKind::Secret,
            _ => HookKind::Item,
        };
        let setup_scene = item
            .get("setup_scene")
            .and_then(Value::as_str)
            .map(normalize_scene_id)
            .filter(|s| !s.is_empty())
            .map(SceneId);
        let pregen_archetype = item
            .get("pregen_archetype")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| matches!(s.as_str(), "fighter" | "rogue" | "cleric" | "wizard"));
        let setup_hint = item
            .get("setup_hint")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_owned();
        let payoff_scenes: Vec<SceneId> = item
            .get("payoff_scenes")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(Value::as_str)
                    .map(normalize_scene_id)
                    .filter(|s| !s.is_empty())
                    .map(SceneId)
                    .collect()
            })
            .unwrap_or_default();
        let payoff_effect = item
            .get("payoff_effect")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_owned();
        let fallback_note = item
            .get("fallback_note")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_owned();
        hooks.push(StoryHook {
            id,
            kind,
            title: title.to_owned(),
            setup_scene,
            pregen_archetype,
            setup_hint,
            payoff_scenes,
            payoff_effect,
            fallback_note,
        });
    }
    hooks
}

#[cfg(test)]
mod v015_twist_tests {
    use super::secret_leaks_into_intro;

    #[test]
    fn detects_verbatim_secret_case_insensitively() {
        let secrets = ["Смотритель кормит маяк путниками", ""];
        assert!(secret_leaks_into_intro(
            secrets,
            ["Вы видите, что СМОТРИТЕЛЬ кормит маяк путниками, увы."]
        ));
    }

    #[test]
    fn ignores_short_or_absent_secrets() {
        assert!(!secret_leaks_into_intro(
            ["яд", "маяк гаснет"],
            ["яд в чашке, маяк гаснет"]
        ));
        assert!(!secret_leaks_into_intro(
            [
                "Смотритель кормит маяк путниками",
                "Берег погрузится во тьму"
            ],
            ["Туман у причала, скрипит старая баржа."]
        ));
    }
}
