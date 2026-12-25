use super::*;
use crate::dm_prompt::*;
use crate::stakes::*;
use dnd_ai::mock::MockLlmProvider;
use dnd_ai::provider::{CompletionResponse, ToolCall};
use dnd_domain::model::{Advantage, Skill};
use dnd_domain::scenario::{HookKind, StoryHook, starter_oneshot_ashen_dawn};
use dnd_storage::sqlite::SqliteStorage;

fn tool_call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: id.to_string(),
        name: name.to_string(),
        arguments,
        extra_content: None,
    }
}

fn resp_tools(calls: Vec<ToolCall>) -> CompletionResponse {
    CompletionResponse {
        text: None,
        tool_calls: calls,
        finish_reason: None,
        input_tokens: 0,
        output_tokens: 0,
        cached_tokens: 0,
        reasoning_tokens: 0,
    }
}

fn resp_text(text: &str) -> CompletionResponse {
    CompletionResponse {
        text: Some(text.to_string()),
        tool_calls: Vec::new(),
        finish_reason: None,
        input_tokens: 0,
        output_tokens: 0,
        cached_tokens: 0,
        reasoning_tokens: 0,
    }
}

async fn oneshot_test_coordinator() -> TurnCoordinator {
    let storage = SqliteStorage::new("sqlite::memory:").await.unwrap();
    storage.migrate().await.unwrap();
    TurnCoordinator::new(
        Arc::new(storage),
        Arc::new(MockLlmProvider::new(Vec::new())),
        "mock".to_owned(),
        starter_oneshot_ashen_dawn(),
    )
}

#[tokio::test]
async fn concurrent_launches_keep_the_active_window_across_topics() {
    let coordinator = oneshot_test_coordinator().await;
    let preset = WindowPreset::LiveEvening15m;
    let owner = UserId(1);
    let chat = -567;
    let (first, second) = tokio::join!(
        coordinator.start_oneshot(chat, Some(11), owner, preset, 1_000),
        coordinator.start_oneshot(chat, Some(12), owner, preset, 1_000),
    );
    let (campaign, mut window, other) = match (first, second) {
        (Ok((campaign, window)), other) | (other, Ok((campaign, window))) => {
            (campaign, window, other)
        }
        (Err(first), Err(second)) => panic!("no campaign started: {first}; {second}"),
    };
    assert!(matches!(
        other,
        Err(EngineError::ActiveOneshot { campaign: existing, window: current })
            if existing.id == campaign.id && current.id == window.id
    ));
    window.slots.insert(
        owner,
        PlayerSlotState::ActionRecorded {
            text: "Следую за проводником".into(),
            source_message_id: 35,
            stakes: None,
            confirmed: true,
            locked_roll: Some(DiceExpression::parse("1d20").unwrap().roll()),
            ready: true,
            action_rev: 1,
            stakes_message_id: None,
        },
    );
    window.status = WindowStatus::Closing;
    let saved = coordinator.storage.upsert_window(&window).await.unwrap();
    assert!(matches!(
        coordinator.start_oneshot(chat, Some(17), UserId(2), preset, 2_000).await,
        Err(EngineError::ActiveOneshot { campaign: existing, window: current })
            if existing.id == campaign.id && *current == saved
    ));
    assert!(matches!(
        coordinator
            .replace_oneshot(chat, Some(17), owner, &campaign.id, &window.id, 2_000)
            .await,
        Err(EngineError::OneshotResolving)
    ));
    assert_eq!(
        coordinator
            .storage
            .get_open_window(&campaign.id)
            .await
            .unwrap(),
        Some(saved),
    );
}

#[tokio::test]
async fn confirmed_restart_is_authorized_atomic_and_single_use() {
    let coordinator = oneshot_test_coordinator().await;
    let chat = -568;
    let owner = UserId(1);
    let (old, old_window) = coordinator
        .start_oneshot(chat, Some(11), owner, WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();
    assert!(matches!(
        coordinator
            .replace_oneshot(chat, Some(12), UserId(2), &old.id, &old_window.id, 2_000)
            .await,
        Err(EngineError::NotCampaignDm)
    ));
    // The deadline will not fit in storage, after SQL has staged the
    // old window closure and started inserting the new campaign.
    let invalid_time = u64::try_from(i64::MAX).unwrap();
    assert!(matches!(
        coordinator
            .replace_oneshot(chat, None, owner, &old.id, &old_window.id, invalid_time)
            .await,
        Err(EngineError::Storage(StorageError::OutOfRange(_)))
    ));
    assert_eq!(
        coordinator
            .storage
            .get_campaign_by_chat(chat)
            .await
            .unwrap(),
        Some(old.clone()),
    );
    assert_eq!(
        coordinator.storage.get_open_window(&old.id).await.unwrap(),
        Some(old_window.clone()),
    );

    let (first, second) = tokio::join!(
        coordinator.replace_oneshot(chat, Some(12), owner, &old.id, &old_window.id, 3_000),
        coordinator.replace_oneshot(chat, Some(12), owner, &old.id, &old_window.id, 3_000),
    );
    let (new, other) = match (first, second) {
        (Ok((campaign, _)), other) | (other, Ok((campaign, _))) => (campaign, other),
        (Err(first), Err(second)) => panic!("no replacement started: {first}; {second}"),
    };
    assert!(matches!(
        other,
        Err(EngineError::Storage(StorageError::OneshotChanged))
    ));
    assert_ne!(new.id, old.id);
    assert_eq!(new.telegram_thread_id, Some(12));
    assert_eq!(
        coordinator
            .storage
            .get_campaign_by_chat(chat)
            .await
            .unwrap(),
        Some(new)
    );
    assert!(
        coordinator
            .storage
            .get_open_window(&old.id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        coordinator
            .storage
            .get_campaign(&old.id)
            .await
            .unwrap()
            .is_some()
    );
    assert_ne!(
        coordinator
            .storage
            .list_events(&old.id, 0, 10)
            .await
            .unwrap()
            .len(),
        0
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn two_players_paused_catchup_full_resolution() {
    let storage = SqliteStorage::new("sqlite::memory:")
        .await
        .expect("sqlite in-memory storage");
    storage.migrate().await.expect("migrate");
    let storage: Arc<dyn Storage> = Arc::new(storage);

    let llm = Arc::new(MockLlmProvider::new(vec![
        resp_tools(vec![tool_call(
            "c1",
            "propose_stakes",
            json!({
                "understood_intent": "Осмотреть зал на скрытые детали",
                "check_label": "Атлетика",
                "skill": "athletics",
                "formula": "1d20+5",
                "difficulty_label": "Сложная",
                "dc": 13,
                "failure_cost": "Шум привлекает патруль «Ржавых ключей»",
                "safe_fallback": "Просто осмотришься молча"
            }),
        )]),
        resp_tools(vec![
            tool_call(
                "c2",
                "grant_item",
                json!({ "user": 1, "name": "Меловый мел", "quantity": 1 }),
            ),
            tool_call("c3", "advance_scene", json!({ "to": "west-arch" })),
            tool_call(
                "c4",
                "record_epistemic_entry",
                json!({
                    "status": "observed_fact",
                    "text": "У слуги татуировка ворона с седьмым пером"
                }),
            ),
        ]),
        resp_text("Герои покидают таверну и выходят к западной арке. Что делаете?"),
    ]));

    let coordinator = TurnCoordinator::new(
        storage.clone(),
        llm,
        "dm-model".to_string(),
        starter_oneshot_ashen_dawn(),
    );

    let (campaign, window) = coordinator
        .start_oneshot(-1001, None, UserId(1), WindowPreset::LiveEvening15m, 1_000)
        .await
        .expect("start_oneshot");
    assert_eq!(window.scene_id, "tavern");

    coordinator
        .join_with_pregen(&campaign.id, UserId(2), PregenArchetype::Rogue)
        .await
        .expect("join_with_pregen");
    coordinator
        .pause_player(&campaign.id, UserId(2))
        .await
        .expect("pause_player");

    let SubmitOutcome::ActionRecorded { stakes, .. } = coordinator
        .submit_action(&campaign.id, UserId(1), "осматриваю зал".into(), 100, 2_000)
        .await
        .expect("submit_action")
    else {
        panic!("expected action recorded");
    };
    assert_eq!(
        stakes.formula,
        Some(DiceExpression::parse("1d20+5").expect("formula"))
    );

    let (roll, _outcome, resolution) = coordinator
        .confirm_and_roll_now(&campaign.id, UserId(1), 3_000)
        .await
        .expect("confirm_and_roll_now");
    let roll = roll.expect("roll with formula");
    assert!((6..=25).contains(&roll.total));

    let resolution = resolution.expect("early close produced a resolution");
    assert_eq!(resolution.next_scene_id, "west-arch");

    let next = resolution.next_window.expect("next window opened");
    assert_eq!(next.kind, WindowKind::Vote);
    assert_eq!(next.scene_id, "west-arch");
    // Paused player stays paused in the next window until explicit resume!
    assert!(matches!(
        next.slots.get(&UserId(2)),
        Some(PlayerSlotState::Paused { .. })
    ));

    let characters = storage
        .list_characters(&campaign.id)
        .await
        .expect("characters");
    let hero = characters
        .iter()
        .find(|sheet| sheet.owner == UserId(1))
        .expect("owner character");
    assert!(hero.inventory.iter().any(|item| item.name == "Меловый мел"));

    let catchup = coordinator
        .resume_player_catchup(&campaign.id, UserId(2))
        .await
        .expect("resume_player_catchup");
    assert!(catchup.contains("Западная арка"));

    let open = storage
        .get_open_window(&campaign.id)
        .await
        .expect("open window")
        .expect("next window is open");
    assert!(matches!(
        open.slots.get(&UserId(2)),
        Some(PlayerSlotState::Pending)
    ));
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn full_oneshot_reaches_finale_and_finishes() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let scenario = starter_oneshot_ashen_dawn();

    // Build path from start to finale by always picking the first edge.
    let mut path: Vec<(String, String, Option<String>)> = Vec::new();
    let mut cursor = scenario
        .scenes
        .values()
        .find(|n| n.is_start)
        .expect("start")
        .id
        .0
        .clone();
    while !scenario.scenes[&SceneId(cursor.clone())].is_finale {
        let node = &scenario.scenes[&SceneId(cursor.clone())];
        let edge = &node.edges[0];
        let vote_opt = node
            .edges
            .iter()
            .any(|e| e.requires_vote)
            .then(|| edge.to.0.clone());
        path.push((cursor.clone(), edge.to.0.clone(), vote_opt));
        cursor = edge.to.0.clone();
    }
    let finale_id = cursor;

    let mut responses = Vec::new();
    for (_from, to, vote_opt) in &path {
        if vote_opt.is_some() {
            continue;
        }
        responses.push(CompletionResponse {
            text: None,
            tool_calls: vec![tool_call(
                "s1",
                "propose_stakes",
                json!({
                    "understood_intent": "Двигаться вперед",
                    "formula": "1d20+2",
                    "dc": 10,
                    "failure_cost": "Задержка",
                    "safe_fallback": "Обойти"
                }),
            )],
            finish_reason: None,
            input_tokens: 10,
            output_tokens: 10,
            cached_tokens: 0,
            reasoning_tokens: 0,
        });
        responses.push(CompletionResponse {
            text: None,
            tool_calls: vec![tool_call("a1", "advance_scene", json!({ "to": to }))],
            finish_reason: None,
            input_tokens: 10,
            output_tokens: 10,
            cached_tokens: 0,
            reasoning_tokens: 0,
        });
        responses.push(CompletionResponse {
            text: Some(format!("Переход к {to}. Что делаете?")),
            tool_calls: vec![],
            finish_reason: None,
            input_tokens: 10,
            output_tokens: 10,
            cached_tokens: 0,
            reasoning_tokens: 0,
        });
    }
    // Finale turn 1: stakes + change_hp + set_condition; the conflict is NOT
    // resolved yet, so without finish_campaign the finale stays open.
    responses.push(CompletionResponse {
        text: None,
        tool_calls: vec![tool_call(
            "sf",
            "propose_stakes",
            json!({
                "understood_intent": "Сорвать ритуал",
                "formula": "1d20+4",
                "dc": 12,
                "failure_cost": "Ядовитый дым",
                "safe_fallback": "Отступить"
            }),
        )],
        finish_reason: None,
        input_tokens: 10,
        output_tokens: 10,
        cached_tokens: 0,
        reasoning_tokens: 0,
    });
    responses.push(CompletionResponse {
        text: None,
        tool_calls: vec![
            tool_call("hp1", "change_hp", json!({ "user": 1, "delta": -3 })),
            tool_call(
                "cond1",
                "set_condition",
                json!({ "user_id": 1, "condition": "Poisoned", "active": true }),
            ),
        ],
        finish_reason: None,
        input_tokens: 10,
        output_tokens: 10,
        cached_tokens: 0,
        reasoning_tokens: 0,
    });
    responses.push(CompletionResponse {
        text: Some("Ядовитый дым рассеивается, но ритуал ещё держится.".into()),
        tool_calls: vec![],
        finish_reason: None,
        input_tokens: 10,
        output_tokens: 10,
        cached_tokens: 0,
        reasoning_tokens: 0,
    });
    // Finale turn 2: stakes + finish_campaign + epilogue.
    responses.push(CompletionResponse {
        text: None,
        tool_calls: vec![tool_call(
            "sf2",
            "propose_stakes",
            json!({
                "understood_intent": "Добить ритуал",
                "formula": "1d20+4",
                "dc": 12,
                "failure_cost": "Обратный выброс дыма",
                "safe_fallback": "Отступить"
            }),
        )],
        finish_reason: None,
        input_tokens: 10,
        output_tokens: 10,
        cached_tokens: 0,
        reasoning_tokens: 0,
    });
    responses.push(CompletionResponse {
        text: None,
        tool_calls: vec![tool_call(
            "fin1",
            "finish_campaign",
            json!({
                "outcome": "victory",
                "summary": "Алтарь разрушен, ученики спасены."
            }),
        )],
        finish_reason: None,
        input_tokens: 10,
        output_tokens: 10,
        cached_tokens: 0,
        reasoning_tokens: 0,
    });
    responses.push(CompletionResponse {
        text: Some("### Эпилог\nАлтарь разрушен, ученики спасены. Финал.".into()),
        tool_calls: vec![],
        finish_reason: None,
        input_tokens: 10,
        output_tokens: 10,
        cached_tokens: 0,
        reasoning_tokens: 0,
    });

    let llm = Arc::new(MockLlmProvider::new(responses));
    let coordinator = TurnCoordinator::new(
        storage.clone(),
        llm.clone(),
        "mock-dm".to_string(),
        scenario,
    );
    let (campaign, _) = coordinator
        .start_oneshot(-999, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();

    for (scene, target, vote_opt) in &path {
        let open = storage
            .get_open_window(&campaign.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(open.scene_id, *scene);
        let res = if let Some(opt) = vote_opt {
            coordinator
                .cast_vote(&campaign.id, UserId(1), opt, 2_000)
                .await
                .unwrap()
                .unwrap()
        } else {
            coordinator
                .submit_action(&campaign.id, UserId(1), "вперед".into(), 10, 2_000)
                .await
                .unwrap();
            coordinator
                .confirm_and_roll_now(&campaign.id, UserId(1), 3_000)
                .await
                .unwrap()
                .2
                .unwrap()
        };
        assert!(!res.is_campaign_finished);
        assert_eq!(res.next_scene_id, *target);
        assert!(res.next_window.is_some());
    }

    // Now finale window MUST be open and playable!
    let open_finale = storage
        .get_open_window(&campaign.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(open_finale.scene_id, finale_id);

    // Finale turn 1: no finish_campaign call, so the finale stays open.
    coordinator
        .submit_action(&campaign.id, UserId(1), "срываю ритуал".into(), 20, 4_000)
        .await
        .unwrap();
    let (_, _, res) = coordinator
        .confirm_and_roll_now(&campaign.id, UserId(1), 5_000)
        .await
        .unwrap();
    let res = res.unwrap();
    assert!(!res.is_campaign_finished);
    assert_eq!(res.next_window.as_ref().unwrap().scene_id, finale_id);
    assert!(
        storage
            .get_open_window(&campaign.id)
            .await
            .unwrap()
            .is_some()
    );

    let hero = storage
        .list_characters(&campaign.id)
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.owner == UserId(1))
        .unwrap();
    assert_eq!(hero.hp_current, i32::from(hero.hp_max) - 3);
    assert!(hero.conditions.contains(&Condition::Poisoned));
    assert!(res.state_changes.iter().any(|s| s.contains("(-3)")));
    assert!(res.state_changes.iter().any(|s| s.contains("Отравлен")));

    // Finale turn 2: finish_campaign closes the campaign and keeps the
    // master's epilogue as the narration.
    coordinator
        .submit_action(&campaign.id, UserId(1), "добиваю ритуал".into(), 30, 6_000)
        .await
        .unwrap();
    let (_, _, res) = coordinator
        .confirm_and_roll_now(&campaign.id, UserId(1), 7_000)
        .await
        .unwrap();
    let res = res.unwrap();
    assert!(res.is_campaign_finished);
    assert!(res.next_window.is_none());
    assert!(
        storage
            .get_open_window(&campaign.id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(res.narration.contains("Алтарь разрушен, ученики спасены"));
    let final_summary = storage
        .get_latest_episode_summary(&campaign.id)
        .await
        .unwrap()
        .unwrap();
    assert!(final_summary.entries.iter().any(|entry| {
        entry.status == EpistemicStatus::ObservedFact
            && entry.text == "Алтарь разрушен, ученики спасены."
    }));
    assert_eq!(llm.remaining(), 0);

    // Starting a second oneshot in the SAME chat after finale must succeed
    // while keeping the finished campaign's history intact.
    let (second_campaign, second_window) = coordinator
        .start_oneshot(-999, None, UserId(1), WindowPreset::Standard12h, 8_000)
        .await
        .unwrap();
    assert_ne!(second_campaign.id, campaign.id);
    assert_eq!(second_window.status, WindowStatus::Open);
    assert_eq!(
        storage
            .get_campaign_by_chat(-999)
            .await
            .unwrap()
            .unwrap()
            .id,
        second_campaign.id
    );
    assert!(storage.get_campaign(&campaign.id).await.unwrap().is_some());
}

#[tokio::test]
async fn sweep_expired_windows_isolates_campaign_failures() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let scenario = starter_oneshot_ashen_dawn();

    // An empty mock queue makes every LLM call for campaign A fail immediately
    // without touching the network, while campaign B resolves via vote path.
    let broken_llm = Arc::new(MockLlmProvider::new(Vec::new()));
    let coordinator =
        TurnCoordinator::new(storage.clone(), broken_llm, "mock-dm".to_string(), scenario);

    let (campaign_a, mut window_a) = coordinator
        .start_oneshot(-2001, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();
    window_a.slots.insert(
        UserId(1),
        PlayerSlotState::ActionRecorded {
            text: "Осматриваю ворота".to_string(),
            source_message_id: 1,
            stakes: None,
            confirmed: true,
            locked_roll: None,
            ready: true,
            action_rev: 1,
            stakes_message_id: None,
        },
    );
    window_a.deadline_ms = 1;
    coordinator.storage.upsert_window(&window_a).await.unwrap();

    let (campaign_b, mut window_b) = coordinator
        .start_oneshot(-2002, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();
    window_b.scene_id = "west-arch".to_string();
    window_b.kind = WindowKind::Vote;
    window_b.vote = Some(VoteWindowState {
        prompt: "Куда двигаться?".into(),
        options: coordinator.scenario.scenes[&SceneId("west-arch".into())]
            .edges
            .iter()
            .map(|edge| VoteOption {
                id: edge.to.0.clone(),
                label: edge.label.clone(),
                hint: edge.hint.clone(),
            })
            .collect(),
        votes: BTreeMap::new(),
        tie_breaker: TieBreaker::CaptainThenRandom,
        extended_once: false,
        resolved_winner: None,
    });
    window_b.deadline_ms = 1;
    coordinator.storage.upsert_window(&window_b).await.unwrap();

    // The sweep must survive campaign A's LLM failure and still close B.
    let results = coordinator.sweep_expired_windows(1_000_000).await.unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].campaign_id, campaign_b.id);
    assert_eq!(results[0].next_scene_id, "west-arch");

    // A rolled back to Open; B closed and reopened its vote window.
    assert!(
        coordinator
            .storage
            .get_open_window(&campaign_a.id)
            .await
            .unwrap()
            .is_some()
    );
    let next_b = coordinator
        .storage
        .get_open_window(&campaign_b.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next_b.scene_id, "west-arch");
    assert_eq!(next_b.kind, WindowKind::Vote);
}

#[tokio::test]
async fn expired_empty_action_window_closes_without_llm_or_next_window() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let scenario = starter_oneshot_ashen_dawn();
    let llm = Arc::new(MockLlmProvider::new(Vec::new()));
    let coordinator = TurnCoordinator::new(
        storage.clone(),
        llm.clone(),
        "mock-dm".to_string(),
        scenario,
    );

    let (campaign, mut window) = coordinator
        .start_oneshot(-2010, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();
    window.deadline_ms = 1;
    storage.upsert_window(&window).await.unwrap();

    let results = coordinator.sweep_expired_windows(1_000_000).await.unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].campaign_id, campaign.id);
    assert!(results[0].next_window.is_none());
    assert!(!results[0].is_campaign_finished);
    assert!(results[0].narration.contains("паузу"));
    assert!(
        llm.recorded_requests().is_empty(),
        "empty action window must not invoke LLM"
    );
    assert!(
        storage
            .get_open_window(&campaign.id)
            .await
            .unwrap()
            .is_none(),
        "empty action window must stay closed"
    );
}

#[tokio::test]
async fn mark_chat_left_closes_open_windows_and_prevents_sweep_llm_calls() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let scenario = starter_oneshot_ashen_dawn();
    let llm = Arc::new(MockLlmProvider::new(Vec::new()));
    let coordinator = TurnCoordinator::new(
        storage.clone(),
        llm.clone(),
        "mock-dm".to_string(),
        scenario,
    );

    let chat_id = -2020;
    storage
        .upsert_bot_chat(chat_id, "supergroup", Some("Kicked Group"), "active", 1_000)
        .await
        .unwrap();
    let (campaign, mut window) = coordinator
        .start_oneshot(chat_id, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();
    window.slots.insert(
        UserId(1),
        PlayerSlotState::ActionRecorded {
            text: "Атакую стражника".to_string(),
            source_message_id: 2,
            stakes: None,
            confirmed: true,
            locked_roll: None,
            ready: true,
            action_rev: 1,
            stakes_message_id: None,
        },
    );
    window.deadline_ms = 1;
    storage.upsert_window(&window).await.unwrap();
    storage
        .enqueue_pending_delivery(&dnd_storage::PendingDelivery {
            id: "pending-kicked-1".to_string(),
            campaign_id: campaign.id.clone(),
            chat_id,
            thread_id: None,
            payload_json: serde_json::json!({}),
            attempts: 0,
            next_attempt_at_ms: 0,
            sent_parts: 0,
        })
        .await
        .unwrap();

    storage.mark_chat_left(chat_id).await.unwrap();

    assert!(
        storage
            .get_open_window(&campaign.id)
            .await
            .unwrap()
            .is_none()
    );
    let closed = storage
        .get_last_closed_window(&campaign.id)
        .await
        .unwrap()
        .expect("closed window must remain readable from JSON");
    assert_eq!(closed.status, WindowStatus::Closed);
    assert!(closed.version > window.version);
    assert_eq!(
        storage
            .list_due_deliveries(1_000_000, 10, 20)
            .await
            .unwrap()
            .len(),
        0
    );
    let results = coordinator.sweep_expired_windows(1_000_000).await.unwrap();
    assert_eq!(results.len(), 0);
    assert_eq!(llm.recorded_requests().len(), 0);
}

#[tokio::test]
async fn episode_summary_carries_forward_prior_facts_and_deduplicates() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let llm = Arc::new(MockLlmProvider::new(vec![
        resp_tools(vec![tool_call(
            "e1",
            "record_epistemic_entry",
            json!({
                "status": "observed_fact",
                "text": "У слуги татуировка ворона с седьмым пером"
            }),
        )]),
        resp_text("Первое окно закрыто."),
        resp_tools(vec![
            tool_call(
                "e2",
                "record_epistemic_entry",
                json!({
                    "status": "observed_fact",
                    "text": "  У СЛУГИ ТАТУИРОВКА ВОРОНА С СЕДЬМЫМ ПЕРОМ  "
                }),
            ),
            tool_call(
                "e3",
                "record_epistemic_entry",
                json!({
                    "status": "observed_fact",
                    "text": "Герои нашли медальон культа"
                }),
            ),
        ]),
        resp_text("Второе окно закрыто."),
    ]));
    let coordinator = TurnCoordinator::new(
        storage.clone(),
        llm,
        "mock".to_string(),
        starter_oneshot_ashen_dawn(),
    );
    let (campaign, _) = coordinator
        .start_oneshot(-1234, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();

    coordinator
        .close_and_resolve_window(&campaign.id, 2_000)
        .await
        .unwrap();
    let summary = coordinator
        .storage
        .get_latest_episode_summary(&campaign.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(summary.episode_number, 1);
    assert_eq!(summary.entries.len(), 1);

    coordinator
        .close_and_resolve_window(&campaign.id, 4_000)
        .await
        .unwrap();
    let summary = coordinator
        .storage
        .get_latest_episode_summary(&campaign.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(summary.episode_number, 2);
    let normalized: Vec<String> = summary
        .entries
        .iter()
        .map(|entry| entry.text.trim().to_lowercase())
        .collect();
    assert_eq!(
        normalized
            .iter()
            .filter(|text| *text == "у слуги татуировка ворона с седьмым пером")
            .count(),
        1,
        "the repeated fact must collapse into one entry"
    );
    assert!(normalized.contains(&"герои нашли медальон культа".to_string()));

    // The carry-forward cap keeps at most MAX_SUMMARY_ENTRIES entries.
    let many: Vec<EpistemicEntry> = (0..40)
        .map(|i| {
            EpistemicEntry::new(
                format!("id-{i}"),
                campaign.id.clone(),
                EpistemicStatus::ObservedFact,
                format!("факт {i}"),
                TurnNumber(1),
            )
        })
        .collect();
    let merged = merge_summary_entries(Vec::new(), many);
    assert_eq!(merged.len(), MAX_SUMMARY_ENTRIES);
    assert_eq!(merged.last().unwrap().text, "факт 39");
}

async fn oneshot_at_route_vote(
    llm: Arc<MockLlmProvider>,
    multiple_players: bool,
) -> (TurnCoordinator, Campaign) {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let coordinator = TurnCoordinator::new(
        storage.clone(),
        llm,
        "mock".to_owned(),
        starter_oneshot_ashen_dawn(),
    );
    let owner = UserId(1);
    let mut members = BTreeMap::from([(owner, CampaignRole::Owner)]);
    if multiple_players {
        members.insert(UserId(2), CampaignRole::Player);
    }
    let slots = members
        .keys()
        .map(|&user| (user, PlayerSlotState::Pending))
        .collect();
    let campaign = Campaign {
        id: CampaignId("route-vote".into()),
        telegram_chat_id: -311,
        telegram_thread_id: None,
        name: "Проверка развилки".into(),
        settings: CampaignSettings {
            ruleset: RulesetKind::RulesLite,
            combat_mode: CombatMode::TheaterOfTheMind,
            turn_trigger: TurnTriggerMode::Explicit,
            locale: Locale::Ru,
            show_en_terms_hint: false,
            window_preset: WindowPreset::Standard12h,
            campaign_mode: dnd_domain::model::CampaignMode::Oneshot,
            tone: dnd_domain::model::CampaignTone::Classic,
        },
        owner,
        members,
        turn: TurnNumber(1),
        version: 1,
        initiative_order: Vec::new(),
        active_character: None,
    };
    storage.upsert_campaign(&campaign).await.unwrap();
    let vote = VoteWindowState {
        prompt: "Куда двигаться?".into(),
        options: coordinator.scenario.scenes[&SceneId("west-arch".into())]
            .edges
            .iter()
            .map(|edge| VoteOption {
                id: edge.to.0.clone(),
                label: edge.label.clone(),
                hint: edge.hint.clone(),
            })
            .collect(),
        votes: BTreeMap::new(),
        tie_breaker: TieBreaker::CaptainThenRandom,
        extended_once: false,
        resolved_winner: None,
    };
    coordinator
        .open_window(
            &campaign.id,
            "west-arch".into(),
            WindowKind::Vote,
            slots,
            Some(vote),
            1_000,
            60_000,
        )
        .await
        .unwrap();
    (coordinator, campaign)
}

#[tokio::test]
async fn route_vote_uses_the_players_choice_without_asking_the_model() {
    for (route, other_route, tie) in [
        ("ambush", "negotiation", false),
        ("negotiation", "ambush", false),
        ("negotiation", "ambush", true),
    ] {
        let llm = Arc::new(MockLlmProvider::new(vec![resp_tools(vec![tool_call(
            "conflicting",
            "advance_scene",
            json!({ "to": other_route }),
        )])]));
        let (coordinator, campaign) = oneshot_at_route_vote(llm.clone(), tie).await;
        if tie {
            assert!(
                coordinator
                    .cast_vote(&campaign.id, UserId(2), other_route, 1_500)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        let result = coordinator
            .cast_vote(&campaign.id, UserId(1), route, 2_000)
            .await
            .unwrap()
            .unwrap();
        let edge = coordinator.scenario.scenes[&SceneId("west-arch".into())]
            .edges
            .iter()
            .find(|edge| edge.to.0 == route)
            .unwrap();
        let scene = &coordinator.scenario.scenes[&SceneId(route.into())];

        assert_eq!(result.next_scene_id, route);
        let next = result.next_window.unwrap();
        assert_eq!(next.kind, WindowKind::Action);
        assert_eq!(next.scene_id, route);
        assert_eq!(
            result.next_scene_intro.as_deref(),
            Some(scene.player_intro.as_str()),
        );
        assert!(!scene.player_intro.contains(scene.prompt_seed.as_str()));
        assert!(result.narration.contains(&edge.label));
        let summary = coordinator
            .storage
            .get_latest_episode_summary(&campaign.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(summary.entries[0].text, result.narration);
        assert!(llm.recorded_requests().is_empty());
        assert_eq!(llm.remaining(), 1);
    }
}

#[tokio::test]
async fn action_narration_cannot_bypass_a_required_route_vote() {
    let llm = Arc::new(MockLlmProvider::new(vec![
        resp_tools(vec![tool_call(
            "bypass",
            "advance_scene",
            json!({ "to": "ambush" }),
        )]),
        resp_text("Вы ещё у арки."),
    ]));
    let (coordinator, campaign) = oneshot_at_route_vote(llm.clone(), false).await;
    let mut window = coordinator
        .storage
        .get_open_window(&campaign.id)
        .await
        .unwrap()
        .unwrap();
    window.kind = WindowKind::Action;
    window.vote = None;
    coordinator.storage.upsert_window(&window).await.unwrap();

    let result = coordinator
        .close_and_resolve_window(&campaign.id, 2_000)
        .await
        .unwrap();
    assert_eq!(result.next_scene_id, "west-arch");
    assert!(result.next_scene_intro.is_none());
    assert_eq!(result.next_window.unwrap().kind, WindowKind::Vote);
    let requests = llm.recorded_requests();
    assert!(requests[1].messages.iter().any(|message| {
        message.role == "tool"
            && message
                .content
                .contains("edge west-arch -> ambush is not allowed")
    }));
}

#[tokio::test]
async fn empty_route_vote_keeps_the_party_at_the_fork() {
    let llm = Arc::new(MockLlmProvider::new(Vec::new()));
    let (coordinator, campaign) = oneshot_at_route_vote(llm.clone(), false).await;
    let deadline = coordinator
        .storage
        .get_open_window(&campaign.id)
        .await
        .unwrap()
        .unwrap()
        .deadline_ms;
    let mut results = coordinator.sweep_expired_windows(deadline).await.unwrap();
    assert_eq!(results.len(), 1);
    let result = results.pop().unwrap();
    assert_eq!(result.next_scene_id, "west-arch");
    assert!(result.next_scene_intro.is_none());
    assert!(result.narration.contains("Маршрут пока не выбран"));
    let next = result.next_window.unwrap();
    assert_eq!(next.scene_id, "west-arch");
    assert_eq!(next.kind, WindowKind::Vote);
    assert!(next.vote.as_ref().unwrap().votes.is_empty());
    let before = coordinator
        .storage
        .get_latest_episode_summary(&campaign.id)
        .await
        .unwrap();
    assert!(
        before
            .as_ref()
            .is_none_or(|summary| summary.entries.is_empty())
    );
    let repeated = coordinator
        .sweep_expired_windows(next.deadline_ms)
        .await
        .unwrap();
    assert_eq!(repeated.len(), 1);
    assert_eq!(repeated[0].next_scene_id, "west-arch");
    assert!(repeated[0].next_window.is_none());
    assert_eq!(
        coordinator
            .storage
            .get_latest_episode_summary(&campaign.id)
            .await
            .unwrap(),
        before
    );
    assert!(llm.recorded_requests().is_empty());
}

/// Legacy one-player smoke test. Use `scripts/playtest.py` for full party reports.
#[tokio::test]
#[ignore = "calls a live LLM endpoint"]
async fn live_llm_oneshot_smoke() {
    let api_key = std::env::var("LLM_API_KEY").expect("LLM_API_KEY must be set");
    let base_url = std::env::var("LLM_BASE_URL").unwrap_or_else(|_| {
        "https://ironscribe-gemini-proxy.luzlol17.workers.dev/v1beta/openai/".to_string()
    });
    let model =
        std::env::var("LLM_MODEL").unwrap_or_else(|_| "gemini-flash-lite-latest".to_string());

    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();

    let llm = Arc::new(
        dnd_ai::openai::OpenAiCompatibleProvider::new(dnd_ai::openai::OpenAiConfig {
            base_url,
            api_key: api_key.into(),
            allow_private_urls: true,
            timeout_secs: 60,
            proxy_url: std::env::var("HTTP_PROXY").ok().filter(|s| !s.is_empty()),
        })
        .expect("build live LLM provider"),
    );
    let scenario = starter_oneshot_ashen_dawn();
    let coordinator = TurnCoordinator::new(storage.clone(), llm, model, scenario);

    let (campaign, first_window) = coordinator
        .start_oneshot(-777_001, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .expect("start_oneshot");
    println!(
        "=== LIVE SMOKE: started {} (scene: {}) ===",
        campaign.name, first_window.scene_id
    );

    let actions = [
        "Бросаюсь на слугу с татуировкой ворона, пытаясь выхватить медальон!",
        "Пробираюсь к дозорному и пытаюсь незаметно стащить связку ключей.",
        "Ныряю сквозь ядовитый дым к алтарю, выхватываю печать культа и опрокидываю жаровню!",
        "Добиваю ритуал и спасаю учеников!",
    ];
    let mut step = 0_usize;
    let mut now = 2_000_u64;

    loop {
        let Some(window) = storage.get_open_window(&campaign.id).await.unwrap() else {
            break;
        };
        assert!(step < 8, "too many scenes without reaching finale");
        let res = if window.kind == WindowKind::Vote {
            let opt = window
                .vote
                .as_ref()
                .and_then(|v| v.options.first())
                .expect("vote options")
                .id
                .clone();
            println!("\n--- VOTE ({}) -> picking {} ---", window.scene_id, opt);
            coordinator
                .cast_vote(&campaign.id, UserId(1), &opt, now)
                .await
                .expect("cast_vote")
                .expect("vote resolution")
        } else {
            let text = actions[step.min(actions.len() - 1)].to_string();
            println!("\n--- ACTION ({}) -> {} ---", window.scene_id, text);
            coordinator
                .submit_action(
                    &campaign.id,
                    UserId(1),
                    text,
                    i64::try_from(step).unwrap_or(0) + 1,
                    now,
                )
                .await
                .expect("submit_action");
            now += 1_000;
            coordinator
                .confirm_and_roll_now(&campaign.id, UserId(1), now)
                .await
                .expect("confirm_and_roll_now")
                .2
                .expect("action resolution")
        };
        println!("Narration: {}", res.narration);
        println!("Rolls: {:?}", res.roll_summaries);
        println!("State changes: {:?}", res.state_changes);
        step += 1;
        now += 1_000;
        if res.is_campaign_finished {
            println!("\n=== LIVE SMOKE FINISHED CLEANLY in {step} steps ===");
            break;
        }
        // Pace requests to stay safely under Gemini Free Tier 15 RPM limit.
        tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    }
}

async fn clock_events(storage: &SqliteStorage, campaign_id: &CampaignId) -> Vec<(u8, u8)> {
    storage
        .list_events(campaign_id, 0, 500)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|recorded| match recorded.event {
            GameEvent::ClockAdvanced {
                new_value,
                max_value,
                ..
            } => Some((new_value, max_value)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn ritual_clock_advances_once_per_turn_and_persists_across_turns() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let clock = starter_oneshot_ashen_dawn().front;
    let name = clock.name.clone();
    let max = clock.max;
    assert!(max >= 3);
    let mut responses: Vec<CompletionResponse> = Vec::new();
    for turn in 1..=max {
        responses.push(resp_tools(vec![tool_call(
            &format!("p{turn}"),
            "propose_stakes",
            json!({
                "understood_intent": "Действие героя",
                "formula": "1d20+2",
                "dc": 10,
                "failure_cost": "Шум выдает героев патрулю",
                "safe_fallback": "Остаться в тени"
            }),
        )]));
        let mut calls = vec![tool_call(
            &format!("clk{turn}"),
            "advance_clock",
            json!({ "reason": "Герои подняли шум" }),
        )];
        if turn == 2 {
            calls.push(tool_call(
                "clk-dup",
                "advance_clock",
                json!({ "reason": "Повторный тик в том же ходу" }),
            ));
        }
        responses.push(resp_tools(calls));
        responses.push(resp_text("Патруль слышит шум и сворачивает к героям."));
    }
    let llm = Arc::new(MockLlmProvider::new(responses));
    let coordinator = TurnCoordinator::new(
        storage.clone(),
        llm.clone(),
        "mock".to_string(),
        starter_oneshot_ashen_dawn(),
    );
    let (campaign, _) = coordinator
        .start_oneshot(-1327, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();

    let (clock, current) = coordinator
        .current_clock_state(&campaign.id, &coordinator.scenario)
        .await
        .unwrap()
        .expect("starter scenario has a front clock");
    assert_eq!(clock.name, name);
    assert_eq!(current, 0);
    assert_eq!(clock_events(&storage, &campaign.id).await, []);

    coordinator
        .submit_action(&campaign.id, UserId(1), "тихо иду к арке".into(), 11, 2_000)
        .await
        .unwrap();
    let resolution = coordinator
        .confirm_and_roll_now(&campaign.id, UserId(1), 3_000)
        .await
        .unwrap()
        .2
        .unwrap();
    assert!(resolution.state_changes.iter().any(|change| {
        change.starts_with(&format!(
            "{}: 0 -> 1/{max}",
            dnd_domain::scenario::format_clock_label(&name)
        ))
    }));
    assert_eq!(clock_events(&storage, &campaign.id).await, vec![(1, max)]);

    coordinator
        .submit_action(
            &campaign.id,
            UserId(1),
            "крадусь за патрулем".into(),
            12,
            4_000,
        )
        .await
        .unwrap();
    coordinator
        .confirm_and_roll_now(&campaign.id, UserId(1), 5_000)
        .await
        .unwrap()
        .2
        .unwrap();
    assert_eq!(
        clock_events(&storage, &campaign.id).await,
        vec![(1, max), (2, max)]
    );
    assert!(llm.recorded_requests().iter().any(|request| {
        request.messages.iter().any(|message| {
            message.role == "system"
                && message
                    .content
                    .contains(&format!("Часы угрозы «{name}»: 1/{max}"))
        })
    }));

    let mut finale_window = coordinator
        .storage
        .get_open_window(&campaign.id)
        .await
        .unwrap()
        .unwrap();
    finale_window.scene_id = "finale".to_string();
    finale_window.kind = WindowKind::Action;
    finale_window.vote = None;
    coordinator
        .storage
        .upsert_window(&finale_window)
        .await
        .unwrap();

    for turn in 3..=max {
        coordinator
            .submit_action(
                &campaign.id,
                UserId(1),
                "продолжаю внутри финала".into(),
                i64::from(turn) + 10,
                6_000 + u64::from(turn) * 1_000,
            )
            .await
            .unwrap();
        let resolution = coordinator
            .confirm_and_roll_now(&campaign.id, UserId(1), 7_000 + u64::from(turn) * 1_000)
            .await
            .unwrap()
            .2
            .unwrap();
        if turn < max {
            assert!(!resolution.is_campaign_finished);
        } else {
            assert!(resolution.is_campaign_finished);
            assert!(resolution.next_window.is_none());
        }
    }
    let expected: Vec<(u8, u8)> = (1..=max).map(|value| (value, max)).collect();
    assert_eq!(clock_events(&storage, &campaign.id).await, expected);
    assert_eq!(llm.remaining(), 0);
}

#[tokio::test]
async fn question_reply_answers_without_consuming_action_slot() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let llm = Arc::new(MockLlmProvider::new(vec![resp_tools(vec![tool_call(
        "q1",
        "answer_question",
        json!({ "answer": "У моста стоят двое дозорных с фонарями." }),
    )])]));
    let coordinator = TurnCoordinator::new(
        storage.clone(),
        llm,
        "mock".to_string(),
        starter_oneshot_ashen_dawn(),
    );
    let (campaign, _) = coordinator
        .start_oneshot(-2112, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();
    assert_eq!(campaign.settings.ruleset, RulesetKind::RulesLite);

    let outcome = coordinator
        .submit_action(
            &campaign.id,
            UserId(1),
            "Сколько стражников у моста?".into(),
            101,
            2_000,
        )
        .await
        .unwrap();
    assert_eq!(
        outcome,
        SubmitOutcome::QuestionAnswered {
            answer: "У моста стоят двое дозорных с фонарями.".to_owned()
        }
    );
    let open = storage
        .get_open_window(&campaign.id)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        open.slots.get(&UserId(1)),
        Some(PlayerSlotState::Pending)
    ));
}

#[test]
fn stakes_formula_computed_by_engine_from_hero_sheet_and_ruleset() {
    let ruleset = create_ruleset(RulesetKind::RulesLite);
    let hero = build_pregen(
        PregenArchetype::Fighter,
        CharacterId("c-hero".into()),
        CampaignId("camp-hero".into()),
        UserId(1),
    );
    let expected_athletics = ruleset.build_d20_formula(
        ruleset.skill_modifier(&hero, Skill::Athletics),
        Advantage::Normal,
    );
    let args = json!({
        "understood_intent": "Выбить дверь плечом",
        "check_label": "Атлетика",
        "skill": "athletics",
        "ability": "str",
        "formula": "1d20+99",
        "dc": 13,
        "failure_cost": "Шум привлечет охрану",
        "safe_fallback": "Осмотреть замок"
    });
    let proposal = parse_stakes(&args, 10, ruleset.as_ref(), Some(&hero), &[], None);
    assert_eq!(
        proposal.formula.map(|f| f.to_string()).as_deref(),
        Some(expected_athletics.as_str())
    );

    let no_roll = parse_stakes(
        &json!({
            "understood_intent": "Открыть незапертую дверь",
            "check_label": null,
            "ability": null,
            "skill": null,
            "formula": null,
            "dc": null,
            "failure_cost": "",
            "safe_fallback": ""
        }),
        11,
        ruleset.as_ref(),
        Some(&hero),
        &[],
        None,
    );
    assert!(no_roll.formula.is_none());
    assert!(no_roll.dc.is_none());

    let no_dc = parse_stakes(
        &json!({
            "understood_intent": "Осмотреть комнату",
            "check_label": "Внимание",
            "ability": "wis",
            "skill": "perception",
            "dc": null,
            "failure_cost": "",
            "safe_fallback": ""
        }),
        12,
        ruleset.as_ref(),
        Some(&hero),
        &[],
        None,
    );
    assert!(no_dc.formula.is_none());
    assert!(no_dc.dc.is_none());
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn zero_hp_applies_unconscious_and_healing_removes_it() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let llm = Arc::new(MockLlmProvider::new(vec![
        resp_tools(vec![tool_call(
            "p1",
            "propose_stakes",
            json!({
                "understood_intent": "Принять удар",
                "formula": "1d20+2",
                "dc": 10,
                "failure_cost": "Потерять сознание",
                "safe_fallback": "Укрыться"
            }),
        )]),
        resp_tools(vec![tool_call(
            "p1b",
            "propose_stakes",
            json!({
                "understood_intent": "Прикрыть фланг",
                "formula": null,
                "dc": null,
                "failure_cost": "",
                "safe_fallback": ""
            }),
        )]),
        resp_tools(vec![tool_call(
            "hp1",
            "change_hp",
            json!({ "user_id": 1, "delta": -30 }),
        )]),
        resp_text("Удар сбивает героя с ног."),
        resp_tools(vec![tool_call(
            "p2",
            "propose_stakes",
            json!({
                "understood_intent": "Подать зелье лечения союзнику",
                "formula": null,
                "dc": null,
                "failure_cost": "",
                "safe_fallback": ""
            }),
        )]),
        resp_tools(vec![tool_call(
            "hp2",
            "change_hp",
            json!({ "user_id": 1, "delta": 5 }),
        )]),
        resp_text("Герой приходит в себя."),
    ]));
    let coordinator = TurnCoordinator::new(
        storage.clone(),
        llm,
        "mock".to_string(),
        starter_oneshot_ashen_dawn(),
    );
    let (campaign, _) = coordinator
        .start_oneshot(-2120, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();
    coordinator
        .join_with_pregen(&campaign.id, UserId(2), PregenArchetype::Cleric)
        .await
        .unwrap();

    coordinator
        .submit_action(&campaign.id, UserId(1), "принимаю удар".into(), 1, 2_000)
        .await
        .unwrap();
    coordinator
        .confirm_and_roll_now(&campaign.id, UserId(1), 2_500)
        .await
        .unwrap();
    coordinator
        .submit_action(&campaign.id, UserId(2), "прикрываю фланг".into(), 2, 2_600)
        .await
        .unwrap();
    let res1 = coordinator
        .confirm_and_roll_now(&campaign.id, UserId(2), 3_000)
        .await
        .unwrap()
        .2
        .unwrap();
    let hero_down = storage
        .list_characters(&campaign.id)
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.owner == UserId(1))
        .unwrap();
    assert_eq!(hero_down.hp_current, 0);
    assert!(hero_down.conditions.contains(&Condition::Unconscious));
    assert!(
        res1.state_changes
            .iter()
            .any(|s| s.contains("без сознания"))
    );
    let story1 = res1.public_story.as_ref().expect("public_story on 0 HP");
    assert!(
        story1
            .lines
            .iter()
            .chain(&story1.mechanics)
            .any(|s| s.contains("Без сознания")),
        "{story1:?}"
    );
    match coordinator
        .submit_action(&campaign.id, UserId(1), "встаю сам".into(), 3, 3_500)
        .await
        .unwrap()
    {
        SubmitOutcome::QuestionAnswered { answer } => assert!(answer.contains("без сознания")),
        other @ SubmitOutcome::ActionRecorded { .. } => {
            panic!("expected unconscious guard, got {other:?}")
        }
    }

    coordinator
        .submit_action(
            &campaign.id,
            UserId(2),
            "зелье лечения союзнику".into(),
            4,
            4_000,
        )
        .await
        .unwrap();
    let res2 = coordinator
        .confirm_and_roll_now(&campaign.id, UserId(2), 5_000)
        .await
        .unwrap()
        .2
        .unwrap();
    let hero_up = storage
        .list_characters(&campaign.id)
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.owner == UserId(1))
        .unwrap();
    assert_eq!(hero_up.hp_current, 5);
    assert!(!hero_up.conditions.contains(&Condition::Unconscious));
    assert!(
        res2.state_changes
            .iter()
            .any(|s| s.contains("приходит в сознание"))
    );
    let story2 = res2
        .public_story
        .as_ref()
        .expect("public_story on heal from 0 HP");
    assert!(
        story2
            .lines
            .iter()
            .chain(&story2.mechanics)
            .any(|s| s.contains("снято состояние «Без сознания»")),
        "{story2:?}"
    );
    assert!(matches!(
        res2.next_window
            .as_ref()
            .and_then(|w| w.slots.get(&UserId(1))),
        Some(PlayerSlotState::Pending)
    ));
}

#[tokio::test]
async fn join_with_pregen_allows_switching_class_before_first_action_only() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let llm = Arc::new(MockLlmProvider::new(vec![resp_tools(vec![tool_call(
        "p1",
        "propose_stakes",
        json!({
            "understood_intent": "Осмотреть зал",
            "dc": null,
            "failure_cost": "",
            "safe_fallback": ""
        }),
    )])]));
    let coordinator = TurnCoordinator::new(
        storage.clone(),
        llm,
        "mock".to_string(),
        starter_oneshot_ashen_dawn(),
    );
    let (campaign, _) = coordinator
        .start_oneshot(-2323, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();
    let initial = storage
        .list_characters(&campaign.id)
        .await
        .unwrap()
        .remove(0);

    let switched = coordinator
        .join_with_pregen(&campaign.id, UserId(1), PregenArchetype::Wizard)
        .await
        .unwrap();
    assert_eq!(switched.id, initial.id);
    assert_ne!(switched.name, initial.name);

    coordinator
        .submit_action(&campaign.id, UserId(1), "осматриваю зал".into(), 50, 2_000)
        .await
        .unwrap();

    let locked = coordinator
        .join_with_pregen(&campaign.id, UserId(1), PregenArchetype::Rogue)
        .await
        .unwrap();
    assert_eq!(locked.name, switched.name);
}

#[tokio::test]
async fn dm_narrations_persisted_and_passed_to_next_turn_prompt() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let long_narration = format!("{} — конец", "А".repeat(900));
    let llm = Arc::new(MockLlmProvider::new(vec![
        resp_tools(vec![tool_call(
            "p1",
            "propose_stakes",
            json!({
                "understood_intent": "Осмотреть таверну",
                "dc": null,
                "failure_cost": "",
                "safe_fallback": ""
            }),
        )]),
        resp_text(&long_narration),
        resp_tools(vec![tool_call(
            "p2",
            "propose_stakes",
            json!({
                "understood_intent": "Подойти к стойке",
                "dc": null,
                "failure_cost": "",
                "safe_fallback": ""
            }),
        )]),
        resp_text("Трактирщик хмуро кивает в сторону доков."),
    ]));
    let coordinator = TurnCoordinator::new(
        storage.clone(),
        llm.clone(),
        "mock".to_string(),
        starter_oneshot_ashen_dawn(),
    );
    let (campaign, _) = coordinator
        .start_oneshot(-1818, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();

    coordinator
        .submit_action(&campaign.id, UserId(1), "осматриваю зал".into(), 10, 2_000)
        .await
        .unwrap();
    coordinator
        .confirm_and_roll_now(&campaign.id, UserId(1), 3_000)
        .await
        .unwrap();

    let narrations = coordinator
        .recent_dm_narrations(&campaign.id, 3)
        .await
        .unwrap();
    assert_eq!(narrations.len(), 1);
    assert_eq!(narrations[0].chars().count(), 800);
    assert!(narrations[0].ends_with("..."));

    coordinator
        .submit_action(
            &campaign.id,
            UserId(1),
            "подхожу к стойке".into(),
            11,
            4_000,
        )
        .await
        .unwrap();
    coordinator
        .confirm_and_roll_now(&campaign.id, UserId(1), 5_000)
        .await
        .unwrap();

    let requests = llm.recorded_requests();
    assert!(!requests[3].messages[0].content.contains("ААА"));
    let ref_msg = &requests[3].messages[1].content;
    assert!(ref_msg.contains("Фрагмент предыдущего ответа мастера"));
    assert!(ref_msg.contains("ААА"));
}

#[tokio::test]
async fn vote_window_reply_answers_question_without_consuming_vote() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let llm = Arc::new(MockLlmProvider::new(vec![resp_tools(vec![tool_call(
        "a1",
        "answer_question",
        json!({ "answer": "На мосту дежурят двое стражников с фонарями." }),
    )])]));
    let coordinator = TurnCoordinator::new(
        storage.clone(),
        llm.clone(),
        "mock".to_string(),
        starter_oneshot_ashen_dawn(),
    );
    let (campaign, mut window) = coordinator
        .start_oneshot(-1515, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();
    window.kind = WindowKind::Vote;
    window.vote = Some(VoteWindowState {
        prompt: "Куда идти?".into(),
        options: vec![
            VoteOption {
                id: "dock_alley".into(),
                label: "Переулок".into(),
                hint: None,
            },
            VoteOption {
                id: "bridge_talk".into(),
                label: "Мост".into(),
                hint: None,
            },
        ],
        votes: BTreeMap::new(),
        tie_breaker: TieBreaker::CaptainThenRandom,
        extended_once: false,
        resolved_winner: None,
    });
    storage.upsert_window(&window).await.unwrap();

    let outcome = coordinator
        .submit_action(
            &campaign.id,
            UserId(1),
            "Сколько стражников на мосту?".into(),
            20,
            2_000,
        )
        .await
        .unwrap();
    match outcome {
        SubmitOutcome::QuestionAnswered { answer } => {
            assert!(answer.contains("двое стражников"));
        }
        SubmitOutcome::ActionRecorded { .. } => {
            panic!("vote window reply must not record an action");
        }
    }
    let open = storage
        .get_open_window(&campaign.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(open.kind, WindowKind::Vote);
    assert!(open.vote.unwrap().votes.is_empty());
    let requests = llm.recorded_requests();
    assert_eq!(requests[0].tools.len(), 1);
    assert_eq!(requests[0].tools[0].name, "answer_question");
}

#[tokio::test]
async fn multiplayer_three_heroes_prompt_and_digest_include_hero_names() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let llm = Arc::new(MockLlmProvider::new(vec![
        resp_tools(vec![tool_call(
            "p1",
            "propose_stakes",
            json!({
                "understood_intent": "Осмотреть зал",
                "dc": null,
                "failure_cost": "",
                "safe_fallback": ""
            }),
        )]),
        resp_tools(vec![tool_call(
            "p2",
            "propose_stakes",
            json!({
                "understood_intent": "Прислушаться у двери",
                "dc": null,
                "failure_cost": "",
                "safe_fallback": ""
            }),
        )]),
        resp_tools(vec![tool_call(
            "p3",
            "propose_stakes",
            json!({
                "understood_intent": "Осмотреть стойку",
                "dc": null,
                "failure_cost": "",
                "safe_fallback": ""
            }),
        )]),
        resp_text("Торин замечает следы, Лира слышит шаги, а Бран находит записку."),
    ]));
    let coordinator = TurnCoordinator::new(
        storage.clone(),
        llm.clone(),
        "mock".to_string(),
        starter_oneshot_ashen_dawn(),
    );
    let (campaign, _) = coordinator
        .start_oneshot(-1516, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();
    coordinator
        .join_with_pregen(&campaign.id, UserId(2), PregenArchetype::Rogue)
        .await
        .unwrap();
    coordinator
        .join_with_pregen(&campaign.id, UserId(3), PregenArchetype::Cleric)
        .await
        .unwrap();

    for (uid, msg, text) in [
        (UserId(1), 1, "осматриваю зал"),
        (UserId(2), 2, "слушаю у двери"),
        (UserId(3), 3, "проверяю стойку"),
    ] {
        coordinator
            .submit_action(&campaign.id, uid, text.into(), msg, 2_000)
            .await
            .unwrap();
        let (_, _, res) = coordinator
            .confirm_and_roll_now(&campaign.id, uid, 3_000)
            .await
            .unwrap();
        if uid == UserId(3) {
            assert!(res.is_some());
        } else {
            assert!(res.is_none());
        }
    }

    let chars = storage.list_characters(&campaign.id).await.unwrap();
    let requests = llm.recorded_requests();
    let dm_req = requests.last().unwrap();
    assert!(dm_req.messages[0].content.contains("Правила мультиплеера:"));
    let digest = &dm_req.messages[1].content;
    for sheet in &chars {
        assert!(
            digest.contains(&format!("{} (user_id={})", sheet.name, sheet.owner.0)),
            "digest missing hero {}: {digest}",
            sheet.name
        );
    }
}

fn valid_scenario_payload(title: &str, start_id: &str, start_intro: &str) -> Value {
    json!({
        "title": title,
        "hidden_truth": "Настоящий заказчик тайно подменил цель ради чужой гибели.",
        "catastrophe_outcome": "Если герои пощадят врага, квартал падет к рассвету.",
        "front_clock": {
            "name": "Тревога",
            "max": 4,
            "escalation_steps": ["Шум", "Дозор", "Облава", "Провал"]
        },
        "scenes": [
            {
                "id": start_id,
                "title": "Начальная сцена",
                "is_start": true,
                "is_finale": false,
                "player_intro": start_intro,
                "prompt_seed": "Скрытые мотивы и зацепки старта.",
                "clues": ["Свежие следы"],
                "edges": [
                    { "to": "fork", "label": "Выйти на след", "requires_vote": false }
                ]
            },
            {
                "id": "fork",
                "title": "Развилка",
                "is_start": false,
                "is_finale": false,
                "player_intro": "Дорога расходится на два пути.",
                "prompt_seed": "Засада слева, пост справа.",
                "clues": [],
                "edges": [
                    { "to": "left-way", "label": "Через крыши", "requires_vote": true },
                    { "to": "finale", "label": "Напрямик к цели", "requires_vote": true }
                ]
            },
            {
                "id": "left-way",
                "title": "Крыши",
                "is_start": false,
                "is_finale": false,
                "player_intro": "Черепица скользит от дождя.",
                "prompt_seed": "Можно подслушать заговорщиков.",
                "clues": ["Ключ от чердака"],
                "edges": [
                    { "to": "finale", "label": "Спуститься в зал", "requires_vote": false }
                ]
            },
            {
                "id": "finale",
                "title": "Развязка",
                "is_start": false,
                "is_finale": true,
                "player_intro": "В центре зала стоит подозреваемый.",
                "prompt_seed": "Финальная сцена: поимка, сделка или побег.",
                "clues": [],
                "edges": []
            }
        ]
    })
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn generated_scenarios_are_distinct_isolated_and_survive_restart() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let pitch = |title: &str, setting: &str| {
        resp_tools(vec![tool_call(
            "pitch",
            "propose_premises",
            json!({
                "premises": [{
                    "title_hint": title,
                    "setting": setting,
                    "atmosphere": "ясный день",
                    "conflict": "пропажа",
                    "antagonist": "интриган",
                    "tone": "детектив",
                    "palette": ["звон склянок", "соленый ветер", "теплое дерево"]
                }]
            }),
        )])
    };
    let llm = Arc::new(MockLlmProvider::new(vec![
        pitch("Дело о пропавшем хронометре", "портовая мастерская"),
        resp_tools(vec![tool_call(
            "s1",
            "create_scenario",
            valid_scenario_payload(
                "Дело о пропавшем хронометре",
                "harbor-office",
                "В конторе портового часовщика разбита витрина.",
            ),
        )]),
        pitch("Караван в снежном ущелье", "горный перевал"),
        resp_tools(vec![tool_call(
            "s2",
            "create_scenario",
            valid_scenario_payload(
                "Караван в снежном ущелье",
                "snow-pass",
                "Сани застряли у обвала, вдалеке воют волки.",
            ),
        )]),
    ]));
    let coordinator = TurnCoordinator::new(
        storage.clone(),
        llm,
        "mock".to_string(),
        starter_oneshot_ashen_dawn(),
    );

    let (c1, w1) = coordinator
        .start_oneshot_with_mode(
            -3101,
            None,
            UserId(1),
            WindowPreset::Standard12h,
            OneshotMode::Generated {
                theme: Some("детектив в порту"),
            },
            1_000,
        )
        .await
        .unwrap();
    let (c2, w2) = coordinator
        .start_oneshot_with_mode(
            -3102,
            None,
            UserId(2),
            WindowPreset::Standard12h,
            OneshotMode::Generated {
                theme: Some("выживание в горах"),
            },
            2_000,
        )
        .await
        .unwrap();

    assert_ne!(c1.name, c2.name);
    assert_eq!(w1.scene_id, "harbor-office");
    assert_eq!(w2.scene_id, "snow-pass");

    // Simulate process restart with a fresh TurnCoordinator on the same storage.
    let restarted = TurnCoordinator::new(
        storage.clone(),
        Arc::new(MockLlmProvider::new(vec![])),
        "mock".to_string(),
        starter_oneshot_ashen_dawn(),
    );
    let s1 = restarted.scenario_for_campaign(&c1.id).await.unwrap();
    let s2 = restarted.scenario_for_campaign(&c2.id).await.unwrap();
    assert_eq!(s1.title, "Дело о пропавшем хронометре");
    assert_eq!(s2.title, "Караван в снежном ущелье");
    assert!(s1.concept.is_some());
    assert_eq!(
        storage
            .list_recent_chat_scenarios(-3101, 5)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_ne!(s1.id, s2.id);
    assert_eq!(s1.version, 1);
    assert_eq!(
        restarted
            .scene_intro_for_campaign(&c1.id, "harbor-office")
            .await
            .unwrap()
            .1,
        "В конторе портового часовщика разбита витрина."
    );
}

#[tokio::test]
async fn invalid_graph_and_llm_failure_preserve_active_campaign() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let invalid_payload = json!({
        "title": "Битый граф",
        "front_clock": { "name": "Часы", "max": 4, "escalation_steps": ["1", "2", "3", "4"] },
        "scenes": [
            {
                "id": "a", "title": "A", "is_start": true, "is_finale": false,
                "player_intro": "i", "prompt_seed": "s", "clues": [],
                "edges": [{ "to": "missing", "label": "куда-то", "requires_vote": false }]
            },
            {
                "id": "b", "title": "B", "is_start": false, "is_finale": false,
                "player_intro": "i", "prompt_seed": "s", "clues": [], "edges": []
            },
            {
                "id": "c", "title": "C", "is_start": false, "is_finale": false,
                "player_intro": "i", "prompt_seed": "s", "clues": [], "edges": []
            },
            {
                "id": "d", "title": "D", "is_start": false, "is_finale": true,
                "player_intro": "i", "prompt_seed": "s", "clues": [], "edges": []
            }
        ]
    });
    // Pitch + three invalid attempts -> ScenarioGenerationFailed; then empty queue -> Llm error.
    let llm = Arc::new(MockLlmProvider::new(vec![
        resp_text("skip pitch"),
        resp_tools(vec![tool_call(
            "bad1",
            "create_scenario",
            invalid_payload.clone(),
        )]),
        resp_tools(vec![tool_call(
            "bad2",
            "create_scenario",
            invalid_payload.clone(),
        )]),
        resp_tools(vec![tool_call("bad3", "create_scenario", invalid_payload)]),
    ]));
    let coordinator = TurnCoordinator::new(
        storage.clone(),
        llm,
        "mock".to_string(),
        starter_oneshot_ashen_dawn(),
    );
    let (active, window) = coordinator
        .start_oneshot(-3103, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();

    let invalid_err = coordinator
        .replace_oneshot_with_mode(
            -3103,
            None,
            UserId(1),
            &active.id,
            &window.id,
            OneshotMode::Generated {
                theme: Some("детектив"),
            },
            2_000,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        invalid_err,
        EngineError::ScenarioGenerationFailed(_)
    ));

    let llm_err = coordinator
        .replace_oneshot_with_mode(
            -3103,
            None,
            UserId(1),
            &active.id,
            &window.id,
            OneshotMode::Generated { theme: None },
            3_000,
        )
        .await
        .unwrap_err();
    assert!(matches!(llm_err, EngineError::Llm(_)));

    // Active campaign and open window remain completely untouched!
    let still_active = storage.get_campaign_by_chat(-3103).await.unwrap().unwrap();
    assert_eq!(still_active.id, active.id);
    let still_open = storage.get_open_window(&active.id).await.unwrap().unwrap();
    assert_eq!(still_open.id, window.id);
}

#[tokio::test]
async fn duplicate_in_flight_generation_is_rejected_without_extra_campaign() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let coordinator = TurnCoordinator::new(
        storage.clone(),
        Arc::new(MockLlmProvider::new(vec![])),
        "mock".to_string(),
        starter_oneshot_ashen_dawn(),
    );
    let _hold = coordinator.acquire_generation_guard(-3104).unwrap();
    let err = coordinator
        .start_oneshot_with_mode(
            -3104,
            None,
            UserId(1),
            WindowPreset::Standard12h,
            OneshotMode::Generated { theme: None },
            1_000,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, EngineError::ScenarioGenerationInProgress));
    assert!(storage.get_campaign_by_chat(-3104).await.unwrap().is_none());
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn chekhov_gun_leverage_pinned_summary_and_hook_validation() {
    // 1. Pinned unresolved leads survive 35+ regular summary entries.
    let cid = CampaignId("camp-hooks".into());
    let mut lead = EpistemicEntry::new(
        "gate-code",
        cid.clone(),
        EpistemicStatus::ObservedFact,
        "Код шлюза: 4815",
        TurnNumber(1),
    );
    lead.kind = EntryKind::Intel;
    lead.hook_id = Some("gate-code".into());
    lead.pinned = true;

    let mut filler = Vec::new();
    for i in 0..35 {
        filler.push(EpistemicEntry::new(
            format!("f-{i}"),
            cid.clone(),
            EpistemicStatus::ObservedFact,
            format!("Обычный факт #{i}"),
            TurnNumber(2),
        ));
    }
    let merged = merge_summary_entries(vec![lead], filler);
    assert!(
        merged.iter().any(|e| e.id == "gate-code" && !e.resolved),
        "pinned unresolved lead must survive FIFO cap"
    );

    // 2. Cross-party leverage applies Advantage / DC delta only when source exists.
    let ruleset = create_ruleset(RulesetKind::RulesLite);
    let hero_a = build_pregen(
        PregenArchetype::Fighter,
        CharacterId("c1".into()),
        cid.clone(),
        UserId(1),
    );
    let mut hero_b = build_pregen(
        PregenArchetype::Rogue,
        CharacterId("c2".into()),
        cid.clone(),
        UserId(2),
    );
    let mut keycard = Item::new("Шифр-ключ", 1, Some("Код 4815 от шлюза".into()));
    keycard.is_key = true;
    hero_b.inventory.push(keycard);
    let party = vec![hero_a.clone(), hero_b];

    let with_valid_lev = parse_stakes(
        &json!({
            "understood_intent": "Взломать панель шлюза",
            "check_label": "Интеллект",
            "ability": "int",
            "dc": 15,
            "leverage": { "source": "Шифр-ключ", "effect": "dc_minus", "dc_delta": 3 },
            "failure_cost": "Шум",
            "safe_fallback": "Отступить"
        }),
        10,
        ruleset.as_ref(),
        Some(&hero_a),
        &party,
        None,
    );
    assert_eq!(with_valid_lev.dc, Some(12));
    assert!(
        with_valid_lev
            .leverage_label
            .as_deref()
            .is_some_and(|l| l.contains("-3 к DC"))
    );

    let with_fake_lev = parse_stakes(
        &json!({
            "understood_intent": "Взломать панель шлюза",
            "check_label": "Интеллект",
            "ability": "int",
            "dc": 15,
            "leverage": { "source": "Несуществующий лазер", "effect": "auto_success" },
            "failure_cost": "Шум",
            "safe_fallback": "Отступить"
        }),
        11,
        ruleset.as_ref(),
        Some(&hero_a),
        &party,
        None,
    );
    assert_eq!(with_fake_lev.dc, Some(15));
    assert!(with_fake_lev.leverage_label.is_none());

    // 3. Story hook validator rejects backwards payoff_scene (unreachable from setup_scene).
    let mut broken = starter_oneshot_ashen_dawn();
    broken.story_hooks.push(StoryHook {
        id: "backwards-hook".into(),
        kind: HookKind::Item,
        title: "Невозможная улика".into(),
        setup_scene: Some(SceneId("mill-finale".into())),
        pregen_archetype: None,
        setup_hint: "В финале".into(),
        payoff_scenes: vec![SceneId("tavern".into())],
        payoff_effect: "Срабатывает в таверне".into(),
        fallback_note: "Нет".into(),
    });
    assert!(broken.validate_generated().is_err());

    // 4. Hook bypassed by branch is classified as BypassedByBranch.
    let starter = starter_oneshot_ashen_dawn();
    let states = compute_story_hook_states(&starter, "bridge", &party, &[], None);
    assert_eq!(
        states.get("raven-seal"),
        Some(&StoryHookStatus::BypassedByBranch)
    );
}

#[tokio::test]
#[ignore = "calls live LLM endpoint; run via scripts/smoke-llm.sh or cargo test -- --ignored"]
async fn live_llm_generate_scenario_smoke() {
    let api_key = std::env::var("LLM_API_KEY").expect("LLM_API_KEY must be set");
    let base_url = std::env::var("LLM_BASE_URL").unwrap_or_else(|_| {
        "https://ironscribe-gemini-proxy.luzlol17.workers.dev/v1beta/openai/".to_string()
    });
    let model = std::env::var("LLM_MODEL_DM")
        .or_else(|_| std::env::var("LLM_MODEL"))
        .unwrap_or_else(|_| "gemini-4-helium".to_string());
    let dm_effort = std::env::var("LLM_REASONING_EFFORT").ok();
    let builder_effort = std::env::var("LLM_REASONING_EFFORT_BUILDER")
        .ok()
        .or_else(|| Some("low".to_string()));
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let llm = Arc::new(
        dnd_ai::openai::OpenAiCompatibleProvider::new(dnd_ai::openai::OpenAiConfig {
            base_url,
            api_key: api_key.into(),
            allow_private_urls: true,
            timeout_secs: 90,
            proxy_url: std::env::var("HTTP_PROXY").ok().filter(|s| !s.is_empty()),
        })
        .expect("build live LLM provider"),
    );
    let coordinator =
        TurnCoordinator::new(storage.clone(), llm, model, starter_oneshot_ashen_dawn())
            .with_dm_reasoning_effort(dm_effort)
            .with_builder_reasoning_effort(builder_effort);
    let chat_id = -999_001;
    let mut titles = HashSet::new();
    for idx in 0..5u64 {
        let generated = coordinator
            .generate_scenario(chat_id, None)
            .await
            .expect("live LLM should generate a valid scenario");
        let prev = storage.get_campaign_by_chat(chat_id).await.unwrap();
        let prev_win = if let Some(ref c) = prev {
            storage.get_open_window(&c.id).await.unwrap()
        } else {
            None
        };
        let (_campaign, _window) = coordinator
            .create_oneshot(
                chat_id,
                None,
                UserId(1),
                WindowPreset::Standard12h,
                &generated,
                10_000 + idx * 1_000,
                prev.as_ref(),
                prev_win.as_ref(),
                dnd_domain::model::CampaignTone::Classic,
            )
            .await
            .expect("persist generated scenario");
        let palette = generated
            .concept
            .as_ref()
            .map(|c| c.palette.join(", "))
            .unwrap_or_default();
        let hooks_str: Vec<String> = generated
            .story_hooks
            .iter()
            .map(|h| format!("{}({})", h.id, h.title))
            .collect();
        eprintln!(
            "RUN #{}: «{}» ({} scenes, clock={}/{}, pregens={}, hooks={}) | hooks=[{}] | palette=[{}]",
            idx + 1,
            generated.title,
            generated.scenes.len(),
            generated.front.name,
            generated.front.max,
            generated.pregens.len(),
            generated.story_hooks.len(),
            hooks_str.join("; "),
            palette
        );
        assert!(generated.validate_generated().is_ok());
        assert!(
            !generated.story_hooks.is_empty(),
            "generated scenario must include story_hooks"
        );
        assert!(
            titles.insert(generated.title.clone()),
            "duplicate title generated: {}",
            generated.title
        );
    }
}

#[tokio::test]
async fn safe_fallback_bypasses_roll_and_reaches_dm_digest() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let llm = Arc::new(MockLlmProvider::new(vec![
        resp_tools(vec![tool_call(
            "t1",
            "propose_stakes",
            json!({
                "understood_intent": "Прыгнуть через пролом",
                "check_label": "Атлетика",
                "ability": "str",
                "skill": "athletics",
                "dc": 14,
                "failure_cost": "Сорваться и потерять 4 HP",
                "safe_fallback": "Обойти пролом по балке (медленнее, но безопасно)"
            }),
        )]),
        resp_text("Вы осторожно обходите пролом по балке без потерь."),
    ]));
    let coordinator = TurnCoordinator::new(
        storage.clone(),
        llm.clone(),
        "mock".into(),
        starter_oneshot_ashen_dawn(),
    );
    let (campaign, _window) = coordinator
        .start_oneshot(-4101, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();
    let outcome = coordinator
        .submit_action(&campaign.id, UserId(1), "Прыгаю".into(), 10, 2_000)
        .await
        .unwrap();
    let SubmitOutcome::ActionRecorded { stakes, .. } = outcome else {
        panic!("expected ActionRecorded");
    };
    assert!(stakes.formula_breakdown.is_some());

    let (fb, resolution) = coordinator
        .choose_safe_fallback(&campaign.id, UserId(1), 3_000)
        .await
        .unwrap();
    assert!(fb.contains("балке"));
    let res = resolution.expect("window should resolve on safe fallback");
    assert!(res.roll_summaries.iter().any(|s| s.contains("безопасный")));
    let recorded = llm.recorded_requests();
    let dm_req = recorded.last().expect("dm request");
    assert!(
        dm_req
            .messages
            .iter()
            .any(|m| m.content.contains("ВЫБРАН БЕЗОПАСНЫЙ ВАРИАНТ БЕЗ БРОСКА"))
    );
}

#[tokio::test]
async fn dm_loop_error_rolls_back_buffered_hp_mutations() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    // Step 1: propose_stakes; Step 2: change_hp(-5); Step 3: queue exhausted -> LlmError!
    let llm = Arc::new(MockLlmProvider::new(vec![
        resp_tools(vec![tool_call(
            "t1",
            "propose_stakes",
            json!({
                "understood_intent": "Атаковать",
                "dc": null
            }),
        )]),
        resp_tools(vec![tool_call(
            "t2",
            "change_hp",
            json!({ "user_id": 1, "delta": -5 }),
        )]),
    ]));
    let coordinator = TurnCoordinator::new(
        storage.clone(),
        llm,
        "mock".into(),
        starter_oneshot_ashen_dawn(),
    );
    let (campaign, _window) = coordinator
        .start_oneshot(-4102, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();
    let hp_before = storage
        .list_characters(&campaign.id)
        .await
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
        .hp_current;

    coordinator
        .submit_action(&campaign.id, UserId(1), "Бью".into(), 11, 2_000)
        .await
        .unwrap();
    let err = coordinator
        .confirm_and_roll_now(&campaign.id, UserId(1), 3_000)
        .await;
    assert!(err.is_err(), "expected LLM error when mock queue ends");

    let hp_after = storage
        .list_characters(&campaign.id)
        .await
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
        .hp_current;
    assert_eq!(hp_after, hp_before, "buffered HP must not persist on error");
    let open_win = storage
        .get_open_window(&campaign.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(open_win.status, WindowStatus::Open);
}

#[test]
fn starter_oneshot_passes_validate_generated_and_poisoned_gives_disadvantage() {
    let starter = starter_oneshot_ashen_dawn();
    assert!(
        starter.validate_generated().is_ok(),
        "starter oneshot hooks/graph must pass validate_generated: {:?}",
        starter.validate_generated()
    );
    let ruleset = create_ruleset(RulesetKind::RulesLite);
    let mut hero = build_pregen(
        PregenArchetype::Rogue,
        CharacterId("c-poison".into()),
        CampaignId("camp-p".into()),
        UserId(7),
    );
    hero.conditions.push(Condition::Poisoned);
    let stakes = parse_stakes(
        &json!({
            "understood_intent": "Крадусь",
            "check_label": "Скрытность",
            "ability": "dex",
            "skill": "stealth",
            "dc": 13,
            "failure_cost": "Заметят",
            "safe_fallback": "Ждать"
        }),
        1,
        ruleset.as_ref(),
        Some(&hero),
        &[hero.clone()],
        None,
    );
    let formula_str = stakes.formula.unwrap().to_string();
    assert!(
        formula_str.contains("2d20kl1"),
        "Poisoned must produce disadvantage formula, got {formula_str}"
    );
    assert!(
        stakes
            .formula_breakdown
            .as_deref()
            .unwrap_or("")
            .contains("помеха"),
        "formula_breakdown must explain disadvantage"
    );
}

#[tokio::test]
async fn fake_auto_success_leverage_forces_roll_and_router_miss_errors() {
    let ruleset = create_ruleset(RulesetKind::RulesLite);
    let hero = build_pregen(
        PregenArchetype::Fighter,
        CharacterId("c-fake".into()),
        CampaignId("camp-f".into()),
        UserId(1),
    );
    // Unverified auto_success leverage with dc: null must NOT grant free auto-success.
    let stakes = parse_stakes(
        &json!({
            "understood_intent": "Открыть дверь",
            "dc": null,
            "leverage": { "source": "Несуществующий пропуск", "effect": "auto_success" }
        }),
        1,
        ruleset.as_ref(),
        Some(&hero),
        std::slice::from_ref(&hero),
        None,
    );
    assert_eq!(stakes.dc, Some(13));
    assert!(stakes.requires_roll());
    assert!(stakes.leverage_label.is_none());

    // Missing propose_stakes tool call twice must return Err, never free auto-success.
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let llm = Arc::new(MockLlmProvider::new(vec![
        resp_text("понял, без инструмента"),
        resp_text("все еще без инструмента"),
    ]));
    let coordinator =
        TurnCoordinator::new(storage, llm, "mock".into(), starter_oneshot_ashen_dawn());
    let (campaign, _) = coordinator
        .start_oneshot(-9100, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();
    let res = coordinator
        .submit_action(&campaign.id, UserId(1), "ломаю дверь".into(), 50, 2_000)
        .await;
    assert!(res.is_err());
}

#[tokio::test]
async fn stale_closing_reclaim_poisoned_fallback_and_empty_vote_pause() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let llm = Arc::new(MockLlmProvider::new(Vec::new()));
    let coordinator = TurnCoordinator::new(
        storage.clone(),
        llm,
        "mock".into(),
        starter_oneshot_ashen_dawn(),
    );
    let (_campaign, mut window) = coordinator
        .start_oneshot(-9200, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();
    window
        .record_action(UserId(1), "проверяю замок".into(), 10, None)
        .unwrap();
    window.mark_ready(UserId(1)).unwrap();
    // Simulate wedged Closing window that already failed twice before.
    window.status = WindowStatus::Closing;
    window.closing_started_at_ms = Some(1_000);
    window.deadline_ms = 2_000;
    window.resolve_attempts = MAX_RESOLVE_ATTEMPTS - 1;
    storage.upsert_window(&window).await.unwrap();

    // Still within 5 min lease -> sweeper skips it.
    assert_eq!(
        coordinator
            .sweep_expired_windows(1_000 + CLOSING_LEASE_MS - 1)
            .await
            .unwrap()
            .len(),
        0
    );
    // Past 5 min lease -> sweeper reclaims Closing, hits MAX_RESOLVE_ATTEMPTS -> deterministic fallback closes it!
    let results = coordinator
        .sweep_expired_windows(1_000 + CLOSING_LEASE_MS + 10)
        .await
        .unwrap();
    assert_eq!(results.len(), 1);
    assert!(results[0].narration.contains("зафиксирован"));

    // Second sweep on an already-extended empty vote window must pause instead of looping forever.
    let (camp_v, mut win_v) = coordinator
        .start_oneshot(-9201, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();
    win_v.scene_id = "west-arch".into();
    win_v.kind = WindowKind::Vote;
    win_v.deadline_ms = 2_000;
    win_v.vote = Some(VoteWindowState {
        prompt: "Куда?".into(),
        options: vec![
            VoteOption {
                id: "ambush".into(),
                label: "Ход".into(),
                hint: None,
            },
            VoteOption {
                id: "negotiation".into(),
                label: "Мост".into(),
                hint: None,
            },
        ],
        votes: BTreeMap::new(),
        tie_breaker: TieBreaker::CaptainThenRandom,
        extended_once: true,
        resolved_winner: None,
    });
    storage.upsert_window(&win_v).await.unwrap();
    let paused = coordinator.sweep_expired_windows(5_000).await.unwrap();
    assert_eq!(paused.len(), 1);
    assert!(paused[0].next_window.is_none());
    assert!(storage.get_open_window(&camp_v.id).await.unwrap().is_none());
    // Starting a new oneshot immediately after pause must succeed (no 5-min bogus block!).
    assert!(
        coordinator
            .start_oneshot(-9201, None, UserId(1), WindowPreset::Standard12h, 5_100)
            .await
            .is_ok()
    );
}

#[test]
fn russian_stemming_matches_inflected_leverage_symmetrically_without_false_positives() {
    for (item, source) in [
        ("Жетон стражи", "жетоном"),
        ("Шифр архива", "шифром"),
        ("Ключ от склада", "ключом от склада"),
        ("Карта катакомб", "картой"),
        ("Длинный меч", "длинным мечом"),
        ("Код доступа", "кодом"),
    ] {
        let needle = source.to_lowercase();
        let stems = significant_stems(&needle);
        assert!(
            text_matches_source(item, &needle, &stems),
            "expected '{source}' to match '{item}' (stems={stems:?})"
        );
    }
    let false_needle = "страх";
    let false_stems = significant_stems(false_needle);
    assert!(
        !text_matches_source("Странная записка", false_needle, &false_stems),
        "'страх' must NOT match 'Странная записка'"
    );
}

#[test]
fn actions_digest_never_prints_auto_success_when_dc_present_and_unrolled() {
    let scenario = starter_oneshot_ashen_dawn();
    let mut w = ActionWindow {
        id: WindowId("w-unrolled".into()),
        campaign_id: CampaignId("c-unrolled".into()),
        scene_id: "gatehouse".into(),
        kind: WindowKind::Action,
        status: WindowStatus::Closing,
        opens_at_ms: 0,
        deadline_ms: 1000,
        version: 1,
        scoreboard_message_id: None,
        slots: BTreeMap::new(),
        vote: None,
        closing_started_at_ms: Some(900),
        resolve_attempts: 1,
        next_retry_at_ms: None,
        reminded_before_deadline: false,
    };
    w.slots.insert(
        UserId(1),
        PlayerSlotState::ActionRecorded {
            text: "Ломаю дверь".into(),
            source_message_id: 5,
            stakes: Some(Box::new(StakesProposal {
                understood_intent: "Выбить дверь".into(),
                check_label: Some("Атлетика".into()),
                formula: DiceExpression::parse("1d20+2").ok(),
                formula_breakdown: None,
                difficulty_label: Some("Средняя".into()),
                dc: Some(13),
                failure_cost: "Шум привлечет стражу".into(),
                safe_fallback: String::new(),
                message_id: Some(5),
                leverage_label: None,
                leverage_hook_id: None,
                is_save: false,
                chosen_branch: StakesChoice::RiskyRoll,
            })),
            confirmed: false,
            locked_roll: None,
            ready: false,
            action_rev: 1,
            stakes_message_id: None,
        },
    );
    let digest = TurnCoordinator::actions_digest(&scenario, &w, &[]);
    assert!(
        !digest.contains("автоуспех"),
        "unrolled DC check must NEVER say автоуспех: {digest}"
    );
    assert!(digest.contains("Бросок не сделан"));
}

#[tokio::test]
async fn stale_window_id_cannot_close_next_window_and_paused_campaign_resumes() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let llm = Arc::new(MockLlmProvider::new(vec![CompletionResponse {
        text: Some("Вы осматриваете двор и двигаетесь дальше.".into()),
        tool_calls: Vec::new(),
        finish_reason: Some("stop".into()),
        input_tokens: 10,
        output_tokens: 10,
        cached_tokens: 0,
        reasoning_tokens: 0,
    }]));
    let coordinator = TurnCoordinator::new(
        storage.clone(),
        llm,
        "mock".into(),
        starter_oneshot_ashen_dawn(),
    );
    let (camp, w1) = coordinator
        .start_oneshot(-9300, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();
    // Close W1 legitimately -> opens W2.
    let mut w1_mod = w1.clone();
    w1_mod
        .record_action(UserId(1), "Иду вперед".into(), 10, None)
        .unwrap();
    w1_mod.mark_ready(UserId(1)).unwrap();
    storage.upsert_window(&w1_mod).await.unwrap();
    let res = coordinator
        .close_and_resolve_window_for(&camp.id, &w1.id, 2_000)
        .await
        .unwrap();
    let w2 = res.next_window.expect("W2 opened");
    assert!(res.outbox_delivery_id.is_some());

    // Stale caller trying to close W1 MUST fail with NoOpenWindow and leave W2 Open!
    assert!(matches!(
        coordinator
            .close_and_resolve_window_for(&camp.id, &w1.id, 3_000)
            .await
            .unwrap_err(),
        EngineError::NoOpenWindow
    ));
    let still_w2 = storage.get_open_window(&camp.id).await.unwrap().unwrap();
    assert_eq!(still_w2.id, w2.id);
    assert_eq!(still_w2.status, WindowStatus::Open);

    // Let W2 expire empty -> pauses campaign (no open window).
    let paused = coordinator
        .sweep_expired_windows(w2.deadline_ms + 1_000)
        .await
        .unwrap();
    assert_eq!(paused.len(), 1);
    assert!(storage.get_open_window(&camp.id).await.unwrap().is_none());

    // /resume reopens the paused campaign with a fresh open window!
    let catchup = coordinator
        .resume_player_catchup(&camp.id, UserId(1))
        .await
        .unwrap();
    assert!(catchup.contains("снято с паузы"));
    let reopened = storage.get_open_window(&camp.id).await.unwrap().unwrap();
    assert_eq!(reopened.status, WindowStatus::Open);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn three_consecutive_empty_vote_deadlines_preserve_scene_memory_and_threat() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let llm = Arc::new(MockLlmProvider::new(Vec::new()));
    let coordinator = TurnCoordinator::new(
        storage.clone(),
        llm.clone(),
        "mock".into(),
        starter_oneshot_ashen_dawn(),
    );
    let (campaign, mut vote_win) = coordinator
        .start_oneshot(-9350, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();
    vote_win.scene_id = "west-arch".into();
    vote_win.kind = WindowKind::Vote;
    vote_win.deadline_ms = 2_000;
    vote_win.vote = Some(dnd_domain::window::VoteWindowState {
        prompt: "Куда идти?".into(),
        options: vec![
            dnd_domain::window::VoteOption {
                id: "dock".into(),
                label: "К пристани".into(),
                hint: None,
            },
            dnd_domain::window::VoteOption {
                id: "crypt".into(),
                label: "К склепу".into(),
                hint: None,
            },
        ],
        votes: BTreeMap::new(),
        tie_breaker: dnd_domain::window::TieBreaker::CaptainThenRandom,
        extended_once: false,
        resolved_winner: None,
    });
    storage.upsert_window(&vote_win).await.unwrap();
    let mut proj_init = coordinator
        .load_or_init_projection(&campaign.id, &starter_oneshot_ashen_dawn(), "west-arch")
        .await
        .unwrap();
    proj_init.current_scene_id = "west-arch".into();
    storage
        .upsert_campaign_projection(&campaign.id, &proj_init, 1_000)
        .await
        .unwrap();
    let proj_before = storage.get_campaign_projection(&campaign.id).await.unwrap();
    let summary_before = storage
        .get_latest_episode_summary(&campaign.id)
        .await
        .unwrap();

    // Deadline 1: auto-extends once without changing scene/memory/threat or calling LLM.
    let mut r1 = coordinator
        .sweep_expired_windows(vote_win.deadline_ms + 1)
        .await
        .unwrap();
    assert_eq!(r1.len(), 1);
    let w2 = r1.pop().unwrap().next_window.expect("extended vote window");
    assert_eq!(w2.scene_id, "west-arch");
    assert_eq!(w2.kind, WindowKind::Vote);
    assert!(w2.vote.as_ref().unwrap().extended_once);

    // Deadline 2: pauses cleanly with atomic outbox delivery and zero scene/clock drift.
    let r2 = coordinator
        .sweep_expired_windows(w2.deadline_ms + 1)
        .await
        .unwrap();
    assert_eq!(r2.len(), 1);
    assert!(r2[0].next_window.is_none());
    assert!(r2[0].outbox_delivery_id.is_some());
    assert!(
        storage
            .get_open_window(&campaign.id)
            .await
            .unwrap()
            .is_none()
    );

    // Resume + deadline 3: still no invented route, same threat clock and memory.
    let _ = coordinator
        .resume_player_catchup(&campaign.id, UserId(1))
        .await
        .unwrap();
    let mut w3 = storage
        .get_open_window(&campaign.id)
        .await
        .unwrap()
        .unwrap();
    w3.kind = WindowKind::Vote;
    w3.deadline_ms = w2.deadline_ms + 10_000;
    w3.vote = Some(dnd_domain::window::VoteWindowState {
        prompt: "Куда идти?".into(),
        options: vec![dnd_domain::window::VoteOption {
            id: "dock".into(),
            label: "К пристани".into(),
            hint: None,
        }],
        votes: BTreeMap::new(),
        tie_breaker: dnd_domain::window::TieBreaker::CaptainThenRandom,
        extended_once: true,
        resolved_winner: None,
    });
    storage.upsert_window(&w3).await.unwrap();
    let r3 = coordinator
        .sweep_expired_windows(w3.deadline_ms + 1)
        .await
        .unwrap();
    assert_eq!(r3.len(), 1);
    assert_eq!(r3[0].next_scene_id, "west-arch");
    assert!(r3[0].next_window.is_none());

    assert_eq!(
        storage.get_campaign_projection(&campaign.id).await.unwrap(),
        proj_before
    );
    assert_eq!(
        storage
            .get_latest_episode_summary(&campaign.id)
            .await
            .unwrap()
            .map(|s| s.entries)
            .unwrap_or_default(),
        summary_before.map(|s| s.entries).unwrap_or_default()
    );
    assert!(llm.recorded_requests().is_empty());
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn turn_resolution_persists_public_turn_record_without_gm_secrets() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let mut scenario = starter_oneshot_ashen_dawn();
    scenario.front.max = 0;
    scenario.story_hooks.clear();
    let secret_marker = "СЕКРЕТНЫЙ_КОД_ДЛЯ_ЛИЧКИ_777";
    let dm_text = "Торин удержал цепь, но фонарь погас.";
    let llm = Arc::new(MockLlmProvider::new(vec![
        resp_tools(vec![
            tool_call(
                "sec1",
                "send_secret",
                json!({
                    "user_id": 1,
                    "title": "Записка под порогом",
                    "body": secret_marker,
                }),
            ),
            tool_call("hp", "change_hp", json!({"user": 1, "delta": -2})),
            tool_call(
                "reward",
                "grant_item",
                json!({"user": 1, "name": "Медный ключ", "quantity": 1}),
            ),
        ]),
        resp_text(dm_text),
        resp_text(r#"{"facts":[0,999],"spotlight":999,"action":999}"#),
    ]));
    let coordinator = TurnCoordinator::new(
        storage.clone(),
        llm.clone(),
        "mock".into(),
        scenario.clone(),
    )
    .with_public_story_model(Some("editor".into()));
    let (camp, _) = coordinator
        .start_oneshot(-9351, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();
    let paused = coordinator
        .join_with_pregen(&camp.id, UserId(2), PregenArchetype::Rogue)
        .await
        .unwrap();
    coordinator
        .pause_player(&camp.id, paused.owner)
        .await
        .unwrap();
    let mut w = storage.get_open_window(&camp.id).await.unwrap().unwrap();
    w.record_action(UserId(1), "Удерживаю цепь".into(), 10, None)
        .unwrap();
    w.mark_ready(UserId(1)).unwrap();
    storage.upsert_window(&w).await.unwrap();
    let res = coordinator
        .close_and_resolve_window_for(&camp.id, &w.id, 2_000)
        .await
        .unwrap();
    let rec_id = res
        .turn_record_id
        .as_deref()
        .expect("turn_record_id must be persisted");
    let rec = storage
        .get_turn_record(rec_id)
        .await
        .unwrap()
        .expect("turn record row");
    let rec_json = serde_json::to_string(&rec).unwrap();
    assert!(rec.public_narration.contains(dm_text));
    assert!(!rec_json.contains(secret_marker));
    for scene in scenario.scenes.values() {
        if !scene.prompt_seed.is_empty() {
            assert!(!rec_json.contains(&scene.prompt_seed));
        }
    }
    assert!(!rec_json.contains(&w.scene_id));
    let requests = llm.recorded_requests();
    let editor = requests.last().unwrap();
    assert_eq!(editor.stage, LlmStage::PublicStory);
    let input = &editor.messages[1].content;
    for private in [
        secret_marker,
        "Записка под порогом",
        "Удерживаю цепь",
        dm_text,
        paused.name.as_str(),
    ] {
        assert!(!input.contains(private), "{private}");
    }
    let story = res.public_story.unwrap();
    assert!(story.lines.iter().any(|line| line.contains("Медный ключ")));
    assert!(
        story.lines.iter().any(|line| line.contains("-2 HP"))
            || story.mechanics.iter().any(|line| line.contains("-2 HP")),
        "{story:?}"
    );
    let delivery = storage
        .list_due_deliveries(200_000, 10, 10)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let replay: WindowResolution = serde_json::from_value(delivery.payload_json).unwrap();
    assert_eq!(replay.public_story.as_ref(), Some(&story));
    assert_eq!(replay.narration, res.narration);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn finale_pyrrhic_records_downed_hero_skips_paused_and_roundtrips_outbox() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let scenario = starter_oneshot_ashen_dawn();
    let dm_text = "Ночь оседает пеплом на руины храма.";
    let llm = Arc::new(MockLlmProvider::new(vec![
        resp_tools(vec![
            tool_call("hp1", "change_hp", json!({ "user": 2, "delta": -50 })),
            tool_call(
                "fin1",
                "finish_campaign",
                json!({
                    "outcome": "pyrrhic",
                    "summary": "Торин разбил печать культа и сорвал ритуал, заплатив тяжелой раной союзника."
                }),
            ),
        ]),
        resp_text(dm_text),
    ]));
    let coordinator = TurnCoordinator::new(storage.clone(), llm, "mock".into(), scenario);

    let (camp, _) = coordinator
        .start_oneshot(-9352, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();
    let downed = coordinator
        .join_with_pregen(&camp.id, UserId(2), PregenArchetype::Cleric)
        .await
        .unwrap();
    let paused = coordinator
        .join_with_pregen(&camp.id, UserId(3), PregenArchetype::Rogue)
        .await
        .unwrap();
    coordinator
        .pause_player(&camp.id, paused.owner)
        .await
        .unwrap();

    let mut w = storage.get_open_window(&camp.id).await.unwrap().unwrap();
    w.scene_id = "finale".into();
    w.record_action(
        UserId(1),
        "Разбиваю печать культа первым ударом.".into(),
        10,
        None,
    )
    .unwrap();
    w.mark_ready(UserId(1)).unwrap();
    storage.upsert_window(&w).await.unwrap();

    let res = coordinator
        .close_and_resolve_window_for(&camp.id, &w.id, 2_000)
        .await
        .unwrap();

    assert!(res.is_campaign_finished);
    assert_eq!(res.finish_outcome.as_deref(), Some("pyrrhic"));
    let summary = res.finale_summary.clone().expect("finale_summary");
    assert!(summary.contains("печать культа"), "{summary}");
    assert!(summary.contains(downed.name.as_str()), "{summary}");
    assert!(summary.contains("0 HP"), "{summary}");
    assert!(!summary.contains(paused.name.as_str()), "{summary}");

    let rec_id = res.turn_record_id.as_deref().expect("turn_record_id");
    let rec = storage
        .get_turn_record(rec_id)
        .await
        .unwrap()
        .expect("turn record");
    assert!(rec.public_narration.contains(dm_text));

    let delivery = storage
        .list_due_deliveries(200_000, 10, 10)
        .await
        .unwrap()
        .pop()
        .expect("pending delivery");
    let replay: WindowResolution = serde_json::from_value(delivery.payload_json).unwrap();
    assert_eq!(replay.finale_summary, res.finale_summary);
    assert_eq!(replay.finish_outcome, res.finish_outcome);
    assert_eq!(replay.narration, res.narration);
    assert_eq!(replay.public_story, res.public_story);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn finale_all_heroes_down_overrides_contradictory_victory_summary() {
    for (chat_id, tone, forced) in [
        (-9353, dnd_domain::model::CampaignTone::Classic, "defeat"),
        (-9354, dnd_domain::model::CampaignTone::Brutal, "tpk"),
    ] {
        let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
        storage.migrate().await.unwrap();
        let scenario = starter_oneshot_ashen_dawn();
        let llm = Arc::new(MockLlmProvider::new(vec![
            resp_tools(vec![
                tool_call(
                    "fin1",
                    "finish_campaign",
                    json!({
                        "outcome": "victory",
                        "summary": "Отряд триумфально победил культ."
                    }),
                ),
                tool_call("hp1", "change_hp", json!({ "user": 1, "delta": -100 })),
            ]),
            resp_text("Пепел оседает на остывшем алтаре."),
        ]));
        let coordinator = TurnCoordinator::new(storage.clone(), llm, "mock".into(), scenario);

        let (camp, _) = coordinator
            .start_oneshot(chat_id, None, UserId(1), WindowPreset::Standard12h, 1_000)
            .await
            .unwrap();
        let mut fresh = storage
            .get_campaign(&camp.id)
            .await
            .unwrap()
            .expect("campaign");
        fresh.settings.tone = tone;
        storage.upsert_campaign(&fresh).await.unwrap();

        let mut w = storage.get_open_window(&camp.id).await.unwrap().unwrap();
        w.scene_id = "finale".into();
        w.record_action(
            UserId(1),
            "Держу печать до последнего вдоха.".into(),
            10,
            None,
        )
        .unwrap();
        w.mark_ready(UserId(1)).unwrap();
        storage.upsert_window(&w).await.unwrap();

        let res = coordinator
            .close_and_resolve_window_for(&camp.id, &w.id, 2_000)
            .await
            .unwrap();

        assert!(res.is_campaign_finished);
        assert_eq!(res.finish_outcome.as_deref(), Some(forced));
        let summary = res.finale_summary.clone().expect("finale_summary");
        assert!(summary.contains("0 HP"), "{summary}");

        let mut checked: Vec<String> = vec![summary];
        if let Some(story) = res.public_story.as_ref() {
            checked.extend(story.lines.iter().cloned());
            checked.extend(story.mechanics.iter().cloned());
        }
        if let Some(ep) = res.summary.as_ref() {
            for entry in &ep.entries {
                checked.push(entry.text.clone());
            }
        }
        for text in &checked {
            assert!(!text.contains("триумфально победил"), "{text}");
        }
    }
}

#[tokio::test]
async fn finale_opus_71_reserves_downed_note_checks_all_outcomes_and_secret_leak() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let scenario = starter_oneshot_ashen_dawn();
    let llm = Arc::new(MockLlmProvider::new(Vec::new()));
    let coordinator = TurnCoordinator::new(storage.clone(), llm, "mock".into(), scenario);
    let (camp, _) = coordinator
        .start_oneshot(-9355, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();
    let mut sheet = storage
        .list_characters(&camp.id)
        .await
        .unwrap()
        .pop()
        .unwrap();
    sheet.name = "Ф\u{0451}дор".to_owned();
    let mut party: BTreeMap<CharacterId, CharacterSheet> = BTreeMap::new();
    party.insert(sheet.id.clone(), sheet);
    let downed: HashSet<UserId> = [UserId(1)].into_iter().collect();

    let long_summary = "Ф\u{0451}дор разбил печать культа, и отряд двинулся к старому маяку среди мокрых скал, а ночь опускалась на порт, и ветер доносил запах соли и гари от затонувших кораблей у самого причала старой верфи, и туман скрывал очертания ут\u{0451}сов у воды.".to_owned();
    assert!(long_summary.chars().count() >= 210);
    let events = vec![(
        GameEvent::CampaignFinished {
            campaign_id: camp.id.clone(),
            outcome: "victory".to_owned(),
            summary: long_summary,
        },
        1u64,
    )];
    let summary = build_finale_summary(&events, false, false, ["", ""], &downed, false, &party);
    assert!(summary.contains("Без сознания (Федор, 0 HP)."), "{summary}");
    assert!(!summary.contains('\u{0451}'), "{summary}");

    let retreat_events = vec![(
        GameEvent::CampaignFinished {
            campaign_id: camp.id.clone(),
            outcome: "retreat".to_owned(),
            summary: "Отряд отступил к причалу.".to_owned(),
        },
        1u64,
    )];
    let retreat = build_finale_summary(
        &retreat_events,
        false,
        false,
        ["", ""],
        &downed,
        true,
        &party,
    );
    assert!(retreat.contains("0 HP"), "{retreat}");

    let leak_events = vec![(
        GameEvent::CampaignFinished {
            campaign_id: camp.id.clone(),
            outcome: "victory".to_owned(),
            summary: "Отряд завершил темный ритуал маяка у воды.".to_owned(),
        },
        1u64,
    )];
    let leaked = build_finale_summary(
        &leak_events,
        false,
        false,
        ["т\u{0451}мный ритуал маяка", ""],
        &HashSet::new(),
        false,
        &party,
    );
    assert!(!leaked.contains("ритуал"), "{leaked}");
    assert!(leaked.contains("Отряд добился победы."), "{leaked}");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn playtest_74_ambiguous_move_clarifies_once_then_proceeds_and_clock_dedup() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let scenario = starter_oneshot_ashen_dawn();
    let llm = Arc::new(MockLlmProvider::new(vec![resp_tools(vec![tool_call(
        "s1",
        "propose_stakes",
        json!({
            "understood_intent": "Свернул в темный ход под стеной",
            "check_label": "Скрытность",
            "ability": "dex",
            "skill": "stealth",
            "is_save": false,
            "difficulty_label": "Умеренная",
            "dc": 11,
            "failure_cost": "Шум поднимет дозор",
            "safe_fallback": "Двигаться осторожно"
        }),
    )])]));
    let coordinator = TurnCoordinator::new(
        storage.clone(),
        llm.clone(),
        "mock".into(),
        scenario.clone(),
    );

    let (camp, _) = coordinator
        .start_oneshot(-9374, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();
    let sheet = coordinator
        .join_with_pregen(&camp.id, UserId(1), PregenArchetype::Rogue)
        .await
        .unwrap();
    let note = sheet.hook_note.expect("hook_note on starter pregen");
    assert!(note.contains("учеников гильдии"), "{note}");
    assert!(!note.contains('\u{0451}'), "{note}");
    assert!(!note.contains('\u{2014}'), "{note}");
    assert!(!note.contains('\u{202f}'), "{note}");

    let west_arch = &scenario.scenes[&SceneId("west-arch".into())];
    let opts = build_vote_options(west_arch, &scenario);
    assert_eq!(opts.len(), 2);
    assert!(opts.iter().all(|o| o.hint.is_some()));

    let mut secret_scenario = scenario.clone();
    secret_scenario.concept = Some(dnd_domain::scenario::ScenarioConcept {
        hidden_truth: "часовых не видно".into(),
        dark_twist_active: true,
        ..Default::default()
    });
    let scrubbed = build_vote_options(west_arch, &secret_scenario);
    assert!(scrubbed[0].hint.is_none());

    let mut w = storage.get_open_window(&camp.id).await.unwrap().unwrap();
    w.scene_id = "west-arch".into();
    storage.upsert_window(&w).await.unwrap();

    // F3: clear destination or substring verb must NOT trigger a clarifying question.
    assert!(detect_ambiguous_move("бегу к мосту", &scenario, "west-arch", None).is_none());
    assert!(detect_ambiguous_move("убью врага", &scenario, "west-arch", None).is_none());
    assert!(
        detect_ambiguous_move("применяю предмет жетон", &scenario, "west-arch", None).is_none()
    );

    let first = coordinator
        .submit_action(&camp.id, UserId(1), "начинаю убегать".into(), 10, 1_500)
        .await
        .unwrap();
    match first {
        SubmitOutcome::QuestionAnswered { answer } => {
            assert!(answer.ends_with('?'), "{answer}");
            assert!(answer.chars().count() <= 160, "{answer}");
        }
        SubmitOutcome::ActionRecorded { .. } => {
            panic!("expected clarifying question, got {first:?}")
        }
    }
    assert!(llm.recorded_requests().is_empty());
    let still_open = storage.get_open_window(&camp.id).await.unwrap().unwrap();
    assert!(matches!(
        still_open.slots.get(&UserId(1)),
        Some(PlayerSlotState::Pending)
    ));

    let second = coordinator
        .submit_action(
            &camp.id,
            UserId(1),
            "Ухожу в темный ход под стеной".into(),
            11,
            1_600,
        )
        .await
        .unwrap();
    assert!(matches!(second, SubmitOutcome::ActionRecorded { .. }));

    let shift_events = vec![(
        GameEvent::ClockAdvanced {
            campaign_id: camp.id.clone(),
            clock_name: "Часы ритуала".into(),
            new_value: 1,
            max_value: 4,
            reason: "Резервная причина".into(),
        },
        2_000,
    )];
    let (shift, is_front) = build_clock_shift(&shift_events, &scenario).expect("clock_shift");
    assert!(is_front);
    assert!(
        shift.contains(&scenario.front.escalation_steps[0]),
        "{shift}"
    );
    let non_front_events = vec![(
        GameEvent::ClockAdvanced {
            campaign_id: camp.id.clone(),
            clock_name: "Таймер моста".into(),
            new_value: 1,
            max_value: 3,
            reason: "Опоры скрипят".into(),
        },
        2_100,
    )];
    let (nf_shift, nf_is_front) =
        build_clock_shift(&non_front_events, &scenario).expect("non-front clock_shift");
    assert!(!nf_is_front);
    assert!(nf_shift.contains("Опоры скрипят"), "{nf_shift}");
    assert!(!nf_shift.contains(&scenario.front.escalation_steps[0]));
    let mut leaked_clock = scenario.clone();
    leaked_clock.concept = Some(dnd_domain::scenario::ScenarioConcept {
        hidden_truth: scenario.front.escalation_steps[0].clone(),
        dark_twist_active: true,
        ..Default::default()
    });
    assert!(build_clock_shift(&shift_events, &leaked_clock).is_none());

    let mut hyp = EpistemicEntry::new(
        "h1",
        camp.id.clone(),
        EpistemicStatus::Hypothesis,
        "Возможно, ловушка.",
        TurnNumber(1),
    );
    hyp.pinned = true;
    let mut resolved = EpistemicEntry::new(
        "r1",
        camp.id.clone(),
        EpistemicStatus::ObservedFact,
        "Старый факт.",
        TurnNumber(1),
    );
    resolved.resolved = true;
    let svc = EpistemicEntry::new(
        "s1",
        camp.id.clone(),
        EpistemicStatus::ObservedFact,
        "[Закрыто: s1] внутренняя пометка",
        TurnNumber(1),
    );
    let f1 = EpistemicEntry::new(
        "f1",
        camp.id.clone(),
        EpistemicStatus::ObservedFact,
        "В нише засада.",
        TurnNumber(1),
    );
    let f2 = EpistemicEntry::new(
        "f2",
        camp.id.clone(),
        EpistemicStatus::ObservedFact,
        "Западный выход завален.",
        TurnNumber(1),
    );
    let f3 = EpistemicEntry::new(
        "f3",
        camp.id.clone(),
        EpistemicStatus::ObservedFact,
        "Лишний третий факт.",
        TurnNumber(1),
    );
    let extracted = extract_choice_facts(&[hyp, resolved, svc, f1, f2, f3], &[], &scenario, true);
    assert_eq!(
        extracted,
        vec![
            "В нише засада.".to_owned(),
            "Западный выход завален.".to_owned(),
        ]
    );
}

#[test]
fn telemetry_helpers_separate_early_and_overdue_closes_and_count_spent_items() {
    let mut slots = std::collections::BTreeMap::new();
    slots.insert(
        UserId(1),
        PlayerSlotState::ActionRecorded {
            text: "Осмотреть арку".into(),
            stakes: None,
            confirmed: false,
            locked_roll: None,
            ready: false,
            action_rev: 1,
            source_message_id: 1,
            stakes_message_id: None,
        },
    );
    slots.insert(
        UserId(2),
        PlayerSlotState::ActionRecorded {
            text: "Идти вперед".into(),
            stakes: None,
            confirmed: true,
            locked_roll: None,
            ready: true,
            action_rev: 1,
            source_message_id: 2,
            stakes_message_id: None,
        },
    );
    slots.insert(UserId(3), PlayerSlotState::Pending);
    slots.insert(UserId(4), PlayerSlotState::Paused { missed_streak: 2 });
    let mut window = ActionWindow {
        id: WindowId("w-tel".into()),
        campaign_id: CampaignId("c-tel".into()),
        scene_id: "start".into(),
        kind: WindowKind::Action,
        status: WindowStatus::Closing,
        version: 1,
        opens_at_ms: 1_000,
        deadline_ms: 10_000,
        closing_started_at_ms: Some(12_500),
        resolve_attempts: 1,
        next_retry_at_ms: None,
        slots,
        vote: None,
        scoreboard_message_id: None,
        reminded_before_deadline: false,
    };

    assert_eq!(active_party_size_for(&window), 3);
    assert_eq!(overdue_close_lag_for(&window, 12_500, false), None);
    assert_eq!(overdue_close_lag_for(&window, 9_500, true), None);
    assert_eq!(overdue_close_lag_for(&window, 12_500, true), Some(2_500));
    window.resolve_attempts = 2;
    assert_eq!(overdue_close_lag_for(&window, 12_500, true), None);

    assert_eq!(deadline_dropped_slots_for(&window, 12_500, false), 0);
    assert_eq!(deadline_dropped_slots_for(&window, 9_500, true), 0);
    assert_eq!(deadline_dropped_slots_for(&window, 12_500, true), 1);

    let events = vec![
        (
            GameEvent::ItemUsed {
                campaign_id: CampaignId("c-tel".into()),
                character: CharacterId("ch-1".into()),
                item_name: "Факел".into(),
                hook_id: None,
                outcome: "Осветил арку.".into(),
            },
            1_000,
        ),
        (
            GameEvent::ItemRemoved {
                campaign_id: CampaignId("c-tel".into()),
                character: CharacterId("ch-1".into()),
                item: dnd_domain::model::Item {
                    name: "Зелье".into(),
                    quantity: 1,
                    notes: Some("Лечит".into()),
                    is_key: false,
                    hook_id: None,
                    status: dnd_domain::model::ItemStatus::Used,
                },
            },
            1_001,
        ),
        (
            GameEvent::DmNarrated {
                campaign_id: CampaignId("c-tel".into()),
                turn: TurnNumber(1),
                scene_id: "start".into(),
                text: "Тишина.".into(),
            },
            1_002,
        ),
    ];
    assert_eq!(items_spent_count_for(&events), 2);
}

#[tokio::test]
async fn non_combat_scene_bans_empty_turn_and_advances_on_second_window() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let scenario = starter_oneshot_ashen_dawn();
    let max_clock = scenario.front.max;
    let llm = Arc::new(MockLlmProvider::new(vec![
        // Turn 1 router + DM (no tool calls -> would leave state_changes empty)
        resp_tools(vec![tool_call(
            "s1",
            "propose_stakes",
            json!({
                "understood_intent": "Осматриваю зал",
                "ability": "wis",
                "dc": 12,
                "failure_cost": "Потеря времени",
                "safe_fallback": ""
            }),
        )]),
        resp_text("Тишина в таверне."),
        // Turn 2 router + DM (still no advance_scene -> streak >= 1 forces transition)
        resp_tools(vec![tool_call(
            "s2",
            "propose_stakes",
            json!({
                "understood_intent": "Снова расспрашиваю",
                "ability": "cha",
                "dc": 12,
                "failure_cost": "Лишние подозрения",
                "safe_fallback": ""
            }),
        )]),
        resp_text("Гости переглядываются."),
    ]));
    let coordinator = TurnCoordinator::new(storage.clone(), llm, "mock".into(), scenario);
    let (campaign, _) = coordinator
        .start_oneshot(-9501, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();

    coordinator
        .submit_action(&campaign.id, UserId(1), "осматриваю зал".into(), 10, 2_000)
        .await
        .unwrap();
    let res1 = coordinator
        .confirm_and_roll_now(&campaign.id, UserId(1), 3_000)
        .await
        .unwrap()
        .2
        .unwrap();
    assert!(
        !res1.state_changes.is_empty(),
        "rolled turn must never return empty state_changes"
    );
    let proj1 = storage
        .get_campaign_projection(&campaign.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(proj1.scene_window_streak, 1);

    coordinator
        .submit_action(
            &campaign.id,
            UserId(1),
            "снова расспрашиваю".into(),
            11,
            4_000,
        )
        .await
        .unwrap();
    let res2 = coordinator
        .confirm_and_roll_now(&campaign.id, UserId(1), 5_000)
        .await
        .unwrap()
        .2
        .unwrap();
    assert_eq!(
        res2.next_window.as_ref().map(|w| w.scene_id.as_str()),
        Some("west-arch"),
        "second stalled window in tavern must advance along non-vote edge"
    );
    let proj2 = storage
        .get_campaign_projection(&campaign.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(proj2.scene_window_streak, 0);
    assert!(
        proj2.front_clock_current < max_clock,
        "anti-stall must never tick front clock to max"
    );
}

#[tokio::test]
async fn crit_and_boss_phase_two_stagger_enemy_counterattack() {
    let storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());
    storage.migrate().await.unwrap();
    let scenario = starter_oneshot_ashen_dawn();
    let boss = dnd_domain::scenario::CombatEnemy {
        id: "keeper".into(),
        name: "Хранитель алтаря".into(),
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
    let llm = Arc::new(MockLlmProvider::new(vec![
        // Router proposes DC 10 strike
        resp_tools(vec![tool_call(
            "s1",
            "propose_stakes",
            json!({
                "understood_intent": "Бью хранителя",
                "ability": "str",
                "dc": 10,
                "failure_cost": "Ответный удар",
                "safe_fallback": ""
            }),
        )]),
        // DM damages boss into Phase 2 AND attempts enemy_attack in same window
        resp_tools(vec![
            tool_call(
                "d1",
                "damage_enemy",
                json!({ "enemy_id": "keeper", "damage": 16 }),
            ),
            tool_call(
                "a1",
                "enemy_attack",
                json!({ "enemy_id": "keeper", "target_user_id": 1 }),
            ),
        ]),
        resp_text("Удар раскалывает маску хранителя."),
    ]));
    let coordinator = TurnCoordinator::new(storage.clone(), llm, "mock".into(), scenario);
    let (campaign, mut window) = coordinator
        .start_oneshot(-9502, None, UserId(1), WindowPreset::Standard12h, 1_000)
        .await
        .unwrap();
    window.scene_id = "finale".to_owned();
    storage.upsert_window(&window).await.unwrap();
    let mut proj = storage
        .get_campaign_projection(&campaign.id)
        .await
        .unwrap()
        .unwrap();
    proj.current_scene_id = "finale".to_owned();
    proj.active_enemies = vec![boss];
    storage
        .upsert_campaign_projection(&campaign.id, &proj, 1_100)
        .await
        .unwrap();

    let hero_before = storage.list_characters(&campaign.id).await.unwrap()[0].hp_current;
    coordinator
        .submit_action(&campaign.id, UserId(1), "бью хранителя".into(), 10, 2_000)
        .await
        .unwrap();
    let res = coordinator
        .confirm_and_roll_now(&campaign.id, UserId(1), 3_000)
        .await
        .unwrap()
        .2
        .unwrap();
    let hero_after = storage.list_characters(&campaign.id).await.unwrap()[0].hp_current;
    assert_eq!(
        hero_after, hero_before,
        "boss entering phase 2 must not counter-attack in the same window: {:?}",
        res.state_changes
    );
    assert!(
        res.state_changes
            .iter()
            .any(|line| line.contains("ответный удар сорван натиском")),
        "expected stagger note in state_changes: {:?}",
        res.state_changes
    );
}
