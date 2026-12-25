//! v0.12.0 engine helpers and interactive coordinator methods:
//! O(1) campaign projection, combat & 2-phase boss resolution, class abilities,
//! party aid/revive, rest, leveling, scene tracks, factions, inspiration,
//! secrets, and multi-act adventure continuation.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use dnd_ai::provider::ToolDefinition;
use dnd_domain::dice::DiceExpression;
use dnd_domain::event::GameEvent;
use dnd_domain::model::{
    Ability, Campaign, CampaignId, CampaignMode, CampaignProjection, CampaignTone, CharacterSheet,
    Condition, PartySecret, TurnNumber, UserId,
};
use dnd_domain::scenario::{
    CombatEnemy, ScenarioGraph, SceneEdge, SceneId, SceneKind, SceneNode, SceneTrack,
    SceneTrackKind, TelegraphedAttack,
};
use dnd_domain::window::{ActionWindow, PlayerSlotState, WindowId, WindowPreset, WindowStatus};
use dnd_rules::bestiary::{boss_template_for_level, to_combat_enemy};
use dnd_rules::combat::{
    AbilityRecharge, apply_level_up, class_abilities_for, find_class_ability, resolve_enemy_attack,
    resolve_telegraphed_save,
};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::coordinator::{EngineError, OneshotMode, TurnCoordinator};

/// Public metadata stub for a personal DM secret delivered in a turn resolution.
///
/// Security invariant: NEVER carries the secret `body`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretStub {
    pub id: String,
    pub recipient_user_id: UserId,
    pub recipient_name: String,
    pub title: String,
}

/// Build initial [`CampaignProjection`] from a scenario graph and its starting scene.
#[must_use]
pub fn initial_projection(scenario: &ScenarioGraph, start_scene_id: &str) -> CampaignProjection {
    let start_node = scenario.scenes.get(&SceneId(start_scene_id.to_owned()));
    CampaignProjection {
        current_scene_id: start_scene_id.to_owned(),
        scene_window_streak: 0,
        current_act: scenario.current_act.max(1),
        front_clock_current: scenario.front.current,
        short_rests_taken: 0,
        long_rests_taken: 0,
        active_enemies: start_node.map_or_else(Vec::new, |n| n.enemies.clone()),
        active_track: start_node.and_then(|n| n.track.clone()),
        factions: scenario.factions.clone(),
        aided_users: BTreeMap::new(),
        pending_level_ups: Vec::new(),
        recent_narrations: Vec::new(),
        complications_pending: 0,
    }
}

/// Load the scene's enemies and specialized track into `projection` when moving to a new scene.
pub fn sync_projection_for_scene(
    projection: &mut CampaignProjection,
    scenario: &ScenarioGraph,
    next_scene_id: &str,
) {
    if projection.current_scene_id == next_scene_id {
        return;
    }
    next_scene_id.clone_into(&mut projection.current_scene_id);
    projection.scene_window_streak = 0;
    if let Some(node) = scenario.scenes.get(&SceneId(next_scene_id.to_owned())) {
        projection.active_enemies.clone_from(&node.enemies);
        projection.active_track.clone_from(&node.track);
    } else {
        projection.active_enemies.clear();
        projection.active_track = None;
    }
}

/// Record a compact narration snippet in `projection.recent_narrations` (capped to last 6).
pub fn push_recent_narration(projection: &mut CampaignProjection, text: &str) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    let snippet: String = trimmed.chars().take(240).collect();
    projection.recent_narrations.push(snippet);
    if projection.recent_narrations.len() > 6 {
        let excess = projection.recent_narrations.len() - 6;
        projection.recent_narrations.drain(0..excess);
    }
}

/// Format active enemies, scene track, factions, spell slots, inspiration, and complications for the DM prompt.
#[must_use]
pub fn format_projection_for_dm(
    projection: &CampaignProjection,
    heroes: &[CharacterSheet],
) -> String {
    let mut out = String::new();
    let living: Vec<&CombatEnemy> = projection
        .active_enemies
        .iter()
        .filter(|e| e.is_alive())
        .collect();
    if !living.is_empty() {
        out.push_str("Активные противники (используй damage_enemy, enemy_attack, telegraph_boss_attack, resolve_telegraphed_attack):\n");
        for e in living {
            let boss_tag = if e.is_boss {
                format!(" [БОСС, фаза {}/{}]", e.phase, e.max_phases)
            } else {
                String::new()
            };
            let _ = writeln!(
                out,
                "- id={}: {} — HP {}/{}, AC {}, атака {:+}, урон {}{}",
                e.id, e.name, e.hp_current, e.hp_max, e.ac, e.to_hit, e.damage_formula, boss_tag
            );
            if let Some(tel) = &e.telegraphed_attack {
                let _ = writeln!(
                    out,
                    "  Заготовленная атака: «{}» ({}, DC {} {:?}): {}",
                    tel.name, tel.damage_formula, tel.save_dc, tel.save_ability, tel.description
                );
            }
        }
        out.push('\n');
    }
    if let Some(track) = &projection.active_track {
        let _ = writeln!(
            out,
            "Шкала сцены [{}]: «{}» {}/{}{}",
            track.kind.label_ru(),
            track.label,
            track.current,
            track.max,
            if track.flashbacks_left > 0 {
                format!(" (флешбеков осталось: {})", track.flashbacks_left)
            } else {
                String::new()
            }
        );
        out.push('\n');
    }
    if !projection.factions.is_empty() {
        out.push_str("Отношения с фракциями (шкала -3..+3):\n");
        for f in &projection.factions {
            let _ = writeln!(out, "- id={}: {} ({:+})", f.id, f.name, f.score);
        }
        out.push('\n');
    }
    let extras: Vec<String> = heroes
        .iter()
        .filter_map(|h| {
            let mut parts = Vec::new();
            if h.level > 1 {
                parts.push(format!("ур. {}", h.level));
            }
            if h.inspiration {
                parts.push("вдохновение".to_owned());
            }
            if let Some(t) = h.spell_slots.iter().find(|s| s.total > 0) {
                parts.push(format!(
                    "ячейки {}/{}",
                    t.total.saturating_sub(t.used),
                    t.total
                ));
            }
            if parts.is_empty() {
                None
            } else {
                Some(format!("{} [{}]", h.name, parts.join(", ")))
            }
        })
        .collect();
    if !extras.is_empty() {
        let _ = writeln!(out, "Ресурсы героев: {}\n", extras.join("; "));
    }
    if projection.complications_pending > 0 {
        let _ = writeln!(
            out,
            "Накоплено осложнений от выпавшей 1: {}. Обязательно добавь острое осложнение в этом ходу.\n",
            projection.complications_pending
        );
    }
    out
}

/// Effective maximum uses of a class ability including level-up perk bonuses.
#[must_use]
pub fn effective_max_uses(sheet: &CharacterSheet, def: &dnd_rules::combat::ClassAbilityDef) -> u8 {
    if def.max_uses == 0 {
        return 0;
    }
    let extra = u8::from(
        (def.id == "action_surge" && sheet.perks.iter().any(|p| p == "fighter_champion"))
            || (def.id == "sneak_strike" && sheet.perks.iter().any(|p| p == "rogue_shadow"))
            || (def.id == "bless_ally" && sheet.perks.iter().any(|p| p == "cleric_radiance")),
    );
    def.max_uses.saturating_add(extra)
}

/// Apply damage to `enemy`, auto-triggering Boss Phase 2 at `<= 50%` HP.
pub fn apply_damage_to_enemy(
    enemy: &mut CombatEnemy,
    damage: i32,
    campaign_id: &CampaignId,
) -> (Vec<String>, Vec<GameEvent>) {
    if enemy.defeated || damage <= 0 {
        return (Vec::new(), Vec::new());
    }
    let clamped = damage.clamp(1, 100);
    enemy.hp_current = (enemy.hp_current - clamped).max(0);
    let mut notes = Vec::new();
    let mut events = Vec::new();
    if enemy.hp_current <= 0 {
        enemy.defeated = true;
        enemy.telegraphed_attack = None;
        notes.push(format!(
            "{}: получает {} урона и повержен!",
            enemy.name, clamped
        ));
    } else {
        notes.push(format!(
            "{}: получает {} урона (HP {}/{})",
            enemy.name, clamped, enemy.hp_current, enemy.hp_max
        ));
    }
    events.push(GameEvent::EnemyDamaged {
        campaign_id: campaign_id.clone(),
        enemy_id: enemy.id.clone(),
        enemy_name: enemy.name.clone(),
        damage: clamped,
        remaining_hp: enemy.hp_current,
        defeated: enemy.defeated,
    });
    if enemy.is_boss
        && enemy.phase == 1
        && enemy.max_phases >= 2
        && enemy.hp_current > 0
        && enemy.hp_current <= i32::from(enemy.hp_max) / 2
    {
        enemy.phase = 2;
        if enemy.telegraphed_attack.is_none() {
            enemy.telegraphed_attack = Some(TelegraphedAttack {
                name: "Яростный натиск".to_owned(),
                damage_formula: "2d6".to_owned(),
                save_ability: Ability::Dex,
                save_dc: 13,
                description: "Босс замахивается для сокрушительного удара по всем рядом."
                    .to_owned(),
            });
        }
        let (tel_name, tel_dc) = enemy.telegraphed_attack.as_ref().map_or_else(
            || ("Яростный натиск".to_owned(), 13_u8),
            |t| (t.name.clone(), t.save_dc),
        );
        notes.push(format!(
            "{} переходит во ФАЗУ 2! Готовит атаку «{}» (уклонение DC {}).",
            enemy.name, tel_name, tel_dc
        ));
        events.push(GameEvent::BossPhaseChanged {
            campaign_id: campaign_id.clone(),
            enemy_id: enemy.id.clone(),
            enemy_name: enemy.name.clone(),
            phase: 2,
            telegraphed_attack: Some(tel_name),
        });
    }
    (notes, events)
}

/// Apply damage to a hero absorbing `temp_hp` first and setting `Unconscious` at `0 HP`.
pub fn apply_damage_to_hero(sheet: &mut CharacterSheet, raw_damage: i32) -> (i32, i32, bool) {
    let mut rem = raw_damage.max(0);
    let temp_before = i32::from(sheet.temp_hp);
    let temp_used = rem.min(temp_before);
    sheet.temp_hp = u16::try_from((temp_before - temp_used).max(0)).unwrap_or(0);
    rem -= temp_used;
    let old_hp = sheet.hp_current;
    sheet.hp_current = (sheet.hp_current - rem).max(0);
    let hp_delta = sheet.hp_current - old_hp;
    let went_down = old_hp > 0 && sheet.hp_current <= 0;
    if sheet.hp_current <= 0 && !sheet.conditions.contains(&Condition::Unconscious) {
        sheet.conditions.push(Condition::Unconscious);
    }
    (hp_delta, -temp_used, went_down)
}

/// Execute a deterministic enemy attack roll against `target.ac`.
pub fn apply_enemy_attack_to_hero<R: Rng + ?Sized>(
    enemy: &CombatEnemy,
    target: &mut CharacterSheet,
    campaign_id: &CampaignId,
    rng: &mut R,
) -> (String, Vec<GameEvent>) {
    apply_enemy_attack_to_hero_with_floor(enemy, target, campaign_id, rng, false)
}

/// Execute a deterministic enemy attack roll against `target.ac`, optionally preventing
/// a full-HP hero (`hp_max > 1`) from dropping straight to `0 HP` in a single hit.
pub fn apply_enemy_attack_to_hero_with_floor<R: Rng + ?Sized>(
    enemy: &CombatEnemy,
    target: &mut CharacterSheet,
    campaign_id: &CampaignId,
    rng: &mut R,
    prevent_full_hp_oneshot: bool,
) -> (String, Vec<GameEvent>) {
    let out = resolve_enemy_attack(enemy, target, rng);
    let mut events = vec![GameEvent::EnemyAttacked {
        campaign_id: campaign_id.clone(),
        enemy_id: enemy.id.clone(),
        enemy_name: enemy.name.clone(),
        target_user_id: target.owner,
        hit: out.hit,
        critical: out.critical,
        total: out.total,
        target_ac: out.target_ac,
        damage: out.damage,
    }];
    let was_full_hp = target.hp_max > 1 && target.hp_current >= i32::from(target.hp_max);
    let temp_before = i32::from(target.temp_hp);
    let old_hp = target.hp_current;
    let floored = out.hit && prevent_full_hp_oneshot && was_full_hp;
    let applied_damage = if floored {
        out.damage.min(temp_before + old_hp - 1)
    } else {
        out.damage
    };
    let floor_kicked_in = floored && out.damage >= temp_before + old_hp;
    let mut line = if out.hit {
        let (hp_delta, temp_delta, raw_went_down) = apply_damage_to_hero(target, applied_damage);
        let went_down = raw_went_down && !floored;
        events.push(GameEvent::HpChanged {
            campaign_id: campaign_id.clone(),
            character: target.id.clone(),
            delta: hp_delta,
            temp_hp_delta: temp_delta,
            new_current: target.hp_current,
        });
        if went_down {
            events.push(GameEvent::ConditionApplied {
                campaign_id: campaign_id.clone(),
                character: target.id.clone(),
                condition: Condition::Unconscious,
                duration_rounds: None,
            });
        }
        let crit = if out.critical { " КРИТ!" } else { "" };
        let down = if went_down {
            " (без сознания!)"
        } else {
            ""
        };
        format!(
            "{} атакует {} (AC {}): d20({}){:+} = {} -> ПОПАДАНИЕ{} на {} урона (HP {}/{}){}",
            enemy.name,
            target.name,
            out.target_ac,
            out.d20_roll,
            enemy.to_hit,
            out.total,
            crit,
            applied_damage,
            target.hp_current,
            target.hp_max,
            down
        )
    } else {
        let fumble = if out.fumble { " (промах 1!)" } else { "" };
        format!(
            "{} атакует {} (AC {}): d20({}){:+} = {} -> МИМО{}",
            enemy.name, target.name, out.target_ac, out.d20_roll, enemy.to_hit, out.total, fumble
        )
    };
    if floor_kicked_in {
        line.push_str(" (устоял на 1 HP!)");
    }
    (line, events)
}

/// Resolve a boss's telegraphed attack across all conscious heroes.
pub fn apply_telegraphed_to_heroes<R: Rng + ?Sized>(
    enemy: &mut CombatEnemy,
    heroes: &mut [&mut CharacterSheet],
    campaign_id: &CampaignId,
    rng: &mut R,
) -> Option<(Vec<String>, Vec<GameEvent>)> {
    let atk = enemy.telegraphed_attack.take()?;
    let mut notes = vec![format!(
        "{} обрушивает «{}» (DC {} {:?})!",
        enemy.name, atk.name, atk.save_dc, atk.save_ability
    )];
    let mut events = Vec::new();
    for sheet in heroes.iter_mut() {
        if sheet.hp_current <= 0 {
            continue;
        }
        let res = resolve_telegraphed_save(&atk, sheet, rng);
        let (hp_delta, temp_delta, went_down) = apply_damage_to_hero(sheet, res.damage);
        if hp_delta != 0 || temp_delta != 0 {
            events.push(GameEvent::HpChanged {
                campaign_id: campaign_id.clone(),
                character: sheet.id.clone(),
                delta: hp_delta,
                temp_hp_delta: temp_delta,
                new_current: sheet.hp_current,
            });
        }
        if went_down {
            events.push(GameEvent::ConditionApplied {
                campaign_id: campaign_id.clone(),
                character: sheet.id.clone(),
                condition: Condition::Unconscious,
                duration_rounds: None,
            });
        }
        let status = if res.saved {
            "успех"
        } else {
            "провал"
        };
        let down = if went_down { " (0 HP!)" } else { "" };
        notes.push(format!(
            "{}: спасбросок {} ({}) -> {} урона (HP {}/{}){}",
            sheet.name, res.total, status, res.damage, sheet.hp_current, sheet.hp_max, down
        ));
    }
    Some((notes, events))
}

/// Build deterministic continuation scenes for Act 2 or Act 3 so multi-act adventures never wedge.
#[allow(clippy::too_many_lines)]
pub fn append_fallback_next_act(
    scenario: &mut ScenarioGraph,
    next_act: u8,
    from_finale_id: &str,
    party_level: u8,
) -> SceneId {
    let entry_id = SceneId(format!("act{next_act}-entry"));
    let branch_a = SceneId(format!("act{next_act}-heist"));
    let branch_b = SceneId(format!("act{next_act}-chase"));
    let finale_id = SceneId(format!("act{next_act}-finale"));

    if let Some(old_finale) = scenario.scenes.get_mut(&SceneId(from_finale_id.to_owned())) {
        old_finale.is_finale = false;
        old_finale.edges = vec![SceneEdge {
            to: entry_id.clone(),
            label: format!("Перейти к акту {next_act}"),
            requires_vote: false,
            hint: None,
        }];
    }

    let boss = to_combat_enemy(
        &boss_template_for_level(party_level.max(next_act)),
        format!("boss-act{next_act}"),
        true,
    );

    scenario.scenes.insert(
        entry_id.clone(),
        SceneNode {
            id: entry_id.clone(),
            title: format!("Акт {next_act}: новая глава"),
            is_start: false,
            is_finale: false,
            required: true,
            player_intro: format!(
                "Занавес акта {next_act} поднимается. Последствия прошлых решений открывают два новых пути."
            ),
            prompt_seed: "Развейте последствия предыдущего акта и подведите героев к развилке: тихое проникновение или погоня за курьером.".to_owned(),
            clues: vec!["Следы ведут к главному узлу заговора.".to_owned()],
            edges: vec![
                SceneEdge {
                    to: branch_a.clone(),
                    label: "Проникнуть тайно".into(),
                    requires_vote: true,
                    hint: None,
                },
                SceneEdge {
                    to: branch_b.clone(),
                    label: "Броситься в погоню".into(),
                    requires_vote: true,
                    hint: None,
                },
            ],
            no_vote_world_event: None,
            kind: SceneKind::Explore,
            enemies: Vec::new(),
            act: next_act,
            track: None,
        },
    );
    scenario.scenes.insert(
        branch_a.clone(),
        SceneNode {
            id: branch_a,
            title: format!("Акт {next_act}: вылазка в тени"),
            is_start: false,
            is_finale: false,
            required: false,
            player_intro: "Вокруг полумрак, патрули сменяются по расписанию.".to_owned(),
            prompt_seed: "Сцена ограбления/проникновения. Используйте advance_scene_track для тревоги и use_heist_flashback для хитростей.".to_owned(),
            clues: vec!["У охраны есть запасной ключ.".to_owned()],
            edges: vec![SceneEdge {
                to: finale_id.clone(),
                label: "Выйти к логову врага".into(),
                requires_vote: false,
                hint: None,
            }],
            no_vote_world_event: None,
            kind: SceneKind::Heist,
            enemies: Vec::new(),
            act: next_act,
            track: Some(SceneTrack {
                kind: SceneTrackKind::Alert,
                label: "Тревога".into(),
                current: 0,
                max: 4,
                flashbacks_left: 2,
            }),
        },
    );
    scenario.scenes.insert(
        branch_b.clone(),
        SceneNode {
            id: branch_b,
            title: format!("Акт {next_act}: погоня"),
            is_start: false,
            is_finale: false,
            required: false,
            player_intro: "Впереди мелькает плащ беглеца, дорога петляет.".to_owned(),
            prompt_seed: "Сцена погони. Отслеживайте дистанцию через advance_scene_track."
                .to_owned(),
            clues: vec!["Короткий путь проходит через крыши.".to_owned()],
            edges: vec![SceneEdge {
                to: finale_id.clone(),
                label: "Загнать беглеца к финалу".into(),
                requires_vote: false,
                hint: None,
            }],
            no_vote_world_event: None,
            kind: SceneKind::Chase,
            enemies: Vec::new(),
            act: next_act,
            track: Some(SceneTrack {
                kind: SceneTrackKind::Distance,
                label: "Дистанция до цели".into(),
                current: 2,
                max: 4,
                flashbacks_left: 0,
            }),
        },
    );
    scenario.scenes.insert(
        finale_id.clone(),
        SceneNode {
            id: finale_id,
            title: format!("Акт {next_act}: финальная схватка"),
            is_start: false,
            is_finale: true,
            required: true,
            player_intro: "Впереди главный противник этой главы и последняя черта.".to_owned(),
            prompt_seed: "Финальный бой акта с двухфазным боссом.".to_owned(),
            clues: vec!["На арене можно использовать окружение.".to_owned()],
            edges: Vec::new(),
            no_vote_world_event: None,
            kind: SceneKind::BossFinale,
            enemies: vec![boss],
            act: next_act,
            track: None,
        },
    );

    scenario.current_act = next_act;
    scenario.front.current = scenario.front.current.saturating_sub(1);
    entry_id
}

/// Additional DM tool definitions for v0.12 combat, boss phases, tracks, factions, spells, and secrets.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn v012_dm_tools() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "damage_enemy".into(),
            description: "Нанести урон активному противнику по его enemy_id (босс автоматически переходит во 2-ю фазу при <=50% HP).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "enemy_id": { "type": "string" },
                    "damage": { "type": "integer" },
                    "reason": { "type": "string" }
                },
                "required": ["enemy_id", "damage"]
            }),
        },
        ToolDefinition {
            name: "enemy_attack".into(),
            description: "Детерминированная атака противника по AC героя (1d20 + бонус против AC, с критом на 20 и промахом на 1).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "enemy_id": { "type": "string" },
                    "target_user_id": { "type": "integer" }
                },
                "required": ["enemy_id", "target_user_id"]
            }),
        },
        ToolDefinition {
            name: "telegraph_boss_attack".into(),
            description: "Объявить заранее тяжелую атаку босса, от которой герои смогут уклониться в следующем ходу.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "enemy_id": { "type": "string" },
                    "name": { "type": "string" },
                    "damage_formula": { "type": "string" },
                    "save_ability": { "type": "string", "enum": ["str", "dex", "con", "int", "wis", "cha"] },
                    "save_dc": { "type": "integer" },
                    "description": { "type": "string" }
                },
                "required": ["enemy_id", "name", "damage_formula", "save_ability", "save_dc", "description"]
            }),
        },
        ToolDefinition {
            name: "resolve_telegraphed_attack".into(),
            description: "Разрешить ранее объявленную тяжелую атаку босса со спасбросками всех героев.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "enemy_id": { "type": "string" }
                },
                "required": ["enemy_id"]
            }),
        },
        ToolDefinition {
            name: "spend_spell_slot".into(),
            description: "Списать ячейку заклинания персонажа.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "user_id": { "type": "integer" },
                    "slot_level": { "type": "integer" }
                },
                "required": ["user_id", "slot_level"]
            }),
        },
        ToolDefinition {
            name: "advance_scene_track".into(),
            description: "Изменить шкалу текущей сцены (Решимость, Дистанция или Тревога).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "delta": { "type": "integer" },
                    "reason": { "type": "string" }
                },
                "required": ["delta", "reason"]
            }),
        },
        ToolDefinition {
            name: "use_heist_flashback".into(),
            description: "Потратить один флешбек в сцене ограбления/проникновения на хитрую заготовку игрока.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "description": { "type": "string" }
                },
                "required": ["description"]
            }),
        },
        ToolDefinition {
            name: "adjust_faction".into(),
            description: "Изменить отношение фракции (-3..+3).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "faction_id": { "type": "string" },
                    "delta": { "type": "integer" },
                    "reason": { "type": "string" }
                },
                "required": ["faction_id", "delta", "reason"]
            }),
        },
        ToolDefinition {
            name: "send_secret".into(),
            description: "Передать личную тайну или наблюдение конкретному герою. title виден ВСЕМ игрокам как тизер (до 48 символов, НЕ раскрывай суть тайны в title!). НЕ пиши body в общий ответ!".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "recipient_user_id": { "type": "integer" },
                    "title": { "type": "string" },
                    "body": { "type": "string" }
                },
                "required": ["recipient_user_id", "title", "body"]
            }),
        },
    ]
}

impl TurnCoordinator {
    /// Load persisted [`CampaignProjection`] or synthesize a fresh one ONLY when no row exists.
    ///
    /// Propagates real storage/decode errors so a transient failure never silently resets boss HP,
    /// front clock, pending level-ups, or factions.
    pub async fn load_or_init_projection(
        &self,
        campaign_id: &CampaignId,
        scenario: &ScenarioGraph,
        scene_id: &str,
    ) -> Result<CampaignProjection, EngineError> {
        match self.storage.get_campaign_projection(campaign_id).await? {
            Some(proj) => Ok(proj),
            None => Ok(initial_projection(scenario, scene_id)),
        }
    }

    /// Start an adventure with an explicit [`CampaignMode`] (`Oneshot`, `Evening`, `Saga`).
    #[allow(clippy::too_many_arguments)]
    pub async fn start_oneshot_with_length(
        &self,
        chat_id: i64,
        thread_id: Option<i32>,
        owner: UserId,
        preset: WindowPreset,
        mode: OneshotMode<'_>,
        campaign_mode: CampaignMode,
        now_ms: u64,
    ) -> Result<(Campaign, ActionWindow), EngineError> {
        self.start_oneshot_with_length_and_tone(
            chat_id,
            thread_id,
            owner,
            preset,
            mode,
            campaign_mode,
            CampaignTone::Classic,
            now_ms,
        )
        .await
    }

    /// Start an adventure with an explicit [`CampaignMode`] and [`CampaignTone`].
    #[allow(clippy::too_many_arguments)]
    pub async fn start_oneshot_with_length_and_tone(
        &self,
        chat_id: i64,
        thread_id: Option<i32>,
        owner: UserId,
        preset: WindowPreset,
        mode: OneshotMode<'_>,
        campaign_mode: CampaignMode,
        tone: CampaignTone,
        now_ms: u64,
    ) -> Result<(Campaign, ActionWindow), EngineError> {
        let (mut campaign, window) = self
            .start_oneshot_with_mode_and_tone(chat_id, thread_id, owner, preset, mode, tone, now_ms)
            .await?;
        if campaign_mode != CampaignMode::Oneshot {
            campaign.settings.campaign_mode = campaign_mode;
            campaign = self.storage.upsert_campaign(&campaign).await?;
            let mut scenario = self.scenario_for_campaign(&campaign.id).await?;
            scenario.mode = campaign_mode;
            scenario.total_acts = campaign_mode.total_acts();
            scenario.current_act = 1;
            scenario.max_windows = campaign_mode.default_max_windows();
            self.storage
                .save_campaign_scenario(&campaign.id, &scenario)
                .await?;
            let proj = initial_projection(&scenario, &window.scene_id);
            self.storage
                .upsert_campaign_projection(&campaign.id, &proj, now_ms)
                .await?;
        }
        Ok((campaign, window))
    }

    async fn ensure_window_not_closing(&self, campaign_id: &CampaignId) -> Result<(), EngineError> {
        if self
            .storage
            .get_open_window(campaign_id)
            .await?
            .is_some_and(|w| w.status == WindowStatus::Closing)
        {
            return Err(EngineError::OneshotResolving);
        }
        Ok(())
    }

    /// Activate a hero's class signature ability (`second_wind`, `action_surge`, `sneak_strike`,
    /// `cunning_evade`, `healing_word`, `bless_ally`, `magic_missile`, `arcane_shield`).
    #[allow(clippy::too_many_lines)]
    pub async fn use_class_ability(
        &self,
        campaign_id: &CampaignId,
        user: UserId,
        ability_id: &str,
        target_user: Option<UserId>,
        now_ms: u64,
    ) -> Result<String, EngineError> {
        self.ensure_window_not_closing(campaign_id).await?;
        let def = find_class_ability(ability_id)
            .ok_or_else(|| EngineError::InvalidToolArgs("неизвестная способность".into()))?;
        let mut sheets = self.storage.list_characters(campaign_id).await?;
        let Some(actor_idx) = sheets.iter().position(|s| s.owner == user) else {
            return Err(EngineError::NotMember);
        };
        let actor_arch = sheets[actor_idx]
            .archetype
            .as_deref()
            .unwrap_or("fighter")
            .to_ascii_lowercase();
        if actor_arch != def.archetype {
            return Err(EngineError::InvalidToolArgs(format!(
                "способность «{}» недоступна вашему классу",
                def.name_ru
            )));
        }
        if sheets[actor_idx].hp_current <= 0 {
            return Err(EngineError::InvalidToolArgs(
                "герой без сознания и не может использовать способность".into(),
            ));
        }

        let scenario = self.scenario_for_campaign(campaign_id).await?;
        let scene_id = self
            .storage
            .get_current_scene_id(campaign_id)
            .await?
            .unwrap_or_default();
        let mut projection = self
            .load_or_init_projection(campaign_id, &scenario, &scene_id)
            .await?;

        // Fail before deducting a spell slot if magic_missile has no living target.
        if def.id == "magic_missile" && !projection.active_enemies.iter().any(CombatEnemy::is_alive)
        {
            return Err(EngineError::InvalidToolArgs(
                "рядом нет живых противников для «Магической стрелы»".into(),
            ));
        }

        // Validate explicit target and prevent wasting a charge if target already has Advantage queued.
        let resolved_target_idx = if matches!(def.id, "healing_word" | "bless_ally") {
            let target_uid = target_user.unwrap_or(user);
            let Some(idx) = sheets.iter().position(|s| s.owner == target_uid) else {
                return Err(EngineError::InvalidToolArgs("цель не найдена".into()));
            };
            Some(idx)
        } else {
            None
        };
        if matches!(def.id, "action_surge" | "sneak_strike" | "bless_ally") {
            let advantage_target = resolved_target_idx.map_or(user, |idx| sheets[idx].owner);
            if projection.aided_users.contains_key(&advantage_target) {
                return Err(EngineError::InvalidToolArgs(
                    "на следующий бросок уже действует преимущество".into(),
                ));
            }
        }

        // Consume either a spell slot or a class ability charge.
        let mut pending_slot_event: Option<GameEvent> = None;
        match def.recharge {
            AbilityRecharge::SpellSlot => {
                let Some(tier) = sheets[actor_idx]
                    .spell_slots
                    .iter_mut()
                    .find(|t| t.used < t.total)
                else {
                    return Err(EngineError::InvalidToolArgs(
                        "нет свободных ячеек заклинаний (нужен долгий привал /rest)".into(),
                    ));
                };
                tier.used = tier.used.saturating_add(1);
                let remaining = tier.total.saturating_sub(tier.used);
                let slot_level = tier.level;
                pending_slot_event = Some(GameEvent::SpellSlotSpent {
                    campaign_id: campaign_id.clone(),
                    character: sheets[actor_idx].id.clone(),
                    slot_level,
                    remaining,
                });
            }
            AbilityRecharge::ShortRest | AbilityRecharge::LongRest => {
                let max_uses = effective_max_uses(&sheets[actor_idx], def);
                let rem = sheets[actor_idx]
                    .class_ability_uses
                    .entry(def.id.to_owned())
                    .or_insert(max_uses);
                if *rem == 0 {
                    return Err(EngineError::InvalidToolArgs(format!(
                        "заряды «{}» закончились (нужен привал /rest)",
                        def.name_ru
                    )));
                }
                *rem -= 1;
            }
        }
        let mut proj_dirty = false;

        let effect_text = match def.id {
            "second_wind" => {
                let expr = DiceExpression::parse("1d10")?;
                let heal = i32::try_from(expr.roll().total).unwrap_or(5)
                    + i32::from(sheets[actor_idx].level);
                let actor = &mut sheets[actor_idx];
                let before = actor.hp_current;
                actor.hp_current = (actor.hp_current + heal).min(i32::from(actor.hp_max));
                format!(
                    "{} использует «Второе дыхание»: HP {} -> {}/{}",
                    actor.name, before, actor.hp_current, actor.hp_max
                )
            }
            "action_surge" => {
                projection.aided_users.insert(user, user);
                proj_dirty = true;
                format!(
                    "{} использует «Натиск»: следующий бросок пойдет с преимуществом!",
                    sheets[actor_idx].name
                )
            }
            "sneak_strike" => {
                projection.aided_users.insert(user, user);
                proj_dirty = true;
                format!(
                    "{} готовит «Скрытую атаку»: следующий бросок пойдет с преимуществом!",
                    sheets[actor_idx].name
                )
            }
            "cunning_evade" => {
                let actor = &mut sheets[actor_idx];
                actor.temp_hp = actor.temp_hp.saturating_add(4);
                format!(
                    "{} уходит в тень: +4 временных HP (всего временных: {}).",
                    actor.name, actor.temp_hp
                )
            }
            "healing_word" => {
                let wis_mod = i32::from(sheets[actor_idx].abilities.modifier(Ability::Wis));
                let target_idx = resolved_target_idx.unwrap_or(actor_idx);
                let heal = i32::try_from(DiceExpression::parse("1d4")?.roll().total).unwrap_or(2)
                    + wis_mod.max(1);
                let target = &mut sheets[target_idx];
                let before = target.hp_current;
                target.hp_current = (target.hp_current + heal).min(i32::from(target.hp_max));
                target.conditions.retain(|c| *c != Condition::Unconscious);
                let target_name = target.name.clone();
                let target_owner = target.owner;
                let new_hp = target.hp_current;
                let max_hp = target.hp_max;
                if target_idx != actor_idx {
                    self.storage.upsert_character(&sheets[target_idx]).await?;
                }
                if before <= 0 && new_hp > 0 {
                    self.unpause_user_in_open_window(campaign_id, target_owner)
                        .await;
                }
                format!(
                    "{} творит «Целебное слово» на {}: HP {} -> {}/{}",
                    sheets[actor_idx].name, target_name, before, new_hp, max_hp
                )
            }
            "bless_ally" => {
                let target_idx = resolved_target_idx.unwrap_or(actor_idx);
                let target_owner = sheets[target_idx].owner;
                let target_name = sheets[target_idx].name.clone();
                projection.aided_users.insert(target_owner, user);
                proj_dirty = true;
                format!(
                    "{} благословляет {}: следующий бросок пойдет с преимуществом!",
                    sheets[actor_idx].name, target_name
                )
            }
            "magic_missile" => {
                let dmg = i32::try_from(DiceExpression::parse("3d4+3")?.roll().total).unwrap_or(9);
                if let Some(enemy) = projection.active_enemies.iter_mut().find(|e| e.is_alive()) {
                    let (notes, evs) = apply_damage_to_enemy(enemy, dmg, campaign_id);
                    proj_dirty = true;
                    for ev in evs {
                        let _ = self.storage.append_event(&ev, now_ms).await;
                    }
                    format!(
                        "{} выпускает «Магическую стрелу»! {}",
                        sheets[actor_idx].name,
                        notes.join(" ")
                    )
                } else {
                    format!(
                        "{} выпускает «Магическую стрелу» на {} урона.",
                        sheets[actor_idx].name, dmg
                    )
                }
            }
            "arcane_shield" => {
                let actor = &mut sheets[actor_idx];
                actor.temp_hp = actor.temp_hp.saturating_add(6);
                format!(
                    "{} поднимает «Чародейский щит»: +6 временных HP (всего временных: {}).",
                    actor.name, actor.temp_hp
                )
            }
            _ => format!("{} применяет «{}».", sheets[actor_idx].name, def.name_ru),
        };

        self.storage.upsert_character(&sheets[actor_idx]).await?;
        if proj_dirty {
            self.storage
                .upsert_campaign_projection(campaign_id, &projection, now_ms)
                .await?;
        }
        if let Some(ev) = pending_slot_event {
            let _ = self.storage.append_event(&ev, now_ms).await;
        }
        let _ = self
            .storage
            .append_event(
                &GameEvent::ClassAbilityUsed {
                    campaign_id: campaign_id.clone(),
                    user_id: user,
                    ability_id: def.id.to_owned(),
                    ability_name: def.name_ru.to_owned(),
                    effect: effect_text.clone(),
                },
                now_ms,
            )
            .await?;
        Ok(effect_text)
    }

    /// Grant Advantage on `target_user`'s next roll in the current window.
    pub async fn aid_ally(
        &self,
        campaign_id: &CampaignId,
        helper: UserId,
        target_user: UserId,
        now_ms: u64,
    ) -> Result<String, EngineError> {
        self.ensure_window_not_closing(campaign_id).await?;
        if helper == target_user {
            return Err(EngineError::InvalidToolArgs(
                "нельзя помочь самому себе; выберите союзника".into(),
            ));
        }
        let sheets = self.storage.list_characters(campaign_id).await?;
        let Some(helper_sheet) = sheets.iter().find(|s| s.owner == helper) else {
            return Err(EngineError::NotMember);
        };
        if helper_sheet.hp_current <= 0 {
            return Err(EngineError::InvalidToolArgs(
                "герой без сознания не может помогать".into(),
            ));
        }
        let Some(target_sheet) = sheets.iter().find(|s| s.owner == target_user) else {
            return Err(EngineError::InvalidToolArgs("союзник не найден".into()));
        };
        let scenario = self.scenario_for_campaign(campaign_id).await?;
        let scene_id = self
            .storage
            .get_current_scene_id(campaign_id)
            .await?
            .unwrap_or_default();
        let mut projection = self
            .load_or_init_projection(campaign_id, &scenario, &scene_id)
            .await?;
        projection.aided_users.insert(target_user, helper);
        self.storage
            .upsert_campaign_projection(campaign_id, &projection, now_ms)
            .await?;
        Ok(format!(
            "{} помогает {}: следующий бросок получит преимущество!",
            helper_sheet.name, target_sheet.name
        ))
    }

    /// Stabilize and revive an unconscious (`0 HP`) ally back into the fight.
    pub async fn revive_ally(
        &self,
        campaign_id: &CampaignId,
        helper: UserId,
        downed_user: UserId,
        now_ms: u64,
    ) -> Result<String, EngineError> {
        self.ensure_window_not_closing(campaign_id).await?;
        let mut sheets = self.storage.list_characters(campaign_id).await?;
        let Some(helper_idx) = sheets.iter().position(|s| s.owner == helper) else {
            return Err(EngineError::NotMember);
        };
        if sheets[helper_idx].hp_current <= 0 {
            return Err(EngineError::InvalidToolArgs(
                "вы сами без сознания и не можете поднять союзника".into(),
            ));
        }
        let Some(downed_idx) = sheets.iter().position(|s| s.owner == downed_user) else {
            return Err(EngineError::InvalidToolArgs("союзник не найден".into()));
        };
        if !sheets[downed_idx].is_unconscious() {
            return Err(EngineError::InvalidToolArgs(
                "этот герой уже в сознании".into(),
            ));
        }
        let has_med = sheets[helper_idx].has_proficiency(dnd_domain::model::Skill::Medicine);
        let heal = if has_med {
            let wis = i32::from(sheets[helper_idx].abilities.modifier(Ability::Wis)).max(1);
            i32::try_from(DiceExpression::parse("1d4")?.roll().total).unwrap_or(2) + wis
        } else {
            1
        };
        let helper_name = sheets[helper_idx].name.clone();
        let downed = &mut sheets[downed_idx];
        let old_hp = downed.hp_current;
        downed.hp_current = (downed.hp_current + heal)
            .max(1)
            .min(i32::from(downed.hp_max));
        let delta = downed.hp_current - old_hp;
        downed.conditions.retain(|c| *c != Condition::Unconscious);
        let downed_name = downed.name.clone();
        let new_hp = downed.hp_current;
        let max_hp = downed.hp_max;
        let downed_id = downed.id.clone();
        self.storage.upsert_character(&sheets[downed_idx]).await?;
        let _ = self
            .storage
            .append_event(
                &GameEvent::HpChanged {
                    campaign_id: campaign_id.clone(),
                    character: downed_id.clone(),
                    delta,
                    temp_hp_delta: 0,
                    new_current: new_hp,
                },
                now_ms,
            )
            .await?;
        let _ = self
            .storage
            .append_event(
                &GameEvent::ConditionRemoved {
                    campaign_id: campaign_id.clone(),
                    character: downed_id,
                    condition: Condition::Unconscious,
                },
                now_ms,
            )
            .await?;
        self.unpause_user_in_open_window(campaign_id, downed_user)
            .await;
        Ok(format!(
            "{helper_name} приводит {downed_name} в чувства! HP {new_hp}/{max_hp}."
        ))
    }

    async fn unpause_user_in_open_window(&self, campaign_id: &CampaignId, user: UserId) {
        if let Ok(Some(mut win)) = self.storage.get_open_window(campaign_id).await
            && matches!(win.slots.get(&user), Some(PlayerSlotState::Paused { .. }))
        {
            win.slots.insert(user, PlayerSlotState::Pending);
            let _ = self.storage.upsert_window(&win).await;
        }
    }

    /// Take a short or long party rest (`/rest`). Refused while living enemies remain in combat.
    #[allow(clippy::too_many_lines)]
    pub async fn take_party_rest(
        &self,
        campaign_id: &CampaignId,
        actor: UserId,
        is_long: bool,
        now_ms: u64,
    ) -> Result<String, EngineError> {
        self.ensure_window_not_closing(campaign_id).await?;
        let campaign = self.load_campaign(campaign_id).await?;
        if campaign.role_of(actor).is_none() {
            return Err(EngineError::NotMember);
        }
        let scenario = self.scenario_for_campaign(campaign_id).await?;
        let scene_id = self
            .storage
            .get_current_scene_id(campaign_id)
            .await?
            .unwrap_or_default();
        let mut projection = self
            .load_or_init_projection(campaign_id, &scenario, &scene_id)
            .await?;
        if projection.active_enemies.iter().any(CombatEnemy::is_alive) {
            return Err(EngineError::InvalidToolArgs(
                "нельзя устроить привал, пока рядом живые враги!".into(),
            ));
        }

        let mut sheets = self.storage.list_characters(campaign_id).await?;
        let mut summary_parts = Vec::new();
        for sheet in &mut sheets {
            let old_hp = sheet.hp_current;
            if is_long {
                sheet.hp_current = i32::from(sheet.hp_max);
                sheet.conditions.retain(|c| *c != Condition::Unconscious);
                sheet.exhaustion_level = sheet.exhaustion_level.saturating_sub(1);
                for tier in &mut sheet.spell_slots {
                    tier.used = 0;
                }
                let arch = sheet.archetype.as_deref().unwrap_or("fighter");
                for def in class_abilities_for(arch) {
                    let max_uses = effective_max_uses(sheet, def);
                    if max_uses > 0 {
                        sheet.class_ability_uses.insert(def.id.to_owned(), max_uses);
                    }
                }
            } else {
                let half = i32::from(sheet.hp_max.div_ceil(2)).max(1);
                sheet.hp_current = (sheet.hp_current + half).min(i32::from(sheet.hp_max));
                sheet.conditions.retain(|c| *c != Condition::Unconscious);
                let arch = sheet.archetype.as_deref().unwrap_or("fighter");
                for def in class_abilities_for(arch) {
                    let max_uses = effective_max_uses(sheet, def);
                    if def.recharge == AbilityRecharge::ShortRest && max_uses > 0 {
                        sheet.class_ability_uses.insert(def.id.to_owned(), max_uses);
                    }
                }
            }
            self.storage.upsert_character(sheet).await?;
            if old_hp <= 0 && sheet.hp_current > 0 {
                self.unpause_user_in_open_window(campaign_id, sheet.owner)
                    .await;
            }
            summary_parts.push(format!(
                "{}: HP {} -> {}/{}",
                sheet.name, old_hp, sheet.hp_current, sheet.hp_max
            ));
        }

        let mut clock_ticked = false;
        let mut clock_note = String::new();
        if is_long {
            projection.long_rests_taken = projection.long_rests_taken.saturating_add(1);
            if projection.front_clock_current < scenario.front.max {
                projection.front_clock_current += 1;
                clock_ticked = true;
                clock_note = format!(
                    "\n{}: {}/{}.",
                    dnd_domain::scenario::format_clock_label(&scenario.front.name),
                    projection.front_clock_current,
                    scenario.front.max
                );
                let _ = self
                    .storage
                    .append_event(
                        &GameEvent::ClockAdvanced {
                            campaign_id: campaign_id.clone(),
                            clock_name: scenario.front.name.clone(),
                            new_value: projection.front_clock_current,
                            max_value: scenario.front.max,
                            reason: "Долгий привал отнял время".to_owned(),
                        },
                        now_ms,
                    )
                    .await?;
            }
        } else {
            projection.short_rests_taken = projection.short_rests_taken.saturating_add(1);
        }

        self.storage
            .upsert_campaign_projection(campaign_id, &projection, now_ms)
            .await?;
        let _ = self
            .storage
            .append_event(
                &GameEvent::PartyRested {
                    campaign_id: campaign_id.clone(),
                    long_rest: is_long,
                    clock_ticked,
                },
                now_ms,
            )
            .await?;

        let kind_label = if is_long {
            "Долгий привал завершен (HP, ячейки и способности восстановлены)."
        } else {
            "Короткий привал завершен (восстановлена половина HP и заряды короткого привала)."
        };
        Ok(format!(
            "{kind_label}\n{}{clock_note}",
            summary_parts.join("\n")
        ))
    }

    /// Apply a level-up perk card to a hero who has a pending level-up.
    pub async fn apply_level_perk(
        &self,
        campaign_id: &CampaignId,
        user: UserId,
        perk_id: &str,
        now_ms: u64,
    ) -> Result<String, EngineError> {
        self.ensure_window_not_closing(campaign_id).await?;
        let scenario = self.scenario_for_campaign(campaign_id).await?;
        let scene_id = self
            .storage
            .get_current_scene_id(campaign_id)
            .await?
            .unwrap_or_default();
        let mut projection = self
            .load_or_init_projection(campaign_id, &scenario, &scene_id)
            .await?;
        let Some(pending_idx) = projection.pending_level_ups.iter().position(|u| *u == user) else {
            return Err(EngineError::InvalidToolArgs(
                "для этого героя сейчас нет доступного повышения уровня".into(),
            ));
        };
        let mut sheets = self.storage.list_characters(campaign_id).await?;
        let Some(sheet) = sheets.iter_mut().find(|s| s.owner == user) else {
            return Err(EngineError::NotMember);
        };
        if sheet.level >= 3 {
            return Err(EngineError::InvalidToolArgs(
                "герой уже достиг максимального уровня (3)".into(),
            ));
        }
        let target_level = sheet.level + 1;
        let msg =
            apply_level_up(sheet, target_level, perk_id).map_err(EngineError::InvalidToolArgs)?;
        self.storage.upsert_character(sheet).await?;
        projection.pending_level_ups.remove(pending_idx);
        self.storage
            .upsert_campaign_projection(campaign_id, &projection, now_ms)
            .await?;
        let _ = self
            .storage
            .append_event(
                &GameEvent::CharacterLeveledUp {
                    campaign_id: campaign_id.clone(),
                    user_id: user,
                    new_level: target_level,
                    perk_id: perk_id.to_owned(),
                },
                now_ms,
            )
            .await?;
        Ok(msg)
    }

    /// Toggle or spend Inspiration for a hero before their roll locks in the current window.
    pub async fn spend_inspiration_now(
        &self,
        campaign_id: &CampaignId,
        user: UserId,
        now_ms: u64,
    ) -> Result<String, EngineError> {
        self.ensure_window_not_closing(campaign_id).await?;
        let mut sheets = self.storage.list_characters(campaign_id).await?;
        let Some(sheet) = sheets.iter_mut().find(|s| s.owner == user) else {
            return Err(EngineError::NotMember);
        };
        if !sheet.inspiration {
            return Err(EngineError::InvalidToolArgs(
                "у героя сейчас нет вдохновения".into(),
            ));
        }
        let scenario = self.scenario_for_campaign(campaign_id).await?;
        let scene_id = self
            .storage
            .get_current_scene_id(campaign_id)
            .await?
            .unwrap_or_default();
        let mut projection = self
            .load_or_init_projection(campaign_id, &scenario, &scene_id)
            .await?;
        if projection.aided_users.contains_key(&user) {
            return Err(EngineError::InvalidToolArgs(
                "на следующий бросок уже действует преимущество".into(),
            ));
        }
        sheet.inspiration = false;
        let name = sheet.name.clone();
        self.storage.upsert_character(sheet).await?;
        projection.aided_users.insert(user, user);
        self.storage
            .upsert_campaign_projection(campaign_id, &projection, now_ms)
            .await?;
        let _ = self
            .storage
            .append_event(
                &GameEvent::InspirationChanged {
                    campaign_id: campaign_id.clone(),
                    user_id: user,
                    has_inspiration: false,
                    reason: "Потрачено на преимущество перед броском".to_owned(),
                },
                now_ms,
            )
            .await?;
        Ok(format!(
            "{name} тратит вдохновение: следующий бросок пойдет с преимуществом!"
        ))
    }

    /// Helper to persist a personal DM secret cleanly.
    pub async fn create_party_secret(
        &self,
        campaign_id: &CampaignId,
        recipient: &CharacterSheet,
        title: String,
        body: String,
        now_ms: u64,
    ) -> Result<(SecretStub, GameEvent), EngineError> {
        let secret = PartySecret {
            id: Uuid::new_v4().simple().to_string()[..12].to_owned(),
            campaign_id: campaign_id.clone(),
            recipient_user_id: recipient.owner,
            title: title.clone(),
            body,
            revealed_to_party: false,
            created_at_ms: now_ms,
        };
        self.storage.save_party_secret(&secret).await?;
        let stub = SecretStub {
            id: secret.id.clone(),
            recipient_user_id: recipient.owner,
            recipient_name: recipient.name.clone(),
            title: title.clone(),
        };
        let ev = GameEvent::SecretDelivered {
            campaign_id: campaign_id.clone(),
            secret_id: secret.id,
            recipient_user_id: recipient.owner,
            title,
        };
        Ok((stub, ev))
    }

    /// Placeholder helper for tests referencing turn numbers cleanly.
    #[must_use]
    pub const fn window_is_initial(turn: TurnNumber, window_id: &WindowId) -> bool {
        let _ = window_id;
        turn.0 == 1
    }
}

/// Upgrade a `1d20` formula string to Advantage (`2d20kh1`).
#[must_use]
pub fn upgrade_formula_to_advantage(expr: &DiceExpression) -> Option<DiceExpression> {
    let raw = expr.to_string();
    if raw.starts_with("1d20") {
        DiceExpression::parse(&raw.replacen("1d20", "2d20kh1", 1)).ok()
    } else {
        None
    }
}

/// Parse an `Ability` from lowercase short name (`str`, `dex`, `con`, `int`, `wis`, `cha`).
#[must_use]
pub fn parse_ability_short(raw: &str) -> Option<Ability> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "str" => Some(Ability::Str),
        "dex" => Some(Ability::Dex),
        "con" => Some(Ability::Con),
        "int" => Some(Ability::Int),
        "wis" => Some(Ability::Wis),
        "cha" => Some(Ability::Cha),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dnd_domain::scenario::starter_oneshot_ashen_dawn;

    #[test]
    fn boss_phase_2_triggers_at_half_hp_and_defeats_at_zero() {
        let cid = CampaignId("c1".into());
        let mut boss = CombatEnemy {
            id: "b1".into(),
            name: "Хранитель".into(),
            hp_current: 30,
            hp_max: 30,
            ac: 14,
            to_hit: 5,
            damage_formula: "1d8+2".into(),
            damage_type: "necrotic".into(),
            is_boss: true,
            phase: 1,
            max_phases: 2,
            telegraphed_attack: None,
            defeated: false,
        };
        let (notes, evs) = apply_damage_to_enemy(&mut boss, 16, &cid);
        assert_eq!(boss.phase, 2);
        assert!(boss.telegraphed_attack.is_some());
        assert!(
            evs.iter()
                .any(|e| matches!(e, GameEvent::BossPhaseChanged { .. }))
        );
        assert!(notes.iter().any(|n| n.contains("ФАЗУ 2")));

        let (_, evs2) = apply_damage_to_enemy(&mut boss, 20, &cid);
        assert!(boss.defeated);
        assert!(boss.telegraphed_attack.is_none());
        assert!(
            evs2.iter()
                .any(|e| matches!(e, GameEvent::EnemyDamaged { defeated: true, .. }))
        );
    }

    #[test]
    fn fallback_next_act_connects_valid_graph() {
        let mut scenario = starter_oneshot_ashen_dawn();
        scenario.mode = CampaignMode::Evening;
        scenario.total_acts = 2;
        let entry = append_fallback_next_act(&mut scenario, 2, "finale", 2);
        assert_eq!(entry.0, "act2-entry");
        assert_eq!(scenario.current_act, 2);
        assert!(scenario.validate().is_ok());
        assert!(scenario.scenes.contains_key(&SceneId("act2-finale".into())));
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn v012_coordinator_abilities_aid_revive_rest_level_and_secret() {
        use dnd_ai::provider::{
            CompletionRequest, CompletionResponse, LlmError, LlmProvider, ProviderKind,
        };
        use dnd_storage::sqlite::SqliteStorage;
        use std::sync::Arc;

        struct DummyLlm;
        #[async_trait::async_trait]
        impl LlmProvider for DummyLlm {
            fn kind(&self) -> ProviderKind {
                ProviderKind::OpenAiCompatible
            }
            async fn complete(
                &self,
                _req: CompletionRequest,
            ) -> Result<CompletionResponse, LlmError> {
                Err(LlmError::InvalidResponse("unused".into()))
            }
        }

        let storage: Arc<dyn dnd_storage::Storage> =
            Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
        storage.migrate().await.unwrap();
        let coord = TurnCoordinator::new(
            storage.clone(),
            Arc::new(DummyLlm),
            "mock".into(),
            starter_oneshot_ashen_dawn(),
        );
        let (camp, _win) = coord
            .start_oneshot_with_length(
                -500,
                None,
                UserId(1),
                WindowPreset::Standard12h,
                OneshotMode::Starter,
                CampaignMode::Evening,
                1_000,
            )
            .await
            .unwrap();
        assert_eq!(camp.settings.campaign_mode, CampaignMode::Evening);
        assert_eq!(camp.version, 2);

        coord
            .join_with_pregen(
                &camp.id,
                UserId(2),
                dnd_rules::pregens::PregenArchetype::Cleric,
            )
            .await
            .unwrap();

        // Aid ally records advantage grant.
        let aid_msg = coord
            .aid_ally(&camp.id, UserId(1), UserId(2), 1_200)
            .await
            .unwrap();
        assert!(aid_msg.contains("преимущество"));

        // Use Fighter ability (second_wind).
        let ab_msg = coord
            .use_class_ability(&camp.id, UserId(1), "second_wind", None, 1_300)
            .await
            .unwrap();
        assert!(ab_msg.contains("Второе дыхание"));

        // Active advantage ability (action_surge) queues immediate Advantage in projection.aided_users.
        let surge_msg = coord
            .use_class_ability(&camp.id, UserId(1), "action_surge", None, 1_350)
            .await
            .unwrap();
        assert!(surge_msg.contains("преимуществом"));
        let proj_after_surge = storage
            .get_campaign_projection(&camp.id)
            .await
            .unwrap()
            .unwrap();
        assert!(proj_after_surge.aided_users.contains_key(&UserId(1)));
        // Second advantage ability while already aided must not waste a charge.
        assert!(
            coord
                .use_class_ability(&camp.id, UserId(1), "action_surge", None, 1_360)
                .await
                .is_err()
        );

        // Down player 2 and revive.
        let mut chars = storage.list_characters(&camp.id).await.unwrap();
        let p2 = chars.iter_mut().find(|c| c.owner == UserId(2)).unwrap();
        p2.hp_current = 0;
        p2.conditions.push(Condition::Unconscious);
        storage.upsert_character(p2).await.unwrap();
        let rev_msg = coord
            .revive_ally(&camp.id, UserId(1), UserId(2), 1_400)
            .await
            .unwrap();
        assert!(rev_msg.contains("HP"));

        // Short & long rest work when no living enemies in scene.
        let rest_short = coord
            .take_party_rest(&camp.id, UserId(1), false, 1_500)
            .await
            .unwrap();
        assert!(rest_short.contains("Короткий привал"));
        let rest_long = coord
            .take_party_rest(&camp.id, UserId(1), true, 1_600)
            .await
            .unwrap();
        assert!(rest_long.contains("Долгий привал"));
        let proj = storage
            .get_campaign_projection(&camp.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(proj.front_clock_current, 1);

        // Rest blocked while living enemy is present.
        let mut proj_enemy = proj.clone();
        proj_enemy.active_enemies.push(CombatEnemy {
            id: "gob".into(),
            name: "Гоблин".into(),
            hp_current: 7,
            hp_max: 7,
            ac: 15,
            to_hit: 4,
            damage_formula: "1d6+2".into(),
            damage_type: "slashing".into(),
            is_boss: false,
            phase: 1,
            max_phases: 1,
            telegraphed_attack: None,
            defeated: false,
        });
        storage
            .upsert_campaign_projection(&camp.id, &proj_enemy, 1_700)
            .await
            .unwrap();
        assert!(
            coord
                .take_party_rest(&camp.id, UserId(1), false, 1_750)
                .await
                .is_err()
        );

        // Level perk works when user is in pending_level_ups.
        let mut proj_lvl = proj;
        proj_lvl.pending_level_ups.push(UserId(1));
        storage
            .upsert_campaign_projection(&camp.id, &proj_lvl, 1_800)
            .await
            .unwrap();
        let lvl_msg = coord
            .apply_level_perk(&camp.id, UserId(1), "fighter_defense", 1_900)
            .await
            .unwrap();
        assert!(lvl_msg.contains("2-го уровня"));

        // Secret stub never exposes body.
        let p1_sheet = storage
            .list_characters(&camp.id)
            .await
            .unwrap()
            .into_iter()
            .find(|c| c.owner == UserId(1))
            .unwrap();
        let (stub, _ev) = coord
            .create_party_secret(
                &camp.id,
                &p1_sheet,
                "Записка".into(),
                "СЕКРЕТ-99".into(),
                2_000,
            )
            .await
            .unwrap();
        assert_eq!(stub.title, "Записка");
        let saved_secret = storage.get_party_secret(&stub.id).await.unwrap().unwrap();
        assert_eq!(saved_secret.body, "СЕКРЕТ-99");
    }

    #[test]
    fn full_hp_oneshot_protection_clamps_to_one_hp_unless_brutal() {
        use rand::SeedableRng as _;
        let cid = CampaignId("c-floor".into());
        let enemy = CombatEnemy {
            id: "b1".into(),
            name: "Хранитель".into(),
            hp_current: 30,
            hp_max: 30,
            ac: 14,
            to_hit: 20,
            damage_formula: "12".into(),
            damage_type: "necrotic".into(),
            is_boss: true,
            phase: 1,
            max_phases: 2,
            telegraphed_attack: None,
            defeated: false,
        };
        let mut base = dnd_rules::pregens::build_pregen(
            dnd_rules::pregens::PregenArchetype::Rogue,
            dnd_domain::model::CharacterId("c-r".into()),
            cid.clone(),
            UserId(1),
        );
        base.hp_max = 9;
        base.hp_current = 9;
        base.temp_hp = 0;

        let mut rng = rand::rngs::StdRng::seed_from_u64(42);
        let mut protected = base.clone();
        let (line, evs) =
            apply_enemy_attack_to_hero_with_floor(&enemy, &mut protected, &cid, &mut rng, true);
        if evs
            .iter()
            .any(|e| matches!(e, GameEvent::EnemyAttacked { hit: true, .. }))
        {
            assert_eq!(protected.hp_current, 1);
            assert!(!protected.conditions.contains(&Condition::Unconscious));
            assert!(line.contains("устоял на 1 HP!"), "{line}");
            let delta = evs.iter().find_map(|e| match e {
                GameEvent::HpChanged { delta, .. } => Some(*delta),
                _ => None,
            });
            assert_eq!(delta, Some(-8));
        }

        // Loop over deterministic seeds until we guarantee a hit for brutal & wounded assertions.
        let hit_seed = (0u64..100)
            .find(|&seed| {
                let mut r = rand::rngs::StdRng::seed_from_u64(seed);
                let mut s = base.clone();
                let (_, e) =
                    apply_enemy_attack_to_hero_with_floor(&enemy, &mut s, &cid, &mut r, false);
                e.iter()
                    .any(|ev| matches!(ev, GameEvent::EnemyAttacked { hit: true, .. }))
            })
            .expect("must hit within 100 seeds");

        let mut brutal = base.clone();
        let mut r_brutal = rand::rngs::StdRng::seed_from_u64(hit_seed);
        let (b_line, b_evs) =
            apply_enemy_attack_to_hero_with_floor(&enemy, &mut brutal, &cid, &mut r_brutal, false);
        assert_eq!(brutal.hp_current, 0, "{b_line}");
        assert!(brutal.conditions.contains(&Condition::Unconscious));
        assert!(b_evs.iter().any(|e| matches!(
            e,
            GameEvent::ConditionApplied {
                condition: Condition::Unconscious,
                ..
            }
        )));

        let mut safe_full = base.clone();
        let mut r_safe = rand::rngs::StdRng::seed_from_u64(hit_seed);
        let (s_line, s_evs) =
            apply_enemy_attack_to_hero_with_floor(&enemy, &mut safe_full, &cid, &mut r_safe, true);
        assert_eq!(safe_full.hp_current, 1, "{s_line}");
        assert!(!safe_full.conditions.contains(&Condition::Unconscious));
        assert!(s_line.contains("устоял на 1 HP!"), "{s_line}");
        assert_eq!(
            s_evs.iter().find_map(|e| match e {
                GameEvent::HpChanged { delta, .. } => Some(*delta),
                _ => None,
            }),
            Some(-8)
        );

        let mut wounded = base;
        wounded.hp_current = 5;
        let mut r_wounded = rand::rngs::StdRng::seed_from_u64(hit_seed);
        let (w_line, _) =
            apply_enemy_attack_to_hero_with_floor(&enemy, &mut wounded, &cid, &mut r_wounded, true);
        assert_eq!(wounded.hp_current, 0, "{w_line}");
        assert!(wounded.conditions.contains(&Condition::Unconscious));
    }
}
