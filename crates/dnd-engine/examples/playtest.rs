use std::{env, error::Error, fs, io, sync::Arc};

use dnd_ai::openai::{OpenAiCompatibleProvider, OpenAiConfig};
use dnd_ai::provider::{ImageGenRequest, ImageGenerator as _, build_public_cover_prompt};
use dnd_domain::{
    event::GameEvent,
    model::{CampaignId, CampaignMode, CampaignTone, UserId},
    scenario::{SceneId, SceneKind, starter_oneshot_ashen_dawn},
    window::{ActionWindow, PlayerSlotState, WindowKind, WindowPreset},
};
use dnd_engine::{
    TurnCoordinator, WindowResolution,
    coordinator::{OneshotMode, SubmitOutcome},
};
use dnd_map::{GridMap, render_png};
use dnd_rules::pregens::PregenArchetype;
use dnd_storage::{Storage, sqlite::SqliteStorage};
use serde::Deserialize;
use serde_json::{Value, json};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Deserialize)]
struct Options {
    campaign: CampaignMode,
    tone: CampaignTone,
    preset: WindowPreset,
    generated: bool,
    theme: Option<String>,
    players: usize,
    deadline: bool,
}

fn emit(entry: &Value) {
    println!("{entry}");
}

fn setting(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

#[tokio::main]
async fn main() {
    if let Err(error) = Box::pin(run()).await {
        let detail = ["LLM_API_KEY", "LLM_BASE_URL", "HTTP_PROXY"]
            .into_iter()
            .filter_map(setting)
            .fold(error.to_string(), |text, value| {
                text.replace(&value, "[скрыто]")
            });
        emit(&json!({"kind": "error", "text": detail}));
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let options: Options = serde_json::from_reader(io::stdin().lock())?;
    let archetypes = [
        PregenArchetype::Fighter,
        PregenArchetype::Rogue,
        PregenArchetype::Cleric,
    ];
    if !(2..=archetypes.len()).contains(&options.players) {
        return Err("нужны 2 или 3 игрока".into());
    }
    let llm = Arc::new(OpenAiCompatibleProvider::new(OpenAiConfig {
        base_url: env::var("LLM_BASE_URL")?,
        api_key: env::var("LLM_API_KEY")?.into(),
        allow_private_urls: setting("LLM_ALLOW_PRIVATE_URLS")
            .is_some_and(|value| value.eq_ignore_ascii_case("true")),
        timeout_secs: 60,
        proxy_url: setting("HTTP_PROXY"),
    })?);
    let image_model = setting("LLM_MODEL_IMAGE");
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await?);
    storage.migrate().await?;
    let model = setting("LLM_MODEL_DM")
        .or_else(|| setting("LLM_MODEL"))
        .ok_or("укажите LLM_MODEL_DM или LLM_MODEL в .env.dev")?;
    let dm_effort = setting("LLM_REASONING_EFFORT");
    let engine = TurnCoordinator::new(
        storage,
        llm.clone(),
        model.clone(),
        starter_oneshot_ashen_dawn(),
    )
    .with_router_model(setting("LLM_MODEL_ROUTER").unwrap_or_else(|| model.clone()))
    .with_builder_model(setting("LLM_MODEL_BUILDER").unwrap_or(model))
    .with_builder_reasoning_effort(
        setting("LLM_REASONING_EFFORT_BUILDER")
            .or_else(|| dm_effort.as_ref().map(|_| "low".to_owned())),
    )
    .with_dm_reasoning_effort(dm_effort);
    let mode = if options.generated {
        OneshotMode::Generated {
            theme: options.theme.as_deref(),
        }
    } else {
        OneshotMode::Starter
    };
    emit(&json!({"kind": "stage", "text": "Подготовка приключения"}));
    let now = 1_000;
    let (campaign, _) = engine
        .start_oneshot_with_length_and_tone(
            -777_001,
            None,
            UserId(1),
            options.preset,
            mode,
            options.campaign,
            options.tone,
            now,
        )
        .await?;
    let id = &campaign.id;
    emit(&json!({"kind": "stage", "text": campaign.name}));
    for (index, archetype) in archetypes.into_iter().take(options.players).enumerate() {
        let hero = engine
            .join_with_pregen(id, UserId(i64::try_from(index)? + 1), archetype)
            .await?;
        emit(
            &json!({"kind": "hero", "name": hero.name, "hp": hero.hp_current, "max": hero.hp_max}),
        );
    }
    drive(
        &engine,
        id,
        &campaign.name,
        llm.as_ref(),
        image_model.as_deref(),
        &options,
        now,
    )
    .await
}

const MAX_PLAYTEST_COVERS: usize = 4;

fn redact_playtest_error(text: &str) -> String {
    ["LLM_API_KEY", "LLM_BASE_URL", "HTTP_PROXY"]
        .into_iter()
        .filter_map(setting)
        .fold(text.to_owned(), |acc, value| {
            acc.replace(&value, "[скрыто]")
        })
}

#[allow(clippy::too_many_lines)]
async fn drive(
    engine: &TurnCoordinator,
    id: &CampaignId,
    campaign_name: &str,
    image_gen: &OpenAiCompatibleProvider,
    image_model: Option<&str>,
    options: &Options,
    mut now: u64,
) -> Result<()> {
    let storage = &engine.storage;
    let mut last_scene: Option<(u8, String)> = None;
    let mut last_act: Option<u8> = None;
    let mut covers_generated = 0usize;
    let mut sequence = 0;
    let mut message = 0;
    let limit = options.campaign.default_max_windows();
    for step in 1..=limit {
        let window = storage
            .get_open_window(id)
            .await?
            .ok_or("нет игрового окна и события финала")?;
        let scenario = engine.scenario_for_campaign(id).await?;
        let scene_key = (scenario.current_act, window.scene_id.clone());
        let scene_changed = last_scene.as_ref() != Some(&scene_key);
        let act_changed = last_act.is_some_and(|prev| prev != scenario.current_act);
        let node = scenario.scenes.get(&SceneId(window.scene_id.clone()));
        let intro = node
            .filter(|_| scene_changed)
            .map_or("", |n| n.player_intro.as_str());
        emit(
            &json!({"kind": "window", "step": step, "scene": window.scene_id,
                    "act": scenario.current_act, "intro": intro, "window": window.kind}),
        );
        if let Some(model) = image_model
            && scene_changed
            && !intro.trim().is_empty()
            && covers_generated < MAX_PLAYTEST_COVERS
        {
            let is_milestone =
                step == 1 || act_changed || node.is_some_and(|n| n.kind == SceneKind::BossFinale);
            if is_milestone || covers_generated < MAX_PLAYTEST_COVERS - 1 {
                let prompt = build_public_cover_prompt(campaign_name, intro, is_milestone);
                match image_gen
                    .generate_image(ImageGenRequest {
                        model: model.to_owned(),
                        prompt,
                        chat_id: None,
                    })
                    .await
                {
                    Ok(img) => {
                        let ext = if img.mime_type == "image/jpeg" {
                            "jpg"
                        } else {
                            "png"
                        };
                        let rel_path = format!("assets/cover-{step}.{ext}");
                        fs::create_dir_all("assets")?;
                        fs::write(&rel_path, &img.bytes)?;
                        covers_generated += 1;
                        emit(&json!({
                            "kind": "image",
                            "path": rel_path,
                            "text": format!("Иллюстрация сцены {step}")
                        }));
                    }
                    Err(err) => {
                        let detail = redact_playtest_error(&err.to_string());
                        emit(&json!({
                            "kind": "stage",
                            "text": format!("Иллюстрация пропущена: {detail}")
                        }));
                    }
                }
            }
        }
        if scene_changed && scenario.id == "ashen-dawn" && window.scene_id == "tavern" {
            fs::create_dir_all("assets")?;
            fs::write(
                "assets/tavern.png",
                render_png(&GridMap::starter_tavern_plan())?,
            )?;
            emit(&json!({"kind": "image", "path": "assets/tavern.png", "text": "План таверны"}));
        }
        last_scene = Some(scene_key);
        last_act = Some(scenario.current_act);
        now = now.max(window.opens_at_ms) + 1;
        if step == 1 {
            let question = "Что здесь угрожает нам прямо сейчас?";
            emit(&json!({"kind": "question", "text": question}));
            message += 1;
            match engine
                .submit_action(id, UserId(1), question.into(), message, now)
                .await?
            {
                SubmitOutcome::QuestionAnswered { answer } => {
                    emit(&json!({"kind": "answer", "text": answer}));
                }
                SubmitOutcome::ActionRecorded { .. } => {
                    emit(&json!({"kind": "stage", "text": "Мастер воспринял вопрос как действие"}));
                }
            }
        }
        let starter = scenario.id == "ashen-dawn" && scenario.current_act == 1;
        let resolution = play_window(
            engine,
            &window,
            starter,
            options.deadline,
            &mut now,
            &mut message,
        )
        .await?;
        emit(
            &json!({"kind": "resolution", "text": resolution.narration, "rolls": resolution.roll_summaries,
                    "changes": resolution.state_changes, "next_scene": resolution.next_scene_id,
                    "next_act": resolution.advanced_to_act}),
        );
        let party = storage.list_characters(id).await?;
        let health: Vec<_> = party
            .iter()
            .map(|hero| json!({"name": hero.name, "hp": hero.hp_current, "max": hero.hp_max}))
            .collect();
        emit(&json!({"kind": "health", "party": health}));
        loop {
            let events = storage.list_events(id, sequence, 100).await?;
            if events.is_empty() {
                break;
            }
            for entry in events {
                sequence = entry.seq;
                if let GameEvent::CampaignFinished {
                    outcome, summary, ..
                } = entry.event
                {
                    emit(
                        &json!({"kind": "finish", "step": step, "act": scenario.current_act,
                                "outcome": outcome, "text": summary}),
                    );
                    return Ok(());
                }
            }
        }
        if let Some(act) = resolution.advanced_to_act {
            let next = engine.scenario_for_campaign(id).await?;
            if next.current_act != act
                || !next.scenes.contains_key(&SceneId(resolution.next_scene_id))
            {
                return Err("переход в следующий акт не сохранился".into());
            }
        }
    }
    Err(format!("достигнут лимит игровых окон ({limit})").into())
}

fn action(scene: &str, starter: bool, player: usize) -> &'static str {
    if starter {
        match (scene, player) {
            ("tavern", 0) => {
                return "Расспрашиваю спорящих у камина о пропавших учениках и проверяю, кто торопится выйти из таверны.";
            }
            ("tavern", 1) => {
                return "Выбираю место у выхода и по следам на полу пытаюсь понять, кто только что выбежал под дождь.";
            }
            ("ambush", 0) => {
                return "Пробиваюсь через нишу и выбиваю оружие у ближайшего противника.";
            }
            ("negotiation", 0) => {
                return "Договариваюсь с дозорным о проводнике, чтобы добраться до чердака.";
            }
            ("finale", 0) => return "Набрасываюсь на хранителя у алтаря, чтобы прервать ритуал.",
            ("finale", 1) => {
                return "Подбираюсь к ученикам за спиной хранителя и пытаюсь вывести их с чердака.";
            }
            _ => {}
        }
    }
    [
        "Делаю шаг к цели отряда. Если кто-то мешает, пытаюсь обезвредить его и двигаюсь дальше.",
        "Осматриваю ближайший проход и укрытия в этой сцене, чтобы провести отряд в обход и подстраховать первого героя.",
        "Прикрываю товарищей и стараюсь сорвать ближайшую угрозу, пока мы продвигаемся к цели.",
    ][player]
}

async fn play_window(
    engine: &TurnCoordinator,
    window: &ActionWindow,
    starter: bool,
    deadline: bool,
    now: &mut u64,
    message: &mut i64,
) -> Result<WindowResolution> {
    let id = &window.campaign_id;
    let party = engine.storage.list_characters(id).await?;
    if window.kind == WindowKind::Action
        && !party.is_empty()
        && party.iter().all(|hero| hero.hp_current <= 0)
    {
        emit(&json!({"kind": "stage", "text": "Вся партия при 0 HP"}));
        return Ok(engine
            .close_and_resolve_window_for(id, &window.id, *now)
            .await?);
    }
    let mut ready = false;
    for (index, (&user, slot)) in window.slots.iter().enumerate() {
        let hero = party
            .iter()
            .find(|hero| hero.owner == user)
            .ok_or("герой не найден")?;
        if matches!(slot, PlayerSlotState::Paused { .. }) || hero.is_unconscious() {
            emit(&json!({"kind": "skip", "hero": hero.name, "text": "Пауза или 0 HP"}));
            continue;
        }
        if let Some(vote) = &window.vote {
            let option = vote
                .options
                .get(index % vote.options.len().max(1))
                .ok_or("нет вариантов голосования")?;
            emit(&json!({"kind": "vote", "hero": hero.name, "text": option.label}));
            ready = engine
                .lock_vote(id, user, Some(&window.id), &option.id)
                .await?
                .ready_to_resolve;
        } else {
            let text = action(&window.scene_id, starter, index);
            emit(&json!({"kind": "action", "hero": hero.name, "text": text}));
            *message += 1;
            let submitted = engine
                .submit_action(id, user, text.into(), *message, *now)
                .await?;
            let action_rev = match submitted {
                SubmitOutcome::ActionRecorded { action_rev, .. } => action_rev,
                SubmitOutcome::QuestionAnswered { answer } => {
                    emit(&json!({"kind": "answer", "hero": hero.name, "text": answer}));
                    let followup = "Действую сразу по первому заметному ориентиру в сцене, не теряя темпа, и прикрываю товарища.";
                    emit(&json!({"kind": "action", "hero": hero.name, "text": followup}));
                    *message += 1;
                    match engine
                        .submit_action(id, user, followup.into(), *message, *now)
                        .await?
                    {
                        SubmitOutcome::ActionRecorded { action_rev, .. } => action_rev,
                        SubmitOutcome::QuestionAnswered { answer } => {
                            emit(&json!({"kind": "answer", "hero": hero.name, "text": answer}));
                            return Err(
                                "мастер ответил на заявленное действие как на вопрос".into()
                            );
                        }
                    }
                }
            };
            let lock = engine
                .lock_roll_or_ready(id, user, Some(&window.id), Some(action_rev), *now)
                .await?;
            if let Some(roll) = lock.roll {
                emit(
                    &json!({"kind": "roll", "hero": hero.name, "total": roll.total, "outcome": lock.outcome}),
                );
            }
            ready = lock.ready_to_resolve;
        }
    }
    if deadline || !ready {
        *now = window.deadline_ms.max(*now);
        emit(&json!({"kind": "stage", "text": "Разрешение по игровому дедлайну"}));
        return engine
            .sweep_expired_windows(*now)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| "движок не завершил окно по дедлайну".into());
    }
    emit(&json!({"kind": "stage", "text": "Разрешение окна мастером"}));
    Ok(engine
        .close_and_resolve_window_for(id, &window.id, *now)
        .await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dnd_ai::{
        mock::MockLlmProvider,
        provider::{CompletionResponse, ToolCall},
    };

    fn response(text: Option<&str>, tool_calls: Vec<ToolCall>) -> CompletionResponse {
        CompletionResponse {
            text: text.map(str::to_owned),
            tool_calls,
            finish_reason: None,
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            reasoning_tokens: 0,
        }
    }

    #[tokio::test]
    async fn three_players_pause_deadline_and_zero_hp_use_the_real_resolution() {
        let stakes = || {
            response(
                None,
                vec![ToolCall {
                    id: "stakes".into(),
                    name: "propose_stakes".into(),
                    arguments: json!({"understood_intent": "Продвинуться", "dc": null,
                              "failure_cost": "", "safe_fallback": ""}),
                    extra_content: None,
                }],
            )
        };
        let narration = "Двое героев вместе открывают проход.";
        let llm = Arc::new(MockLlmProvider::new(vec![
            stakes(),
            stakes(),
            response(Some(narration), vec![]),
        ]));
        let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
        storage.migrate().await.unwrap();
        let mut scenario = starter_oneshot_ashen_dawn();
        scenario
            .scenes
            .get_mut(&SceneId("tavern".into()))
            .unwrap()
            .no_vote_world_event = None;
        let engine = TurnCoordinator::new(storage.clone(), llm.clone(), "mock".into(), scenario);
        let (campaign, _) = engine
            .start_oneshot_with_length_and_tone(
                -1,
                None,
                UserId(1),
                WindowPreset::Fast2h,
                OneshotMode::Starter,
                CampaignMode::Evening,
                CampaignTone::Grim,
                1_000,
            )
            .await
            .unwrap();
        assert_eq!(campaign.settings.campaign_mode, CampaignMode::Evening);
        assert_eq!(campaign.settings.tone, CampaignTone::Grim);
        engine
            .join_with_pregen(&campaign.id, UserId(2), PregenArchetype::Rogue)
            .await
            .unwrap();
        engine
            .join_with_pregen(&campaign.id, UserId(3), PregenArchetype::Cleric)
            .await
            .unwrap();
        engine.pause_player(&campaign.id, UserId(3)).await.unwrap();
        let window = storage
            .get_open_window(&campaign.id)
            .await
            .unwrap()
            .unwrap();
        let mut now = 2_000;
        let result = play_window(&engine, &window, true, true, &mut now, &mut 0)
            .await
            .unwrap();
        assert_eq!(now, window.deadline_ms);
        assert!(result.narration.contains(narration));
        assert_eq!(llm.remaining(), 0);

        for mut hero in storage.list_characters(&campaign.id).await.unwrap() {
            hero.hp_current = 0;
            storage.upsert_character(&hero).await.unwrap();
        }
        let next = result.next_window.unwrap();
        let aftermath = "Герои падают у открытого прохода.";
        llm.push_response(response(Some(aftermath), vec![]));
        let result = play_window(&engine, &next, true, true, &mut now, &mut 2)
            .await
            .unwrap();
        assert!(result.narration.contains(aftermath));
        assert!(storage.list_events(&campaign.id, 0, 100).await.unwrap().iter().any(
            |entry| matches!(&entry.event, GameEvent::CampaignFinished { outcome, .. } if outcome == "defeat")
        ));
    }
}
