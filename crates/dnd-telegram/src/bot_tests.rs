use super::*;
use crate::render::*;
use dnd_domain::window::{ActionWindow, PlayerSlotState, WindowKind, WindowStatus};
use dnd_engine::coordinator::{EngineError, WindowResolution};

async fn capture_stakes_cards(
    listener: tokio::net::TcpListener,
    chat: serde_json::Value,
    reject_html: bool,
) -> Vec<serde_json::Value> {
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

    let mut cards = Vec::new();
    loop {
        let (stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let method = line.split_whitespace().nth(1).unwrap().to_ascii_lowercase();
        let mut content_length = 0;
        loop {
            line.clear();
            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                content_length = value.trim().parse().unwrap();
            }
        }
        let mut bytes = vec![0; content_length];
        reader.read_exact(&mut bytes).await.unwrap();
        let mut done = false;
        let (status, response) = if method.ends_with("/sendmessage") {
            cards.push(serde_json::from_slice(&bytes).unwrap());
            if reject_html && cards.len() == 1 {
                (
                    "400 Bad Request",
                    json!({
                        "ok": false, "error_code": 400, "description": "Bad Request: can't parse entities"
                    }),
                )
            } else {
                done = true;
                (
                    "200 OK",
                    json!({"ok": true, "result": {
                        "message_id": 41, "date": 1, "chat": chat, "text": "Stakes"
                    }}),
                )
            }
        } else if method.ends_with("/editmessagetext") {
            // Telegram won't let a bot edit the player's original message.
            (
                "400 Bad Request",
                json!({
                    "ok": false, "error_code": 400, "description": "Bad Request: message can't be edited"
                }),
            )
        } else {
            assert!(method.ends_with("/setmessagereaction"), "{method}");
            ("200 OK", json!({"ok": true, "result": true}))
        };
        let response = response.to_string();
        let wire = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
            response.len()
        );
        reader.get_mut().write_all(wire.as_bytes()).await.unwrap();
        if done {
            return cards;
        }
    }
}

async fn submit_stakes_over_loopback(
    args: serde_json::Value,
    reject_html: bool,
) -> (Vec<serde_json::Value>, dnd_domain::window::StakesProposal) {
    use dnd_ai::mock::MockLlmProvider;
    use dnd_ai::provider::{CompletionResponse, ToolCall};
    use dnd_storage::sqlite::SqliteStorage;
    use tokio::net::TcpListener;

    let response = CompletionResponse {
        text: None,
        tool_calls: vec![ToolCall {
            id: "stakes".to_owned(),
            name: "propose_stakes".to_owned(),
            arguments: args,
            extra_content: None,
        }],
        finish_reason: None,
        input_tokens: 0,
        output_tokens: 0,
        cached_tokens: 0,
        reasoning_tokens: 0,
    };
    let storage = SqliteStorage::new("sqlite::memory:").await.unwrap();
    storage.migrate().await.unwrap();
    let coordinator = Arc::new(dnd_engine::TurnCoordinator::new(
        Arc::new(storage),
        Arc::new(MockLlmProvider::new(vec![response])),
        "mock".to_owned(),
        dnd_domain::scenario::starter_oneshot_ashen_dawn(),
    ));
    let user = UserId(10);
    let chat = json!({"id": -100, "type": "supergroup", "title": "Test"});
    let (campaign, _) = coordinator
        .start_oneshot(-100, None, user, WindowPreset::LiveEvening15m, now_ms())
        .await
        .unwrap();
    let msg = serde_json::from_value(json!({
        "message_id": 21, "date": 1, "chat": chat, "text": "Перепрыгиваю щель",
        "from": {"id": 10, "is_bot": false, "first_name": "Test"},
        "reply_to_message": {"message_id": 20, "date": 1, "chat": chat, "text": "Перед вами щель.",
            "from": {"id": 123, "is_bot": true, "first_name": "Test Bot"}}
    }))
    .unwrap();
    let metrics = Arc::new(Metrics::new("test", "sqlite"));
    let ctx = Arc::new(BotContext::new(coordinator.clone(), metrics.clone()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let inner = Bot::with_client("123:test", client.clone()).set_api_url(url.parse().unwrap());
    let observer = Arc::new(crate::MetricsRawObserver { metrics });
    let raw = tg_raw::TgRaw::new(client, &url, "123:test", observer);
    let bot = tg_raw::StyledBot::new(inner, raw, Arc::new(crate::IronscribeButtonPolicy))
        .throttle(teloxide::adaptors::throttle::Limits::default());
    let server = tokio::spawn(capture_stakes_cards(listener, chat, reject_html));
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        handle_reply_action(bot, msg, ctx),
    )
    .await
    .unwrap()
    .unwrap();
    let window = coordinator
        .storage
        .get_open_window(&campaign.id)
        .await
        .unwrap()
        .unwrap();
    let Some(PlayerSlotState::ActionRecorded {
        stakes: Some(stakes),
        confirmed: false,
        ..
    }) = window.slots.get(&user)
    else {
        panic!("the stakes should be saved and still await confirmation");
    };
    (server.await.unwrap(), stakes.as_ref().clone())
}

#[tokio::test]
async fn stakes_card_explains_the_choice_in_html_and_plain_text() {
    let intent = "Перепрыгнуть щель";
    let cost = "Потеряете 2 HP и уроните жетон «Дуб & Клен»";
    let safe = "Обойдете щель и потратите время";
    let args = json!({
        "understood_intent": intent,
        "check_label": "Прыжок", "ability": "dex", "dc": 15,
        "failure_cost": cost,
        "safe_fallback": safe,
    });
    for reject_html in [false, true] {
        let (cards, stakes) = submit_stakes_over_loopback(args.clone(), reject_html).await;
        assert_eq!(stakes.failure_cost, cost);
        assert_eq!(stakes.safe_fallback, safe);
        assert_eq!(stakes.dc, Some(15));
        assert!(stakes.requires_roll());
        assert_eq!(cards.len(), if reject_html { 2 } else { 1 });

        let html_request = &cards[0];
        assert_eq!(html_request["parse_mode"], "HTML");
        assert!(
            html_request["text"]
                .as_str()
                .unwrap()
                .contains("Дуб &amp; Клен")
        );
        let delivered = cards.last().unwrap();
        let text = delivered["text"].as_str().unwrap();
        let plain = crate::target::strip_html_tags(text);
        assert!(plain.contains(&format!("Действие: {intent}")));
        assert!(plain.contains(&format!("При провале: {cost}")));
        assert!(plain.contains(&format!("«Безопасно» (без броска): {safe}")));
        assert!(plain.contains("Нажмите «Рискнуть», чтобы бросить кубик."));
        assert!(!plain.contains("не жестче"));
        assert_eq!(delivered["reply_parameters"]["message_id"], 21);
        let buttons = &delivered["reply_markup"]["inline_keyboard"][0];
        assert_eq!(buttons[0]["text"], "🎲 Рискнуть");
        assert_eq!(buttons[1]["text"], "🛡 Безопасно");
        if reject_html {
            assert!(delivered.get("parse_mode").is_none());
            assert!(text.contains(cost));
            assert!(!text.contains("<b>"));
            assert_eq!(delivered["reply_markup"], html_request["reply_markup"]);
        }

        let without_safe_button = format_stakes_card(None, &stakes, false);
        assert!(without_safe_button.contains("При провале:"));
        assert!(!without_safe_button.contains("«Безопасно»"));
    }
}

#[tokio::test]
async fn stakes_card_without_a_roll_asks_for_confirmation_without_a_price() {
    let args = json!({"understood_intent": "Подойти к стойке", "dc": null});
    let (cards, stakes) = submit_stakes_over_loopback(args, false).await;
    assert!(!stakes.requires_roll());
    let card = &cards[0];
    let text = card["text"].as_str().unwrap();
    assert!(text.contains("Нажмите «Подтвердить действие», чтобы выполнить его без броска."));
    assert!(!text.contains("При провале:"));
    assert!(!text.contains("«Рискнуть»"));
    assert_eq!(
        card["reply_markup"]["inline_keyboard"][0][0]["text"],
        "✅ Подтвердить действие"
    );
}

#[test]
fn user_facing_copy_has_no_yo_or_em_dash() {
    for text in [
        WELCOME_GROUP,
        WELCOME_PRIVATE,
        GROUP_JOIN_WELCOME,
        RULES_GUIDE,
    ] {
        assert!(!text.contains('ё'), "found 'ё' in copy: {text}");
        assert!(!text.contains('Ё'), "found 'Ё' in copy: {text}");
        assert!(!text.contains('—'), "found '—' in copy: {text}");
    }
    for quip in GENERATION_PROGRESS_QUIPS {
        assert!(!quip.contains('ё'));
        assert!(!quip.contains('—'));
    }
}

#[test]
fn scene_map_shows_only_the_current_scene() {
    let scenario = dnd_domain::scenario::starter_oneshot_ashen_dawn();
    let map = scene_map(&scenario, Some("tavern".to_owned())).unwrap();
    assert_eq!((map.width, map.height), (12, 10));
    assert_eq!(map.tokens(), []);

    for id in ["west-arch", "ambush", "negotiation", "finale"] {
        let msg = scene_map(&scenario, Some(id.to_owned())).unwrap_err();
        assert_eq!(msg, "Для текущей сцены карта не подготовлена.");
        assert!(!msg.contains("Засада"));
    }
    for id in [None, Some("unknown".to_owned())] {
        assert_eq!(
            scene_map(&scenario, id).unwrap_err(),
            "Не удалось определить текущую сцену. Карта недоступна.",
        );
    }
}

#[test]
fn escape_html_escapes_required_chars() {
    assert_eq!(escape_html("a & b < c > d"), "a &amp; b &lt; c &gt; d");
}

#[test]
fn format_hero_card_renders_class_conditions_stats_and_inventory() {
    let mut sheet = dnd_rules::pregens::build_pregen(
        PregenArchetype::Rogue,
        dnd_domain::model::CharacterId("c-1".into()),
        CampaignId("camp-1".into()),
        UserId(1),
    );
    sheet.conditions.push(Condition::Poisoned);
    let card = format_hero_card(&sheet);
    assert!(card.starts_with("<b>Герой: "));
    assert!(card.contains("Плут, ур. "));
    assert!(card.contains("отравлен"));
    assert!(card.contains("HP "));
    assert!(card.contains("AC "));
    assert!(card.contains("СИЛ "));
    assert!(card.contains("ХАР "));
    assert!(card.contains("Снаряжение: "));
    assert!(!card.contains('ё'));
    assert!(!card.contains('—'));
}

#[test]
fn chunk_respects_utf16_limit_and_preserves_html_tags() {
    let emoji_text = "🎲".repeat(12); // 24 UTF-16 units
    for chunk in chunk_message(&emoji_text, 10) {
        assert!(utf16_len(&chunk) <= 10);
    }
    assert_eq!(chunk_message("", 5), Vec::<String>::new());

    let md = format!(
        "**Важный абзац** {}\n\n*Второй абзац* {}",
        "слово ".repeat(400),
        "текст ".repeat(400)
    );
    let chunks = render_dm_html_chunks(&md, 1000);
    assert!(chunks.len() >= 2);
    for chunk in chunks {
        assert!(utf16_len(&chunk) <= 1000);
        assert_eq!(chunk.matches("<b>").count(), chunk.matches("</b>").count());
        assert_eq!(chunk.matches("<i>").count(), chunk.matches("</i>").count());
    }
}

#[test]
fn render_dm_html_converts_markdown_and_escapes_html() {
    assert_eq!(
        render_dm_html("<script>alert(1)</script>"),
        "&lt;script&gt;alert(1)&lt;/script&gt;"
    );
    assert_eq!(
        render_dm_html("***\n**Эпилог**\n*Так завершается история.*"),
        "\n<b>Эпилог</b>\n<i>Так завершается история.</i>"
    );
    assert_eq!(
        render_dm_html("* пункт списка и `1d20+3` с **кодом**"),
        "* пункт списка и <code>1d20+3</code> с <b>кодом</b>"
    );
    assert_eq!(
        render_dm_html("незакрытый **жирный и *курсив"),
        "незакрытый **жирный и *курсив"
    );
}

#[test]
fn render_dm_html_converts_heading_lines_to_bold() {
    assert_eq!(render_dm_html("### Эпилог"), "<b>Эпилог</b>");
    assert_eq!(
        render_dm_html("# Итог\n## Партия\n### Эпилог & финал"),
        "<b>Итог</b>\n<b>Партия</b>\n<b>Эпилог &amp; финал</b>"
    );
    assert_eq!(
        render_dm_html("## **Важное** заголовок"),
        "<b>Важное заголовок</b>"
    );
}

#[test]
fn transition_has_one_action_invitation_and_uses_rendered_player_intro() {
    let next = ActionWindow {
        id: WindowId("next".into()),
        campaign_id: CampaignId("campaign".into()),
        scene_id: "ambush".into(),
        kind: WindowKind::Action,
        status: dnd_domain::window::WindowStatus::Open,
        opens_at_ms: 1_000,
        deadline_ms: 2_000,
        version: 1,
        scoreboard_message_id: None,
        slots: std::collections::BTreeMap::new(),
        vote: None,
        closing_started_at_ms: None,
        resolve_attempts: 0,
        next_retry_at_ms: None,
        reminded_before_deadline: false,
    };
    let mut result = WindowResolution {
        window_id: WindowId("closed".into()),
        campaign_id: CampaignId("campaign".into()),
        narration: "Вы сворачиваете под арку.\n**Что делаете?**".into(),
        roll_summaries: Vec::new(),
        next_scene_id: next.scene_id.clone(),
        next_window: Some(next),
        is_campaign_finished: false,
        state_changes: Vec::new(),
        next_scene_intro: Some("Впереди **ниша** & лестница.".into()),
        summary: None,
        outbox_delivery_id: None,
        delivered_secrets: Vec::new(),
        leveled_up_users: Vec::new(),
        advanced_to_act: None,
        turn_record_id: None,
        next_scene_kind: None,
        urgent_combat: false,
        nearest_counter: None,
        post_decision: None,
        public_story: None,
        card_version: 0,
        finish_outcome: None,
        finale_summary: None,
        choice_facts: Vec::new(),
        clock_shift: None,
        campaign_tone: dnd_domain::model::CampaignTone::Classic,
        active_party_size: 1,
        overdue_close_lag_ms: None,
        committed_at_ms: None,
        deadline_dropped_slots: 0,
        auto_paused: false,
        items_spent_count: 0,
    };
    let text = format_resolution(&result);
    assert!(text.contains("Вы сворачиваете под арку.\n\nВпереди <b>ниша</b> &amp; лестница."));
    assert!(text.contains("<b>Итог хода</b>"));
    assert!(!text.contains("Итог окна"));
    assert_eq!(text.matches("Что делаете?").count(), 1);
    assert!(!text.contains("Засада"));

    result.next_window.as_mut().unwrap().kind = WindowKind::Vote;
    assert!(!format_resolution(&result).contains("Что делаете?"));

    result.next_window = None;
    result.next_scene_intro = None;
    result.is_campaign_finished = true;
    assert!(!format_resolution(&result).contains("Что делаете?"));
}

#[test]
fn action_invitation_cleanup_keeps_npc_dialogue() {
    let line = "Дозорный спрашивает: «Что делаете?»";
    assert_eq!(without_turn_invitation(line), line);
    assert_eq!(
        without_turn_invitation("Дозорный опускает копье. Что делаешь?"),
        "Дозорный опускает копье.",
    );
}

#[test]
fn format_scoreboard_and_waiting_summary_for_vote_window() {
    let names = HashMap::from([
        (UserId(1), "Торин".to_string()),
        (UserId(2), "Лира".to_string()),
        (UserId(3), "Бран".to_string()),
    ]);
    let window = ActionWindow {
        id: WindowId("w-vote".into()),
        campaign_id: CampaignId("c1".into()),
        scene_id: "crossroads".into(),
        kind: WindowKind::Vote,
        status: WindowStatus::Open,
        opens_at_ms: 1_000,
        deadline_ms: 2_000,
        version: 1,
        scoreboard_message_id: None,
        slots: std::collections::BTreeMap::from([
            (UserId(1), PlayerSlotState::Pending),
            (UserId(2), PlayerSlotState::Pending),
            (UserId(3), PlayerSlotState::Paused { missed_streak: 2 }),
        ]),
        vote: Some(dnd_domain::window::VoteWindowState {
            prompt: "Куда идти?".into(),
            options: vec![
                dnd_domain::window::VoteOption {
                    id: "bridge".into(),
                    label: "Мост".into(),
                    hint: None,
                },
                dnd_domain::window::VoteOption {
                    id: "alley".into(),
                    label: "Переулок".into(),
                    hint: None,
                },
            ],
            votes: std::collections::BTreeMap::from([(UserId(1), "bridge".to_string())]),
            tie_breaker: dnd_domain::window::TieBreaker::CaptainThenRandom,
            extended_once: false,
            resolved_winner: None,
        }),
        closing_started_at_ms: None,
        resolve_attempts: 0,
        next_retry_at_ms: None,
        reminded_before_deadline: false,
    };

    let board = format_scoreboard(&window, &names);
    assert!(board.contains("Торин: проголосовал: Мост"));
    assert!(board.contains("Лира: ждем голос"));
    assert!(board.contains("Бран: на паузе (пропущено: 2)"));
    assert!(board.contains("время вышло"));

    let waiting_plain = format_waiting_summary(&window, &names, false);
    assert_eq!(
        waiting_plain,
        "Проголосовали: Торин · Ждем: Лира · На паузе: Бран"
    );
    let waiting_ping = format_waiting_summary(&window, &names, true);
    assert!(waiting_ping.contains("<a href=\"tg://user?id=2\">Лира</a>"));
}

#[test]
fn format_waiting_summary_for_multiplayer_action_window() {
    let names = HashMap::from([
        (UserId(1), "Торин".to_string()),
        (UserId(2), "Лира".to_string()),
        (UserId(3), "Бран".to_string()),
    ]);
    let window = ActionWindow {
        id: WindowId("w-act".into()),
        campaign_id: CampaignId("c1".into()),
        scene_id: "tavern".into(),
        kind: WindowKind::Action,
        status: WindowStatus::Open,
        opens_at_ms: 1_000,
        deadline_ms: 2_000,
        version: 1,
        scoreboard_message_id: None,
        slots: std::collections::BTreeMap::from([
            (
                UserId(1),
                PlayerSlotState::ActionRecorded {
                    text: "Осматриваю зал".into(),
                    source_message_id: 1,
                    action_rev: 1,
                    stakes_message_id: None,
                    stakes: None,
                    confirmed: true,
                    locked_roll: None,
                    ready: true,
                },
            ),
            (
                UserId(2),
                PlayerSlotState::ActionRecorded {
                    text: "Слушаю у двери".into(),
                    source_message_id: 2,
                    action_rev: 1,
                    stakes_message_id: None,
                    stakes: None,
                    confirmed: false,
                    locked_roll: None,
                    ready: false,
                },
            ),
            (UserId(3), PlayerSlotState::Pending),
        ]),
        vote: None,
        closing_started_at_ms: None,
        resolve_attempts: 0,
        next_retry_at_ms: None,
        reminded_before_deadline: false,
    };

    let waiting = format_waiting_summary(&window, &names, false);
    assert_eq!(waiting, "Готовы: Торин · Ждем: Лира, Бран");

    // TableSpec uses plain unescaped strings and escapes HTML once in fallback.
    let html_names = HashMap::from([
        (UserId(1), "A&B <Воин>".to_string()),
        (UserId(2), "Лира".to_string()),
        (UserId(3), "Бран".to_string()),
    ]);
    let spec = build_scoreboard_table_spec(&window, &html_names);
    assert!(spec.to_rich_message().blocks.is_some());
    let fallback = spec.to_html_fallback();
    assert!(fallback.contains("<pre>"));
    assert!(fallback.contains("A&amp;B &lt;Воин&gt;"));
    assert!(!fallback.contains("&amp;amp;"));
    assert!(!fallback.contains('ё'));
    assert!(!fallback.contains('—'));
    assert!(!fallback.contains('\u{202f}'));

    let vote_window = ActionWindow {
        kind: WindowKind::Vote,
        vote: Some(dnd_domain::window::VoteWindowState {
            prompt: "Куда дальше?".into(),
            options: vec![
                dnd_domain::window::VoteOption {
                    id: "dock".into(),
                    label: "Пристань".into(),
                    hint: None,
                },
                dnd_domain::window::VoteOption {
                    id: "crypt".into(),
                    label: "Склеп".into(),
                    hint: None,
                },
            ],
            votes: std::collections::BTreeMap::from([(UserId(1), "dock".into())]),
            tie_breaker: dnd_domain::window::TieBreaker::CaptainThenRandom,
            extended_once: false,
            resolved_winner: None,
        }),
        ..window
    };
    let vote_spec = build_scoreboard_table_spec(&vote_window, &names);
    assert!(vote_spec.details_summary.is_some());
    let vote_fallback = vote_spec.to_html_fallback();
    assert!(vote_fallback.contains("Пристань"));
    assert!(vote_fallback.contains("Склеп"));
    assert!(!vote_fallback.contains('ё'));
    assert!(!vote_fallback.contains('—'));
}

#[test]
fn parse_join_archetype_recognizes_ru_and_en() {
    assert_eq!(parse_join_archetype("воин"), Some(PregenArchetype::Fighter));
    assert_eq!(parse_join_archetype("Маг"), Some(PregenArchetype::Wizard));
    assert_eq!(parse_join_archetype("rogue"), Some(PregenArchetype::Rogue));
    assert_eq!(parse_join_archetype("жрец"), Some(PregenArchetype::Cleric));
    assert_eq!(parse_join_archetype("бард"), None);
}

#[test]
fn sanitize_donate_url_allows_only_http_and_https() {
    assert_eq!(
        sanitize_donate_url(Some(" https://boosty.to/ironscribe ".into())),
        Some("https://boosty.to/ironscribe".into())
    );
    assert_eq!(
        sanitize_donate_url(Some("javascript:alert(1)".into())),
        None
    );
    assert_eq!(sanitize_donate_url(Some("   ".into())), None);
    assert_eq!(sanitize_donate_url(None), None);
}

#[test]
fn format_billing_exhausted_html_includes_escaped_donate_link() {
    let with_link = format_billing_exhausted_html(Some("https://example.com/pay?a=1&b=2"), true);
    assert!(with_link.contains("закончились средства"));
    assert!(with_link.contains("https://example.com/pay?a=1&amp;b=2"));

    let without_link_alert = format_billing_exhausted_html(None, true);
    assert!(without_link_alert.contains("администратор уже уведомлен"));

    let without_link_no_alert = format_billing_exhausted_html(None, false);
    assert!(!without_link_no_alert.contains("администратор уже уведомлен"));
}

#[test]
fn nested_italic_bold_and_empty_rule_chunks_stay_valid_html() {
    assert_eq!(
        render_dm_html("*очень **важная** деталь*"),
        "<i>очень <b>важная</b> деталь</i>"
    );
    // Standalone horizontal rule must not produce an empty Telegram message chunk.
    assert_eq!(render_dm_html_chunks("---\n***", 100), Vec::<String>::new());
    // Heavy escaping (`&` -> `&amp;`) must still respect max_utf16 and never tear tags.
    let escaped_heavy = format!("**{}**", "&".repeat(60));
    let chunks = render_dm_html_chunks(&escaped_heavy, 80);
    assert_ne!(chunks.len(), 0);
    for chunk in &chunks {
        assert!(utf16_len(chunk) <= 80, "oversized chunk: {chunk}");
        assert_ne!(chunk.trim(), "");
        assert_eq!(chunk.matches("<b>").count(), chunk.matches("</b>").count());
    }
}

#[test]
fn format_generation_progress_rotates_clean_quips() {
    let first = format_generation_progress(0, 0);
    let second = format_generation_progress(1, 0);
    assert!(first.contains("Генерирую новое приключение..."));
    assert_ne!(first, second);
}

#[test]
fn command_names_match_telegram_spec() {
    let names: Vec<String> = Command::bot_commands()
        .into_iter()
        .map(|c| c.command)
        .collect();
    for expected in [
        "/paysupport",
        "/terms",
        "/donate",
        "/byok",
        "/refund",
        "/rest",
        "/tags",
        "/brief",
    ] {
        assert!(
            names.iter().any(|n| n == expected),
            "missing command {expected} in {names:?}"
        );
    }
    assert!(
        !names.iter().any(|n| n == "/pay_support"),
        "unexpected snake_case /pay_support in {names:?}"
    );
}

#[test]
#[allow(clippy::type_complexity)]
fn dptree_endpoint_futures_are_heap_boxed() {
    // Unboxed inner async fn futures must stay <= 64 KiB so debug builds never overflow worker stacks.
    const MAX_INNER_FUTURE_BYTES: usize = 65_536;
    fn size_of_future3<A, B, C, Fut>(_: fn(A, B, C) -> Fut) -> usize {
        std::mem::size_of::<Fut>()
    }
    fn size_of_future4<A, B, C, D, Fut>(_: fn(A, B, C, D) -> Fut) -> usize {
        std::mem::size_of::<Fut>()
    }
    fn size_of_future5<A, B, C, D, E, Fut>(_: fn(A, B, C, D, E) -> Fut) -> usize {
        std::mem::size_of::<Fut>()
    }
    fn size_of_future6<A, B, C, D, E, F, Fut>(_: fn(A, B, C, D, E, F) -> Fut) -> usize {
        std::mem::size_of::<Fut>()
    }
    fn size_of_future10<A, B, C, D, E, F, G, H, I, J, Fut>(
        _: fn(A, B, C, D, E, F, G, H, I, J) -> Fut,
    ) -> usize {
        std::mem::size_of::<Fut>()
    }

    // Outer dptree endpoints must remain boxed pointers.
    assert!(size_of_future4(handle_command) <= 32);
    assert!(size_of_future3(handle_callback) <= 32);
    assert!(size_of_future3(handle_reply_action) <= 32);
    assert!(size_of_future3(handle_edited_action) <= 32);

    let checks = [
        (
            "handle_command_inner",
            size_of_future4(handle_command_inner),
        ),
        (
            "cmd_info_and_settings",
            size_of_future3(cmd_info_and_settings),
        ),
        ("cmd_new_oneshot", size_of_future3(cmd_new_oneshot)),
        (
            "cmd_monetization_and_tags",
            size_of_future3(cmd_monetization_and_tags),
        ),
        ("cmd_campaign_party", size_of_future4(cmd_campaign_party)),
        ("cmd_campaign_views", size_of_future4(cmd_campaign_views)),
        (
            "handle_callback_inner",
            size_of_future3(handle_callback_inner),
        ),
        (
            "handle_v012_callback",
            size_of_future5(handle_v012_callback),
        ),
        (
            "handle_ui_token_callback",
            size_of_future6(handle_ui_token_callback),
        ),
        ("handle_action_inner", size_of_future4(handle_action_inner)),
        (
            "handle_byok_command",
            size_of_future10(crate::v012::handle_byok_command),
        ),
    ];
    for (name, bytes) in checks {
        assert!(
            bytes <= MAX_INNER_FUTURE_BYTES,
            "unboxed async fn `{name}` future too large: {bytes} bytes (limit {MAX_INNER_FUTURE_BYTES})"
        );
    }
}

#[test]
fn v012_callback_alert_preserves_user_reason_and_sanitizes_internal_errors() {
    assert_eq!(
        v012_callback_alert(&EngineError::InvalidToolArgs(
            "на следующий бросок уже действует преимущество".into(),
        )),
        "На следующий бросок уже действует преимущество"
    );
    assert_eq!(
        v012_callback_alert(&EngineError::NotMember),
        "Вы еще не в партии. Нажмите кнопку героя или введите /join."
    );
    let llm_msg = v012_callback_alert(&EngineError::Llm(
        dnd_ai::provider::LlmError::InvalidResponse("secret stack trace".into()),
    ));
    assert!(!llm_msg.contains("secret stack trace"));
    assert!(llm_msg.contains("ИИ-мастер"));
    let storage_msg = v012_callback_alert(&EngineError::Storage(
        dnd_storage::StorageError::VersionConflict {
            campaign_id: "internal-row-id".into(),
            stored: 2,
            attempted: 1,
        },
    ));
    assert!(!storage_msg.contains("internal-row-id"));
}

#[test]
fn slot_started_ignores_edits_and_revisions() {
    assert!(should_record_slot_started(false, false, 1));
    assert!(!should_record_slot_started(true, false, 2));
    assert!(!should_record_slot_started(false, true, 1));
    assert!(!should_record_slot_started(false, false, 2));
}
