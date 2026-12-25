//! Stakes proposal tool schemas, Russian stemming, Chekhov leverage matching, and DC parsing.

use std::sync::atomic::Ordering;

use serde_json::{Value, json};

use crate::coordinator::ROLL_ID_COUNTER;
use crate::dm_prompt::condition_label_ru;
use crate::scenario_builder::{
    normalize_scene_id, parse_ability, parse_skill, sanitize_prompt_data, truncate_chars,
};
use dnd_ai::provider::ToolDefinition;
use dnd_domain::dice::DiceExpression;
use dnd_domain::memory::{EntryKind, EpisodeSummary, EpistemicStatus};
use dnd_domain::model::{Ability, Advantage, CharacterSheet, Condition, ItemStatus, Skill, UserId};
use dnd_domain::window::{StakesChoice, StakesProposal};
use dnd_rules::Ruleset;

pub(crate) enum StakesOrAnswer {
    Stakes(Box<StakesProposal>),
    Answer(String),
}

pub(crate) fn propose_stakes_tool() -> ToolDefinition {
    ToolDefinition {
        name: "propose_stakes".into(),
        description: "Предложи ставки за действие игрока: проверку, ability/skill, DC (8..20), цену провала и безопасный вариант (или null, если бросок не нужен)."
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "understood_intent": { "type": "string" },
                "check_label": { "type": ["string", "null"] },
                "ability": {
                    "type": ["string", "null"],
                    "enum": ["str", "dex", "con", "int", "wis", "cha", null]
                },
                "skill": {
                    "type": ["string", "null"],
                    "enum": [
                        "acrobatics", "animal_handling", "arcana", "athletics",
                        "deception", "history", "insight", "intimidation",
                        "investigation", "medicine", "nature", "perception",
                        "performance", "persuasion", "religion", "sleight_of_hand",
                        "stealth", "survival", null
                    ]
                },
                "is_save": {
                    "type": "boolean",
                    "description": "true если это спасбросок (сопротивление яду, ловушке, страху, заклинанию)"
                },
                "difficulty_label": { "type": ["string", "null"] },
                "dc": {
                    "type": ["integer", "null"],
                    "minimum": 8,
                    "maximum": 19,
                    "description": "Конкретный DC 8..19 по реальной сложности (8-10 легкая, 11-12 умеренная, 13-14 средняя, 15-16 сложная, 17-19 очень сложная). Не ставь 13 по умолчанию на каждое действие; для тривиального исхода или уже сломленного NPC верни null."
                },
                "leverage": {
                    "type": ["object", "null"],
                    "description": "Опциональный бонус от предмета, кода или улики из инвентаря/памяти отряда",
                    "properties": {
                        "source": { "type": "string" },
                        "effect": {
                            "type": "string",
                            "enum": ["advantage", "dc_minus", "auto_success"]
                        },
                        "dc_delta": { "type": ["integer", "null"], "minimum": 1, "maximum": 5 }
                    },
                    "required": ["source", "effect"]
                },
                "failure_cost": {
                    "type": ["string", "null"],
                    "description": "Конкретная цена провала (заполняй ТОЛЬКО если dc != null)"
                },
                "safe_fallback": {
                    "type": ["string", "null"],
                    "description": "Безопасный вариант без броска (заполняй ТОЛЬКО если dc != null и он реально существует)"
                }
            },
            "required": ["understood_intent"]
        }),
    }
}

pub(crate) fn answer_question_tool() -> ToolDefinition {
    ToolDefinition {
        name: "answer_question".into(),
        description:
            "Ответить на вопрос игрока или задать один короткий уточняющий вопрос (одно предложение, не длиннее 160 знаков), если свободное действие читается двояко и обе трактовки ведут к разным целям, рискам или последствиям; уточнение задается до броска и до траты ресурсов."
                .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "answer": { "type": "string" }
            },
            "required": ["answer"]
        }),
    }
}

#[allow(clippy::too_many_lines)]
pub(crate) fn stem_ru_word(raw: &str) -> String {
    const SUFFIXES: &[&str] = &[
        "ами", "ями", "ому", "ему", "ого", "его", "ыми", "ими", "ою", "ею", "ом", "ем", "ой", "ей",
        "ам", "ям", "ах", "ях", "ов", "ев", "ый", "ий", "ая", "яя", "ое", "ее", "ые", "ие", "ым",
        "им", "ую", "юю", "а", "я", "у", "ю", "е", "и", "ы", "о", "ь",
    ];
    let w = raw.to_lowercase().replace('ё', "е");
    let chars: Vec<char> = w.chars().collect();
    if chars.len() <= 3 {
        return w;
    }
    for suf in SUFFIXES {
        if let Some(stem) = w.strip_suffix(suf)
            && stem.chars().count() >= 3
        {
            return stem.to_owned();
        }
    }
    w
}

pub(crate) fn significant_stems(text: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "для", "при", "под", "над", "без", "про", "или", "как", "что", "это", "все", "его", "ее",
        "них", "ней", "ним", "она", "они", "оно", "от", "из", "на", "по", "за", "до",
    ];
    text.split(|c: char| !c.is_alphanumeric())
        .map(|w| w.to_lowercase().replace('ё', "е"))
        .filter(|w| w.chars().count() >= 3 && !STOP.contains(&w.as_str()))
        .map(|w| stem_ru_word(&w))
        .collect()
}

pub(crate) fn stems_match(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let a_len = a.chars().count();
    let b_len = b.chars().count();
    let min_len = a_len.min(b_len);
    let max_len = a_len.max(b_len);
    // Symmetric prefix match only for stems >= 4 chars differing by at most 2 suffix chars,
    // preventing false positives like "страх" vs "странная" ("страх" vs "странн" share only 4 chars, diff > 1 on stem).
    if min_len >= 4 && max_len.saturating_sub(min_len) <= 2 {
        let common = a
            .chars()
            .zip(b.chars())
            .take_while(|(ca, cb)| ca == cb)
            .count();
        return common == min_len;
    }
    false
}

pub(crate) fn text_matches_source(haystack: &str, needle: &str, needle_stems: &[String]) -> bool {
    let hay = haystack.trim().to_lowercase().replace('ё', "е");
    if hay.is_empty() {
        return false;
    }
    if hay == needle {
        return true;
    }
    let hay_words: Vec<String> = hay
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if hay_words.iter().any(|w| w == needle) {
        return true;
    }
    if needle_stems.is_empty() {
        return false;
    }
    let hay_stems = significant_stems(&hay);
    let matched = needle_stems
        .iter()
        .filter(|ns| hay_stems.iter().any(|hs| stems_match(hs, ns)))
        .count();
    let required = if needle_stems.len() >= 2 { 2 } else { 1 };
    matched >= required
}

pub(crate) enum LeverageMatch {
    Matched {
        hook_id: Option<String>,
        is_key: bool,
    },
    Unmatched,
}

/// Returns `LeverageMatch::Matched` when `source` is verified against the party's active inventory
/// (preferring the acting hero first) or unresolved observed leads/hooks, or `Unmatched` otherwise.
pub(crate) fn match_leverage_source(
    source: &str,
    actor: Option<&CharacterSheet>,
    party: &[CharacterSheet],
    prev_summary: Option<&EpisodeSummary>,
) -> LeverageMatch {
    let needle = source.trim().to_lowercase().replace('ё', "е");
    if needle.chars().count() < 3 {
        return LeverageMatch::Unmatched;
    }
    let needle_norm_id = normalize_scene_id(&needle);
    let needle_stems = significant_stems(&needle);

    let ordered_sheets = actor
        .into_iter()
        .chain(party.iter().filter(|s| actor.is_none_or(|a| a.id != s.id)));

    for sheet in ordered_sheets {
        for item in &sheet.inventory {
            if item.status != ItemStatus::Active || item.quantity == 0 {
                continue;
            }
            let hook_match = item
                .hook_id
                .as_deref()
                .is_some_and(|h| h.eq_ignore_ascii_case(&needle_norm_id));
            let name_match = text_matches_source(&item.name, &needle, &needle_stems);
            let notes_match = item
                .notes
                .as_deref()
                .is_some_and(|n| text_matches_source(n, &needle, &needle_stems));
            if hook_match || name_match || notes_match {
                return LeverageMatch::Matched {
                    hook_id: item.hook_id.clone(),
                    is_key: item.is_key || item.hook_id.is_some(),
                };
            }
        }
    }
    if let Some(summary) = prev_summary {
        for entry in &summary.entries {
            let is_lead = entry.pinned
                || entry.hook_id.is_some()
                || matches!(
                    entry.kind,
                    EntryKind::Intel | EntryKind::Promise | EntryKind::Lead
                );
            if entry.resolved || entry.status != EpistemicStatus::ObservedFact || !is_lead {
                continue;
            }
            let id_match = entry.id.eq_ignore_ascii_case(&needle_norm_id)
                || entry
                    .hook_id
                    .as_deref()
                    .is_some_and(|h| h.eq_ignore_ascii_case(&needle_norm_id));
            if id_match || text_matches_source(&entry.text, &needle, &needle_stems) {
                return LeverageMatch::Matched {
                    // Only propagate explicit story hook_id so reusable non-hook intel/passwords aren't auto-closed.
                    hook_id: entry.hook_id.clone(),
                    is_key: entry.hook_id.is_some() || entry.pinned,
                };
            }
        }
    }
    LeverageMatch::Unmatched
}

pub(crate) fn unique_roll_id(now_ms: u64, user: UserId) -> u64 {
    let seq = ROLL_ID_COUNTER.fetch_add(1, Ordering::Relaxed) % 10_000;
    let salt = (user.0.unsigned_abs() % 100) * 10_000 + seq;
    now_ms.saturating_mul(1_000_000).saturating_add(salt)
}

pub(crate) const fn ability_short_ru(ab: Ability) -> &'static str {
    match ab {
        Ability::Str => "СИЛ",
        Ability::Dex => "ЛОВ",
        Ability::Con => "ТЕЛ",
        Ability::Int => "ИНТ",
        Ability::Wis => "МДР",
        Ability::Cha => "ХАР",
    }
}

pub(crate) const fn skill_label_ru(skill: Skill) -> &'static str {
    match skill {
        Skill::Acrobatics => "Акробатика",
        Skill::AnimalHandling => "Уход за животными",
        Skill::Arcana => "Магия",
        Skill::Athletics => "Атлетика",
        Skill::Deception => "Обман",
        Skill::History => "История",
        Skill::Insight => "Проницательность",
        Skill::Intimidation => "Запугивание",
        Skill::Investigation => "Расследование",
        Skill::Medicine => "Медицина",
        Skill::Nature => "Природа",
        Skill::Perception => "Внимательность",
        Skill::Performance => "Выступление",
        Skill::Persuasion => "Убеждение",
        Skill::Religion => "Религия",
        Skill::SleightOfHand => "Ловкость рук",
        Skill::Stealth => "Скрытность",
        Skill::Survival => "Выживание",
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub(crate) fn parse_dc_value(val: Option<&Value>) -> Option<u8> {
    let v = val?;
    if v.is_null() {
        return None;
    }
    if let Some(u) = v.as_u64() {
        return u8::try_from(u.clamp(8, 20)).ok();
    }
    if let Some(f) = v.as_f64()
        && f.is_finite()
        && f > 0.0
    {
        return u8::try_from((f.round() as u64).clamp(8, 20)).ok();
    }
    if let Some(s) = v.as_str()
        && let Ok(n) = s.trim().parse::<u64>()
    {
        return u8::try_from(n.clamp(8, 20)).ok();
    }
    None
}

pub(crate) const fn dc_difficulty_label_ru(dc: u8) -> &'static str {
    match dc {
        0..=10 => "Легкая",
        11..=12 => "Умеренная",
        13..=14 => "Средняя",
        15..=16 => "Сложная",
        _ => "Очень сложная",
    }
}

#[allow(clippy::too_many_lines)]
pub(crate) fn parse_stakes(
    args: &Value,
    source_message_id: i64,
    ruleset: &dyn Ruleset,
    hero: Option<&CharacterSheet>,
    party: &[CharacterSheet],
    prev_summary: Option<&EpisodeSummary>,
) -> StakesProposal {
    let mut dc = parse_dc_value(args.get("dc"));
    let skill = args
        .get("skill")
        .and_then(Value::as_str)
        .and_then(parse_skill);
    let ability = args
        .get("ability")
        .and_then(Value::as_str)
        .and_then(parse_ability);
    let is_save = args
        .get("is_save")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let raw_failure_cost = args
        .get("failure_cost")
        .and_then(Value::as_str)
        .map(|s| truncate_chars(&sanitize_prompt_data(s), 180))
        .unwrap_or_default();
    let raw_check_label = args
        .get("check_label")
        .and_then(Value::as_str)
        .map(|s| truncate_chars(&sanitize_prompt_data(s), 120))
        .filter(|s| !s.is_empty());

    let mut has_advantage = false;
    let mut leverage_label: Option<String> = None;
    let mut leverage_hook_id: Option<String> = None;
    let mut rejected_auto_success = false;
    let mut dc_modified = false;
    let mut verified_auto_success = false;
    if let Some(lev) = args.get("leverage").filter(|v| v.is_object())
        && let Some(raw_source) = lev
            .get("source")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        let source = truncate_chars(&sanitize_prompt_data(raw_source), 80);
        if let LeverageMatch::Matched {
            hook_id: matched_hook,
            is_key,
        } = match_leverage_source(raw_source, hero, party, prev_summary)
        {
            match lev.get("effect").and_then(Value::as_str) {
                Some("advantage") if hero.is_some() && dc.is_some() => {
                    has_advantage = true;
                    leverage_label = Some(format!("{source}: преимущество"));
                    leverage_hook_id = matched_hook;
                }
                Some("dc_minus") => {
                    let delta = u8::try_from(
                        lev.get("dc_delta")
                            .and_then(Value::as_u64)
                            .unwrap_or(2)
                            .clamp(1, 5),
                    )
                    .unwrap_or(2);
                    if let Some(cur) = dc {
                        dc = Some(cur.saturating_sub(delta).max(cur.min(5)));
                        dc_modified = true;
                        leverage_label = Some(format!("{source}: -{delta} к DC"));
                        leverage_hook_id = matched_hook;
                    }
                }
                Some("auto_success") => {
                    if is_key {
                        dc = None;
                        verified_auto_success = true;
                        leverage_label = Some(format!("{source}: автоуспех без броска"));
                        leverage_hook_id = matched_hook;
                    } else {
                        // Downgrade mundane (non-key) item auto_success to -2 DC so torches/swords can't auto-win.
                        let base_dc = dc.unwrap_or(13);
                        dc = Some(base_dc.saturating_sub(2).max(base_dc.min(5)));
                        dc_modified = true;
                        leverage_label = Some(format!("{source}: -2 к DC"));
                        leverage_hook_id = matched_hook;
                    }
                }
                _ => {}
            }
        } else if lev.get("effect").and_then(Value::as_str) == Some("auto_success") {
            rejected_auto_success = true;
        }
    }

    // Never turn a malformed non-null dc, a save, a non-empty failure_cost, or an
    // unverified auto_success into a silent free pass!
    let raw_dc_present_but_invalid = args.get("dc").is_some_and(|v| !v.is_null()) && dc.is_none();
    let contradictory_no_dc = !verified_auto_success
        && dc.is_none()
        && (rejected_auto_success
            || raw_dc_present_but_invalid
            || is_save
            || !raw_failure_cost.is_empty());
    if contradictory_no_dc {
        dc = Some(13);
    }

    let mut formula_breakdown: Option<String> = None;
    let formula = if dc.is_some() {
        if let Some(sheet) = hero {
            let disadv_cond = sheet.conditions.iter().copied().find(|c| match c {
                Condition::Frightened | Condition::Blinded => true,
                Condition::Poisoned => !is_save,
                Condition::Restrained => !is_save || ability == Some(Ability::Dex),
                _ => false,
            });
            let exh_level = sheet.effective_exhaustion();
            let exh_disadv = ruleset.exhaustion_disadvantage(exh_level, is_save);
            let has_disadv = disadv_cond.is_some() || exh_disadv;
            let advantage = match (has_advantage, has_disadv) {
                (true, false) => Advantage::Advantage,
                (false, true) => Advantage::Disadvantage,
                _ => Advantage::Normal,
            };
            let exhaustion_pen = if exh_level > 0 {
                ruleset.exhaustion_penalty(exh_level)
            } else {
                0
            };
            let (base_mod, mut breakdown_items) = if is_save && let Some(ab) = ability {
                let ab_mod = i16::from(sheet.abilities.modifier(ab));
                let total_save = ruleset.saving_throw_modifier(sheet, ab);
                let prof_delta = total_save - ab_mod;
                let mut items = vec![format!("Спасбросок {}: {:+}", ability_short_ru(ab), ab_mod)];
                if prof_delta != 0 {
                    items.push(format!("владение {prof_delta:+}"));
                }
                (total_save, items)
            } else if let Some(sk) = skill {
                let ab = sk.ability();
                let ab_mod = i16::from(sheet.abilities.modifier(ab));
                let total_sk = ruleset.skill_modifier(sheet, sk);
                let prof_delta = total_sk - ab_mod;
                let mut items = vec![format!(
                    "{}: {} {:+}",
                    skill_label_ru(sk),
                    ability_short_ru(ab),
                    ab_mod
                )];
                if prof_delta != 0 {
                    items.push(format!("владение {prof_delta:+}"));
                }
                (total_sk, items)
            } else if let Some(ab) = ability {
                let ab_mod = i16::from(sheet.abilities.modifier(ab));
                (
                    ab_mod,
                    vec![format!("{} {:+}", ability_short_ru(ab), ab_mod)],
                )
            } else {
                (0, Vec::new())
            };
            if exhaustion_pen != 0 {
                breakdown_items.push(format!("истощение {exhaustion_pen:+}"));
            }
            if let Some(cond) = disadv_cond {
                if has_advantage {
                    breakdown_items.push(format!(
                        "преимущество и помеха ({}) взаимопогашены",
                        condition_label_ru(cond)
                    ));
                } else {
                    breakdown_items.push(format!("помеха ({})", condition_label_ru(cond)));
                }
            } else if exh_disadv {
                if has_advantage {
                    breakdown_items
                        .push("преимущество и помеха (истощение) взаимопогашены".to_owned());
                } else {
                    breakdown_items.push("помеха (истощение)".to_owned());
                }
            }
            if !breakdown_items.is_empty() {
                formula_breakdown = Some(breakdown_items.join(", "));
            }
            let final_mod = base_mod + exhaustion_pen;
            DiceExpression::parse(&ruleset.build_d20_formula(final_mod, advantage)).ok()
        } else {
            DiceExpression::parse("1d20").ok()
        }
    } else {
        None
    };

    let (failure_cost, safe_fallback) = if dc.is_some() {
        let cost = if raw_failure_cost.is_empty() && contradictory_no_dc {
            "Попытка срывается с осложнением".to_owned()
        } else {
            raw_failure_cost
        };
        let fallback = args
            .get("safe_fallback")
            .and_then(Value::as_str)
            .map(|s| truncate_chars(&sanitize_prompt_data(s), 180))
            .unwrap_or_default();
        (cost, fallback)
    } else {
        (String::new(), String::new())
    };

    let difficulty_label = dc.map(|d| {
        if dc_modified {
            dc_difficulty_label_ru(d).to_owned()
        } else {
            args.get("difficulty_label")
                .and_then(Value::as_str)
                .map(|s| truncate_chars(&sanitize_prompt_data(s), 40))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| dc_difficulty_label_ru(d).to_owned())
        }
    });

    StakesProposal {
        understood_intent: args
            .get("understood_intent")
            .and_then(Value::as_str)
            .map(|s| truncate_chars(&sanitize_prompt_data(s), 220))
            .unwrap_or_default(),
        check_label: if dc.is_some() { raw_check_label } else { None },
        formula,
        formula_breakdown,
        difficulty_label,
        dc,
        failure_cost,
        safe_fallback,
        message_id: Some(source_message_id),
        leverage_label,
        leverage_hook_id,
        is_save,
        chosen_branch: StakesChoice::RiskyRoll,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dc_difficulty_labels_cover_all_five_bands() {
        assert_eq!(dc_difficulty_label_ru(8), "Легкая");
        assert_eq!(dc_difficulty_label_ru(10), "Легкая");
        assert_eq!(dc_difficulty_label_ru(11), "Умеренная");
        assert_eq!(dc_difficulty_label_ru(12), "Умеренная");
        assert_eq!(dc_difficulty_label_ru(13), "Средняя");
        assert_eq!(dc_difficulty_label_ru(14), "Средняя");
        assert_eq!(dc_difficulty_label_ru(15), "Сложная");
        assert_eq!(dc_difficulty_label_ru(16), "Сложная");
        assert_eq!(dc_difficulty_label_ru(17), "Очень сложная");
        assert_eq!(dc_difficulty_label_ru(20), "Очень сложная");
    }
}
