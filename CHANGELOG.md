# Changelog

All notable changes to Ironscribe are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project uses [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.18.0] - 2026-12-26

### Для пользователей

- На стартовой карточке `/start` и в `/new_oneshot` появились кнопки готового ваншота, которые запускают сюжет сразу, без ожидания генерации. Если в чате уже идет приключение, кнопка переносит к активной сцене вместо запуска второго.
- В группе новый участник, который ответил реплаем на активный ход или нажал кнопку под сценой, получает карточку вступления с выбором героя в одно касание (бот передает ее в автоуборку служебных сообщений `/cleanup`). Участникам на паузе бот подскажет команду `/resume`.
- На ходах длиной 12 и 24 часа приходит одно мягкое напоминание через 20 минут после старта, если часть отряда уже готова, или через 45 минут, если никто еще не подал заявку. Оно заменяет прежнее напоминание за час до срока. Ходы на 2 часа сохраняют напоминание за час до срока.

### Added

- `PlayEventLabel::{PlayerPaused, CampaignAbandoned, ItemOffered}` (counting delivered item-button impressions, not unique offers) and `PostKindLabel::{Reward, Rest}` in `dnd-telemetry`, with player pause separated from campaign pause, abandoned campaign tracking, and outbox-idempotent finale/milestone telemetry (#98, #60).
- Rules specification `docs/proposals/002-baiki-rules-spec.md` for the upcoming Baiki mode (design document only, not playable yet) (#86, #43, @e1ementar).
- Migration `0016_v018_telemetry_and_hygiene.sql` for SQLite and PostgreSQL adding `is_test` on `bot_chats`, an idempotent historical `turns_count` repair using `SUM(CASE WHEN c.turn > 1 THEN c.turn - 1 ELSE 0 END)`, and closure of zombie open/closing action windows for left/kicked chats (#99, #60).
- `--test-chat-ids` / `TEST_CHAT_IDS` startup declarative sync (`set_chat_is_test` UPDATE-only, `clear_all_test_chats`, `is_test` preserved in `upsert_bot_chat` and ORed across `migrate_chat`), `is_test` on `BotChatRecord`, `CampaignStatRow`, and `LlmUsageRecord`, and `BusinessStats` fields `organic_active_chats`, `test_active_chats`, `organic_chats_active_24h`, `organic_chats_active_7d`, `organic_chats_zero_turns`, `organic_campaigns`, and `organic_resolved_turns` (#99, #60).
- Zero-PII `GET /metrics.json` (HTTP 200, numeric `0|1` health flags, `business_stats_age_s`, `business` returning null on DB outage with empty cache, lock-free runtime counters, `play_funnel` totals) for Zabbix or HTTP JSON agents (#99, #60).
- Durable flat JSON logging under `target="ironscribe::play"` with `event="play_stage"` (`stage`/`duration_ms`/`mode`/`party_size`), `event="play_event"` (`play_event`/`count`/`mode`/`party_size`/`source`), `event="post_budget"` (`kind`/`outcome`/`mode`), `event="photo_outcome"` (`source`/`reason`/`mode`), plus `trace_id` and `span_id` (#99, #60).
- Grafana overview dashboard updates adding `Organic Active` and `Test Chats` stat panels, `is_test` columns in the chats, recent campaigns, and LLM usage tables, and a `Play Funnel & Stage Durations` row with p50/p90 stage timings (#60).
- Image LLM telemetry with `stage="image"`, `InstrumentedImageGenerator`, `llm.image` span, `estimate_image_cost_micros` (`39_000` micro-USD on ok), `ImageGenRequest.chat_id`, and a dropped extra `usage_tx` clone when live illustrations are disabled (#99, #60).
- Instant 0s starter oneshot launch with «Быстрый старт» (`fmt:0:c`) added to welcome keyboard Row 1 alongside «Свое приключение» (`info:new`), a «Готовый ваншот (без ожидания)» (`fmt:0:<tone>`) Row 3 in `adventure_format_keyboard_with_tone` when the theme is empty, and `CB_PREFIX_FORMAT` checking the active campaign and open window before quota/generation so unfinished paused campaigns stay protected when clicked from an old `/start` card (#99, #60).
- 1-tap group join where non-members in group chats replying to an active turn or tapping scene buttons receive a join card queued for `/cleanup` (45s per-chat cooldown), paused members see a `/resume` hint, and anonymous senders remain rejected first (#99, #60).
- Early warm reminders on long windows (longer than `2 * REMINDER_HORIZON_MS`, i.e. 12h/24h turns) sending one reminder via `mark_window_reminded` 20 minutes after `opens_at_ms` when at least one player is ready, or 45 minutes when nobody has acted yet, while 2h windows keep the 1-hour deadline reminder (#99, #60).

### Changed

- Switched Telegram polling to `teloxide::update_listeners::polling_default` (10s long-poll under the 17s `tg-raw` client timeout plus `delete_webhook`) with `LoggingPollingErrorHandler` (`target="ironscribe::tg"`, URL/token-free error class, `ironscribe_tg_polling_errors` consecutive streak), tagged LLM fallback warnings (`target="ironscribe::llm"`, `event="llm_fallback"`), removed the outer `#[tracing::instrument]` on `handle_action_inner` (tracing only after guards pass), detached `turn.resolve` via `parent: None` + `follows_from`, and added `tg.api` spans in `observe_tg` (#99, #60).
- Extracted static `DM_STATIC_SYSTEM_PREFIX` at byte 0 of `dm_system_prompt` (~9.8 KB UTF-8) for provider prefix caching and added a conservative `model_supports_reasoning_effort` denylist in `OpenAiCompatibleProvider` that skips `reasoning_effort` and `max_tokens` inflation for image, embedding, whisper, tts, gpt-4o, gpt-4-turbo, gpt-3.5, gemini-1.5, and gemini-2.0-flash-lite models (#99, #60).

## [0.17.2] - 2026-12-26

### Для пользователей

- Увеличен запас времени на загрузку фоновых обложек сцен через медленные соединения, чтобы готовые иллюстрации не обрывались на середине передачи. Цветные кнопки действий сохраняют оформление после появления обложки, включая карточки наград.

### Fixed

- Raised `OpenAiCompatibleProvider` image generation and `b64_json` body-stream timeout (`IMAGE_REQUEST_TIMEOUT_SECS`) from `25s` to `65s` so ~2.5 MB image payloads streaming over edge proxies do not abort mid-body (#96).
- Concrete fallback player-2 action and single clarifying-question follow-up in `crates/dnd-engine/examples/playtest.rs` for live generated playtests (#96).

## [0.17.1] - 2026-12-26

### Для пользователей

- В чатах, где администратор сервера включил живые обложки сцен, бот теперь рисует свежие иллюстрации в фоне (до 4 на приключение) и не задерживает отправку хода. Если генерация не сработает, вместо нее подставится подходящая встроенная обложка.
- Цветные кнопки действий под сценой сохраняют свое оформление после появления обложки, а на карточках наград теперь тоже появляются обложки.
- На странице проекта список участников переехал в основную часть страницы, а в подвале остались автор идеи и дизайнер.

### Added

- Opt-in background live AI scene illustration generation gated strictly to operator-allowlisted `LIVE_ILLUSTRATED_CHAT_IDS` when `LLM_MODEL_IMAGE` is set, leaving all other chats on static covers with zero extra image API calls (#94).
- `ImageGenerator` trait, `ImageGenRequest`, `GeneratedImage`, `LlmError::ImageRejected`, `LlmError::is_definitely_unbilled()`, and `build_public_cover_prompt` (tag-only HTML stripping and guillemet delimiters around player-visible text only) in `crates/dnd-ai/src/provider.rs`, plus `OpenAiCompatibleProvider` implementation calling `POST images/generations` with a `25s` timeout, one-time retry without `size` on HTTP `400`, `12 MiB` raw response cap, `8 MiB` decoded PNG/JPEG magic check, compact structured error summaries, and content-free `serde_json` error formatting (#94).
- `LiveAi` and `GenerationError` photo telemetry labels in `dnd-telemetry`, `TaskDrain::cancel_token()` for shutdown-aware background cover tasks, and `LLM_MODEL_IMAGE` live cover support in `scripts/playtest.py` and `crates/dnd-engine/examples/playtest.rs` with loopback fixture tests in `scripts/test-playtest.py` (#94).

### Changed

- Split static-catalog `INLINE_COVER_TIMEOUT` (`2s`) from background `LIVE_UPLOAD_TIMEOUT` (`12s`) with concurrency limit 2, `STYLE_RESTORE_TIMEOUT` (`3s`), and a single bounded `RetryAfter` upload retry (`<= 5s`) (#94).
- Moved the landing page contributors list into `<main>` while keeping fixed idea and design credits in `<footer>` (#93).

### Fixed

- Added `ShortPostKind::Reward` to scene and milestone captions and restored Bot API 10.5 colored/disabled button styles via `editMessageReplyMarkup` after `editMessageMedia`, including on ambiguous `Timeout` or `NetworkError` outcomes when the window is still active (#94).
- Replaced boolean window checks with three-valued `WindowView` (`Live`, `Gone`, `Unknown`) so `Closing` windows and transient storage errors never strip active buttons, avoided `resolution.narration` fallback on empty scene intros, skipped generation on `AlreadyClaimed`, kept slots consumed after `Ok(img)` or ambiguous generation failures, and passed atomic `slot_cap` (`3` for non-milestones, `4` for milestones) into `try_claim_campaign_illustration` (#94).

## [0.17.0] - 2026-12-26

### Для пользователей

- Готовые кнопки под сценой теперь срабатывают одним нажатием. Бот сразу показывает короткое уведомление и компактную карточку броска без ожидания карточки ставок, а свободные ответы по-прежнему сначала показывают проверку и цену риска. Сами кнопки стали конкретнее и привязаны к сцене, а при объявленном ударе босса появляется кнопка «Уклониться от удара».
- Обычные сцены без боя больше не зависают на одном месте дольше двух ходов подряд, после второго окна игра двигает отряд дальше (кроме голосований, многоэтапных сцен и временных сбоев ИИ-ведущего). Каждый ход с броском меняет состояние сцены или мира, герой с полным запасом здоровья не падает сразу до 0 HP от одного удара вне режима «Без пощады» (остается 1 HP), а критические попадания героев и переход босса во вторую фазу срывают ответный удар врага на этот ход.
- Из коротких постов убраны лишние заголовки «Итог хода» и «Новая сцена» и повтор названий кнопок в подвале. Из текста вычищены английские метки состояний и ложные строки о нокауте, а на коротких вечерних ходах до 30 минут больше не выводится срок по московскому времени.

### Added

- `QuickCheckSpec` on `SceneAction` and `FreshLeadFact`, `QuickSceneActionOutcome`, `adaptive_quick_check`, shared `record_roll_side_effects`, and atomic zero-LLM `TurnCoordinator::execute_quick_scene_action` for preset scene buttons, sending an instant CSPRNG d20 roll with toast and a compact HTML roll card before `spawn_window_resolution` (#91).
- Concrete scene-grounded 2-button pairs per `SceneKind` (<= 3 words / 26 chars) plus an urgent boss-telegraph dodge button ("Уклониться от удара") wired via `urgent_defense_action` (#91).
- `CampaignProjection.scene_window_streak` (`#[serde(default)]`) tracking consecutive turns in the same non-combat scene (#90).
- `apply_enemy_attack_to_hero_with_floor` so a single enemy hit cannot drop a full-HP hero straight to `0 HP` outside Brutal tone, leaving 1 HP with matching `EnemyAttacked.damage` (#90).
- `sanitize_public_narration` stripping 17 English mechanic tags like (`Prone`) and enemy-specific false knockout phrasing while preserving multi-paragraph formatting and previously downed heroes (#90).
- Premature captive-rescue guard in `crates/dnd-engine/src/dm_prompt.rs` (#90).

### Changed

- Freeform replies keep stakes-before-roll cards while preset scene buttons execute instant 1-tap Rust CSPRNG checks; no-roll auto-success is gated strictly on `action.no_risk == true`, risky actions lacking a quick check are rejected, aided users are re-read before the first roll, Aid is consumed only when advantage actually applies, telegraphed boss save DCs above 19 are preserved, and post-commit side-effect errors are logged without losing the roll card (#91).
- Boss phase-2 transitions and critical hits stagger the enemy counter-attack for that turn ("{name}: ответный удар сорван натиском.") (#90).

### Fixed

- Non-combat anti-stall pacing triggers a forward non-vote transition with bridge narration after 2 consecutive windows in the same scene (skipping active `SceneTrack`, `Vote` scenes, and LLM outage fallbacks), caps the fail-forward clock strictly below `clock.max - 1`, and bans empty `state_changes` after rolled actions in Window 1 (#90).
- Fail-closed projection enemy lookup in `published.rs`, callback query toast handling on all error paths, and a legacy `sa:s:` stale-card toast stub (#91).
- Removed boilerplate "Итог хода" and "Новая сцена" headings from `TurnOutcome` and `LocationEntry` short posts, removed duplicated "Можно выбрать «...»" button labels from footers, and omitted MSK clock deadlines on short live-evening windows <= 30m (`SHORT_WINDOW_MS`) (#91).

## [0.16.0] - 2026-12-25

### Для пользователей

- Старт приключений теперь открывается с игровой завязки и короткого скрытого блока атмосферы, а текст в постах делится на абзацы с безопасным жирным выделением.
- Карточки ставок прямо показывают последствия риска, а под постами сцен появились компактные кнопки действий и номера вариантов с понятными подсказками маршрута.
- Если заявка неясна, бот задает один уточняющий вопрос до броска. В листе героя видна связь с завязкой. Срок ответа больше не смешивается с продвижением угрозы, а при долгом расчете появляется временное уведомление.
- Финальные посты явно показывают, как разрешился конфликт и что стало с целью отряда, без противоречий с состоянием героев на `0 HP`.
- Появилась команда `/illustrations on|off|default` для включения или выключения проверенных обложек в чате (до 4 на приключение, в группах доступна администраторам, по умолчанию в личных сообщениях выключено). Добавлены две новые обложки для смены акта и входа к боссу. Страница проекта `websanya.github.io/ironscribe/` обновлена как интерактивный 3D-стол.

### Added

- Automated campaign playtests and local report runner in `scripts/playtest.py` and `scripts/test-playtest.py` (`#65`, `@e1ementar`).
- Opt-in illustrated openings (`ILLUSTRATED_CHAT_IDS`) and matching `west-arch` scene-entry cover (`#66`, `#68`, `#42`, `@e1ementar`), extended with `/illustrations [on|off|default]`, migration `0015_v016_illustrations_opt_in.sql` for SQLite and PostgreSQL, durable `<= 4` covers per campaign (`IllustrationClaim::{Inserted, AlreadyClaimed, CapReached}`), and two stripped `1536x1024` baseline JPEG covers (`attic-sanctum-v1.jpg`, `chapter-threshold-v1.jpg`) (`#87`, `#42`).
- Grounded compact storytelling from confirmed public turn facts (`#67`, `#57`, `@e1ementar`).
- Published scene action buttons submitted directly from compact turn cards (`#78`, `#41`, `#59`, `@e1ementar`).
- Interactive 3D tabletop landing page redesign on GitHub Pages (`#75`, `@kopenkinda`).
- Privacy-safe `d20` telemetry in `dnd-telemetry` (`ironscribe_play_stage_duration_seconds`, `ironscribe_play_events_total`, `ironscribe_play_post_budget_total`, `ironscribe_play_photo_outcomes_total`) with closed enum labels, idempotent `mark_delivery_succeeded -> Result<bool>`, `VoteLockOutcome.already_voted`, explicit `RenderedShortPost.clamped`, unified `active_party_size`, and Grafana panels 29-32 in `deploy/grafana/ironscribe-prometheus.json` (`#88`, `#60`).

### Changed

- Upgraded `tg-raw` to `v0.4.0` (`e4d084c`), `tokio` to `1.55.0` (`#82`, `@dependabot[bot]`), `actions/upload-pages-artifact` to `5.0.1` (`#81`, `@dependabot[bot]`), and `softprops/action-gh-release` to `3.1.0` (`#80`, `@dependabot[bot]`).
- Hook-first adventure openings preserving full intro order (`#76`, `#57`, `@e1ementar`) and clearer risk consequences on stakes cards (`#77`, `#59`, `@e1ementar`).
- Observable route hints on `SceneEdge`/`VoteOption`, `<= 32`-char numbered vote buttons, `hook_note` on `CharacterSheet`, separate turn deadline vs shifted world clock lines, solo vs group vote wording, and a `2500ms` resolving notice (`#85`, closes `#74`, `#59`).

### Fixed

- Separated post blocks with blank lines and rendered paired `**...**` spans safely as `<b>...</b>`, splitting raw words before HTML rendering and placing opening atmosphere inside `<tg-spoiler>` (`#83`, closes `#72`).
- Grounded finale conflict and goal-fate summaries (`WindowResolution.finale_summary`) with `all_heroes_down` contradiction guard, DM secret scrubbing, `0 HP` tail reservation, and absorbed cost line on `pyrrhic`/`dark_twist`/`partial`/`retreat` endings (`#84`, closes `#71`).
- Asked one exact-token clarifying question before rolling on ambiguous requests, with a separate turn deadline line (`#85`, closes `#74`).
- Verified ephemeral delivery and handled menu callback errors cleanly (`033e297`).

## [0.15.0] - 2026-12-21

### Для пользователей

- Появились три тона последствий: «Классика» (по умолчанию), «Мрачный» и «Без пощады». Их можно выбрать кнопками в `/new_oneshot` или словом в начале команды (например, `/new_oneshot мрачный детектив`). На стартовой карточке неклассического режима выводится компактная метка, а описание режимов добавлено в `/rules`.
- Добавлены непредсказуемые мрачные развязки: у сценария может оказаться скрытая правда (`25%` в «Классике», `60%` в «Мрачном», `80%` в «Без пощады»), а последний шаг часов угрозы теперь всегда приводит к необратимой потере. Успешный бросок больше не гарантирует счастливый финал, если игрок сам решил спасти опасную угрозу.
- Эпилоги получили отдельные заголовки исходов: «Пиррова победа», «Мрачная развязка», «Поражение» и «Гибель отряда». В обычных финалах «Классики» добавлена ненавязчивая строка о режимах «Мрачный» и «Без пощады» в `/new_oneshot`.

### Added

- `CampaignTone` (`Classic`, `Grim`, `Brutal`) with `#[serde(default)]` `CampaignSettings.tone`, UTF-8-safe `parse_prefix_ru`, and `ScenarioConcept.{hidden_truth, catastrophe_outcome, dark_twist_active}` (zero SQL migration required).
- Probabilistic `roll_dark_twist` (`25% / 60% / 80%`), DM-only `hidden_truth` and `catastrophe_outcome` injection with `secret_leaks_into_intro` spoiler rejection and graceful `attempt == 2` fallback, anti-plot-armor rules, irreversible `max/max` threat clock escalations, and extended `FINISH_OUTCOMES` (`victory`, `pyrrhic`, `dark_twist`, `partial`, `retreat`, `defeat`, `tpk`) exposed via `WindowResolution.{finish_outcome, campaign_tone}`.
- Tone-aware `start_oneshot_with_length_and_tone` and `replace_oneshot_with_mode_and_tone` (preserving tone and full theme through `ro:` replacement confirmations), two-row `/new_oneshot` tone/format keyboard (`tone:` + `fmt:`, `<= 64` bytes, legacy `fmt:` compatible), start-card tone badge, typed finale headings, and budget-safe Classic finale discovery line (`should_show_tone_discovery`).

### Fixed

- Updated the stale `Rules-Lite` prompt label from `10/13/16` to `шкала сложностей 8-19` and added lethal `0 HP` warning wording for `Brutal` campaigns.
- `gpt-6.3-astra` and `fable-5.2` cross-review fixes: preserved tone across `ro:` replacement confirmations, enforced `tpk`/`victory`/`pyrrhic` validation against party HP and `clock_maxed_in_finale` plus commit-time outcome normalization, made `clock_max_instruction` tone-aware, added explicit no-twist DM guard when `!dark_twist_active`, moved the party-split rule strictly under multiplayer without scripting hero dialogue, removed playtest-specific prompt examples, bounded `Start` card badge/title fallback inside `520` chars, gated the Classic discovery hint off dark/loss endings and appended it strictly after epilogue prose sizing, prevented `-`/`_` compounds from matching `strip_tone_prefix`, and stabilized `generated_scenarios_are_distinct_isolated_and_survive_restart` fixtures.

## [0.14.4] - 2026-12-21

### Для пользователей

- Исправлена фиксация сложности проверок на `DC 13`: теперь используется пятиступенчатая шкала `8-19` по реальной ситуации, без `13` по умолчанию.
- Усилена защита выбора игрока (включая соло-партии): мастер больше не решает за героя, не выкладывает предметы, документы или улики без явной заявки, не завершает акт или финал до решения игрока и держит текст строго на русском без случайных английских вставок.

### Fixed

- Removed the `DC 13` anchoring example from `propose_stakes_or_answer` in `crates/dnd-engine/src/coordinator.rs` and updated `propose_stakes_tool().dc` (`minimum: 8`, `maximum: 19`) and `dc_difficulty_label_ru` to a 5-band scale (`8-10`, `11-12`, `13-14`, `15-16`, `17-19`) in `crates/dnd-engine/src/stakes.rs` (`6ef0300`).
- Added an unconditional player agency guard across all party sizes (including solo), renamed active story hook markers to explicit player-triggered wording, and tightened `is_finale` against premature `finish_campaign` calls in `crates/dnd-engine/src/dm_prompt.rs` (`6ef0300`).

## [0.14.3] - 2026-12-21

### Для пользователей

- Перелистывание «Подробностей» в группах и переходы между «Еще», «Планом отряда» и «Назад» теперь редактируют или закрывают одно скрытое сообщение на месте (Bot API 10.5 `editEphemeralMessageText` и `deleteEphemeralMessage`) вместо отправки новых сообщений. В личных чатах меню «Еще» и «План отряда» также редактируются и закрываются на месте без перезаписи поста сцены.

### Added

- Bounded FIFO `EphemeralPanelTracker` (`EphemeralPanelKind::{Details(record_id), SceneMenu}`, compare-and-remove `take_if`), `EphemeralEditOutcome::{Edited, Stale, Transient}`, `try_edit_ephemeral_text`, `try_delete_ephemeral`, and `send_ephemeral_with_public_fallback_tracked` in `crates/dnd-telegram/src/private_delivery.rs` (`tg-raw v0.3.0`).
- Static `MetricsRawObserver` method labels for `editEphemeralMessageText`, `editEphemeralMessageCaption`, `editEphemeralMessageReplyMarkup`, and `deleteEphemeralMessage`.
- `Opus 5.5` review fixes: unified `is_dm_drawer` guard preventing `sp:` from overwriting the main scene card, `record_id`-scoped `Details` tracking, `take_if` race prevention, `429`/transient handling without dropping tracked IDs or spamming fallback posts, and cleanup of replaced group ephemeral panels.

## [0.14.2] - 2026-12-21

### Для пользователей

- Убран дубль слова «Часы» в названиях счетчиков угроз (например, теперь выводится «Часы ритуала» вместо «Часы «Часы ритуала»»).

### Fixed

- Added `dnd_domain::scenario::format_clock_label` and applied it across coordinator notifications, rest notes, and `/export` chronicles to avoid repeating a leading `Часы` prefix (`e6863d3`).

## [0.14.1] - 2026-12-21

### Для пользователей

- Автоматические анонсы обновлений теперь выключены по умолчанию во всех существующих и новых чатах. Администратор любого чата может вручную включить или выключить рассылку командой `/changelog_post`.

### Changed

- Migration `0014_opt_in_changelog.sql` for SQLite and PostgreSQL disables `bot_chats.changelog_enabled` for existing chats and switches PostgreSQL's column default to `FALSE`.
- `ChatSettings::default().changelog_enabled` is now `false`, and all `INSERT INTO bot_chats` statements that omit `changelog_enabled` explicitly initialize new rows to `0` / `FALSE` without overwriting existing opt-in preferences on conflict.

## [0.14.0] - 2026-12-21

### Для пользователей

- Под постами активной сцены появились компактные общие кнопки (до трех рядов по две кнопки) с «Свой ход ↩» и личным меню «Еще», где собраны план отряда, предметы и поддержка союзников без раскрытия чужих заявок. В финале и на паузе кнопки действий автоматически скрываются.
- На личной карточке неутвержденной заявки теперь есть кнопки «Изменить» и «Отменить», которыми может управлять только автор до фиксации или броска.
- Защита от сбоев и повторов: отложенные события и выбор главного поста теперь сохраняются в базе данных с дедупликацией по ключу кампании, источника, эффекта и адресата, а устаревшие привалы очищаются при смене главы.
- Повышена надежность HTTP-запросов к моделям и интеграции с Telegram Bot API 10.5 (`tg-raw v0.3.0`), добавлена проверка настройки Group Privacy при запуске и опциональный вывод `/status` таблицей Rich Messages (`RICH_MESSAGES_ENABLED=false` по умолчанию).

### Added

- Pure event-driven primary post selector `crates/dnd-engine/src/post_decision.rs` (`PrimaryPostKind`, `PostAudience`, `DeadlineMode`, `CandidateEvent`, `DisplayHistory`, `PostDecisionInput`, `DeferredReason`, `PostDecision`, `decide_primary_post`) with priority matrix, clue-before-choice ordering, optional-stop pacing gap, one-twist-per-chapter cap, spotlight fairness, joke continuation guard, pause/missing-rules halt, and terminal finale suppression (`#34`, closes `#38`, `@e1ementar`).
- Migration `0013_v014_deferred_events.sql` for SQLite and PostgreSQL adding `deferred_events` with deterministic SHA-256 `dedupe_key` (`ON CONFLICT DO NOTHING`), `TurnCommit.{deferred_events, prune_stale_rest_before_chapter}`, tenant-scoped `list_pending_deferred_events` and `mark_deferred_event_delivered`, `WindowResolution.{post_decision, card_version}`, and transactional `build_turn_post_decision` integration in `TurnCoordinator` (closes `#39`, `@e1ementar`).
- Grounded contextual scene actions engine `crates/dnd-engine/src/scene_actions.rs` (`SceneActionCategory`, `SceneAction`, `SceneActionInput`, `PartitionedSceneActions`, `SceneActionValidation`, `build_scene_actions`, `partition_scene_actions`, `validate_scene_action_click`) prioritizing rescue, ally plans, fresh leads, items, and primary paths while restricting shared top-2 buttons to distinct `effect_tag` public actions, plus CAS-retried `TurnCoordinator::cancel_unconfirmed_action` (closes `#40`, `@e1ementar`).
- Shared scene keyboard and personal slot controls `crates/dnd-telegram/src/scene_controls.rs` (`cb_data <= 64` bytes, `dnd_storage::short_window_hash`, Bot API 10.5 button styles in `IronscribeButtonPolicy`, `«Свой ход ↩»`, `«Еще»`, `«План отряда»`, `«Изменить»`/`«Отменить»` author-only slot buttons, Forum General topic normalization via `thread_id_i32()`, ephemeral drawer routing with DM support and fallback cleanup, and `post_decision.allows_action_keyboard` gating in `delivery.rs`) (closes `#41`, `@e1ementar`).
- Upgraded `tg-raw` to `v0.3.0` (`throttle`, `rich`), added startup `get_me_full_info()` Group Privacy warning with `get_me()` fallback, `BotCommandExt::send_with_ephemeral_fallback()`, and opt-in `RICH_MESSAGES_ENABLED=false` `TableSpec` rendering for `/status` with a 15-minute atomic circuit breaker.

### Fixed

- Hardened OpenAI-compatible HTTP client body reading (`HttpFailureKind`, `.without_url()`, userinfo ban in `validate_base_url`, `content_length()` preflight, mid-body drop retry, UTF-8-safe `O(n)` `redact_secrets_in_text`, and scoped `effective_max_tokens` scaling for thinking models).
- Mode 2 cross-review (`Opus 5.5` + `Gemini Carbon (High)`) fixes: enforced `confirmed: false` and `action_rev`/`source_message_id` validation plus CAS retry in `cancel_unconfirmed_action`, closed cancel+resubmit LLM quota bypass, fixed Forum General topic & ephemeral message thread checks, eliminated per-character `item_id` collisions and owner-only items leaking into shared top-2, stripped unconfirmed draft text from ally support popups, blocked self-help, enforced `<= 3x2` keyboard budget on `send_started_oneshot` and `send_short_resolution_parts`, scoped `mark_deferred_event_delivered` to `campaign_id` with dedupe-key verification in `validate_turn_commit`, fixed `pre_transition_act` chapter tracking, and unified `post_decision` reuse between outbox and returned `WindowResolution`.

## [0.13.0] - 2026-12-20

### Для пользователей

- Ходы d20 стали заметно короче. Итог хода, старт приключения, голосование за маршрут и финал теперь приходят одним компактным сообщением с результатом, бросками, ценой, сроком и одним вопросом, а переключиться на прежний подробный формат можно командой `/brief off` (`/brief on` возвращает короткий режим).
- В режиме короткой подачи (`/brief on`) под каждым разрешенным ходом появилась кнопка «Подробности». Она открывает полный сохраненный рассказ и все расчеты выбранного хода (в группах скрытым ответом Bot API 10.5 с переходом в личку на старых клиентах) без повторного вызова модели.
- Если расчеты группового боя не помещаются в короткую карточку, вред и цена остаются в главном посте, а полный список бросков уходит одним ответом «Журнал хода» ниже.

### Added

- Short `d20` delivery budgets and unified specification in `docs/proposals/001-short-delivery.md` (`#34`, closes `#35`, closes `#36`, `@e1ementar`), pure presenter module `crates/dnd-telegram/src/short_post.rs` (`UrgentCombat`, `TurnOutcome`, `LocationEntry`, `Start`, `Vote`, `Pause`, `Finale`), overflow `Журнал хода` reply preserving harm/cost in the main post, `SHORT_DELIVERY_ENABLED` global switch, and per-chat `/brief on|off` toggle (`CommandLabel::Brief`).
- Migration `0012_v013_short_delivery_and_turn_records.sql` for SQLite and PostgreSQL adding `bot_chats.short_delivery_enabled` and durable `turn_records`, `PublicTurnRecord` persistence inside `commit_turn_resolution` with cross-tenant validation, `turn_record_id` bounded to `<= 40` ASCII chars for 64-byte Telegram callbacks, paginated «Подробности» viewer with fresh chat/thread/member authorization, Bot API 10.5 ephemeral delivery with `is_ephemeral()` delete guard, DM fallback, and `/start turn_<id>` deep link (closes `#37`, `@e1ementar`).
- Engine `WindowResolution` metadata (`turn_record_id`, `next_scene_kind`, `urgent_combat`, `nearest_counter`), atomic outbox commit for empty-window pauses (`commit_empty_pause`), and regression tests for three consecutive empty vote deadlines and public-only `turn_records` isolation.

### Fixed

- Removed internal `scene.title` and `scene_id` leaks from stale-reply, active-oneshot, topic, and supergroup-migration service notices.

## [0.12.0] - 2026-12-20

### Для пользователей

- Полноценный бой и боссы: противники теперь бьют детерминированно по AC героя (с критами на 20 и промахами на 1), а финальные боссы переходят во вторую фазу при половине HP и заранее объявляют тяжелую атаку, от которой можно уклониться спасброском.
- Классовые способности, помощь и спасение: у Воина, Плута, Жреца и Мага появились кнопки фирменных приемов и ячеек заклинаний (`●●○`) прямо в `/hero`. Союзникам можно помогать на преимущество и поднимать павших с 0 HP кнопкой под сценой.
- Три формата приключений и прокачка: команда `/new_oneshot` предлагает выбор длины («Вылазка» на 1 акт, «Вечер» на 2 акта или «Сага» на 3 акта). Между актами герои повышают уровень с 1 до 3 через выбор перка, а команда `/rest` позволяет устроить короткий или долгий привал (долгий восстанавливает ячейки заклинаний, но двигает часы угрозы).
- Режимы сцен, фракции и вдохновение: добавлены шкалы для переговоров (Решимость), погони (Дистанция) и проникновения (Тревога с флешбеками), отношения с фракциями (`-3..+3`) и экономика вдохновения (выпадает за натуральную 20 и тратится на преимущество).
- Возможности Telegram Bot API 10.5: в группах карточка `/hero` и личные тайны мастера приходят скрытым сообщением только нужному игроку (с кнопкой «Показать отряду» для `/hero` и безопасной ссылкой в личку для тайн на старых клиентах). Администраторы могут включить ролевые теги участников командой `/tags on|off` с восстановлением прежних тегов после финала.
- Опциональная поддержка и свои ключи: добавлены команды `/donate`, `/paysupport`, `/terms` (оплата Telegram Stars `XTR`) и `/byok` (шифрование ключей `XChaCha20-Poly1305` строго в личке). По умолчанию обе функции выключены.

### Added

- Slice 0 & 1 (Foundation, Combat & 2-Phase Boss): `CampaignMode` (`Oneshot`/`Evening`/`Saga`), `SceneKind`, `CombatEnemy`, `TelegraphedAttack`, `SceneTrack`, `FactionStanding`, `PartySecret`, and O(1) `CampaignProjection` (`campaign_projections` table in migration `0011_v012_projection_secrets_payments.sql` for SQLite and PostgreSQL, with `aad_chat_id` preservation on `migrate_chat` and non-negative credit `CHECK` constraints). Expanded SRD bestiary with `bugbear`, `ogre`, `cult_fanatic`, and `wight`, deterministic `resolve_enemy_attack` / `resolve_telegraphed_save`, Side Initiative guard, and automatic Boss Phase 2 transitions. Golden backward-compatibility tests cover `v0.10`/`v0.11` JSON rows.
- Slice 2 & 3 (Classes, Spells, Formats, Rest & Leveling): `ClassAbilityDef` catalog across all 4 starter archetypes, `effective_max_uses`, `use_class_ability`, `aid_ally`, `revive_ally`, `unpause_user_in_open_window`, `take_party_rest` (short/long with front clock tick trade-off and combat guard), `LevelPerkDef` (`1 -> 2 -> 3`), `apply_level_perk`, `start_oneshot_with_length`, and lazy fallback multi-act continuation (`append_fallback_next_act`).
- Slice 4 & 5 (Bot API 10.5, Stars `XTR` & BYOK): `send_ephemeral_message` for group `/hero` and DM secrets (checks `is_ephemeral()` and deletes accidental non-ephemeral fallback; DM deep-link fallback never leaks secret bodies into groups), `setMyCommands` with `is_ephemeral: true` fallback, opt-in `/tags on|off` with tag restoration, 9 new DM tools (`damage_enemy`, `enemy_attack`, `telegraph_boss_attack`, `resolve_telegraphed_attack`, `spend_spell_slot`, `advance_scene_track`, `use_heist_flashback`, `adjust_faction`, `send_secret`), fail-closed disabled-by-default `STARS_PAYMENTS_ENABLED=false` (`sendInvoice` `XTR`, `pre_checkout_query`, idempotent `successful_payment` keyed on `telegram_payment_charge_id`, post-creation credit deduction, `/paysupport`, `/terms`, admin `/refund`) and `BYOK_ENABLED=false` (`ByokRoutingProvider` with `KeyCipher` `XChaCha20-Poly1305` AAD v2 binding `chat_id` and `base_url`, SSRF-safe `allow_private_urls: false`, and best-effort message deletion).

## [0.11.1] - 2026-12-20

### Для пользователей

- Бот больше не подвисает, пока мастер пишет итог хода или собирает новое приключение. Результат кубика приходит сразу после нажатия кнопки, а во время генерации ответа показывается индикатор набора.
- В личных сообщениях теперь можно писать действия напрямую без реплая, команда `/join` без аргументов открывает выбор класса (или принимает `/join маг`), а `/start` с параметрами и перенос группы в супергруппу с топиками больше не теряют партию.
- В групповых партиях карточки ставок, броски и сводки подписаны именами героев, за час до конца срока приходит напоминание с упоминанием ожидаемых игроков, а длинные ответы и `/export` аккуратно разбиваются без ошибок разметки.
- Убраны залипания ходов и лишние ошибки ИИ: реакция на ход сменилась с `🎲` на `✍`, временные ограничения ИИ пережидаются автоматически без ложного сообщения о балансе, а герои без сознания не тормозят остальных участников.

### Fixed

- Concurrency and storage integrity (`0010_integrity_and_indexes.sql` for SQLite and PostgreSQL): atomic `Storage::commit_turn_resolution` with CAS campaign reload (fixes `/join` vs `Closing` campaign bricking), `UNIQUE` index over `status IN ('open', 'closing')`, `closing_started_at_ms` 5-minute stale lease reclaim, poisoned-resolve exponential backoff with deterministic Rust fallback, dual-pool SQLite (1 `BEGIN IMMEDIATE` writer + 4 readers), tenant check in `upsert_window`, row-by-row corrupt JSON isolation, and transactional `migrate_chat`.
- Engine, rules, and AI hardening: `finish_reason` handling + strict tool JSON parsing (never grants free auto-success on truncation or unverified `auto_success` leverage), Gemini RPM/TPM `429` retry vs true `BillingExhausted`, DNS SSRF checks + explicit `reqwest` `.no_proxy()` / `NoProxy::from_env()`, Russian-stem leverage matching + auto-firing `leverage_hook_id`, fixed `topo:4-compact` and starter `ashen-dawn` `watch-badge` placement, TPK in any scene + unconscious auto-pause, AFK auto-pause after 2 misses, empty vote pause after 1 extension, SRD bestiary stats, `dnd-map` AoE clamping + Cyrillic 3x5 glyphs, and campaign-scoped character import IDs.
- Telegram Bot API 10.5 and UX: `Throttle<StyledBot>` rate limiting + live `tg_api` metrics, valid `👀` -> `✍`/`👌` reactions, fast lock + spawned turn resolution with 4s `Typing` indicator, hardened outbox (fresh timestamps, atomic `claim_due_deliveries`, `sent_parts` chunk resume, 7-day tombstones, dead-letter admin alert), HTML-safe UTF-16 chunking with plain-text fallback on `400 can't parse entities`, `migrate_to_chat_id` handling, private DM plain-text actions, `/start <payload>` and `/join [class]`, anonymous admin support, 1-hour deadline reminders, enriched `/export`, and scoped `set_my_commands`.
- SecOps, observability, and runtime: sync `main()` initializing Sentry/OTel before Tokio, graceful `SIGTERM`/`SIGINT` shutdown with span flushing, `--healthcheck` flag + `Dockerfile` `EXPOSE 9096` and `HEALTHCHECK`, fail-closed `/admin/stats` (default `127.0.0.1:9096`, constant-time SHA-256 Bearer check, `LOG_PII` redaction), `InstrumentedStorage`, batched `llm_usage_daily` writer with real `chat_id` and error counts, `trace_id`/`span_id` in JSON logs, fixed Infinity backend + Loki `| __error__=""` + Prometheus `barchart` Grafana dashboards, hardened `docker-compose.yml` + `compose.prod.yml`, and two-stage SLSA-verified `deploy.yml` with pre-deploy SQLite backup and rollback.

## [0.11.0] - 2026-12-19

### Для пользователей

- Переработан контракт ставок и бросков: теперь 4 прозрачных исхода (Критический успех, Полный успех, Частичный успех, Провал), в карточке видна расшифровка формулы от характеристик и состояний героя, а рядом с кнопкой `🎲 Рискнуть` появилась реальная кнопка `🛡 Безопасно`, чтобы пройти сцену без броска.
- Появилась команда `/hero` (карточка героя с HP, AC, характеристиками и снаряжением), обновлено описание статов в `/rules`, а в Telegram заработали цветные и неактивные кнопки Bot API 10.5 (`tg-raw`) и быстрые реакции `👀` -> `🎲` на реплаи игроков.
- Генератор ваншотов теперь строго держится заданной игроком темы, а при сбоях сети или ИИ состояние героев и ходов надежно откатывается без дублей.

### Added

- Integrated `websanya/tg-raw` (`v0.2.0`) with `IronscribeButtonPolicy` (Bot API 10.5 `Primary`/`Success`/`Danger` and `disabled` result buttons via prefixed callback tokens), `setMessageReaction` (`👀` -> `🎲`) on player replies, batch `deleteMessages`, `/hero` command, and `[Безопасно]` (`choose_safe_fallback`) flow.
- Overhauled stakes & roll resolution: `RollOutcome` (`CriticalSuccess`, `FullSuccess`, `PartialSuccess`, `Failure`), `StakesChoice::SafeFallback`, `formula_breakdown`, condition `Disadvantage` (`Poisoned`/`Frightened`/`Blinded`/`Restrained`), `exhaustion_penalty`, full stakes contract in `actions_digest`, static-first `dm_system_prompt` for Gemini prefix caching, and per-window anti-spam caps for `answer_question` and edited-message stakes recalculations.
- Upgraded dual-stack observability: `.flatten_event(true)` in JSON logs, unified `ironscribe::llm` + `ironscribe::biz` + OpenMetrics perf metrics (`llm_duration`/`tokens` by stage, `turn_resolution`, `db_query`, `tg_api`/`429`, `sweeper_tick`, `outbox_pending`), `llm_usage_daily` table (SQLite & Postgres), SQL `COUNT`/`SUM` in `get_business_stats`, 30s RAM-cached `/admin/stats` with optional `ADMIN_STATS_TOKEN` and `LOG_PII`, plus two portable Grafana dashboards (`ironscribe-overview.json` for Infinity+Loki and `ironscribe-prometheus.json` for Prometheus) with a CI sync test.

### Fixed

- Fixed critical concurrency & state bugs: double window resolution race in `close_and_resolve_window_inner`, in-memory character `EffectBuffer` rollback on DM loop failure, CAS retry + unique `RollId` in `confirm_and_roll_now`, `TELEGRAM_PROXY` isolation from LLM proxy (LLM now uses `HTTPS_PROXY` only), 15s Telegram connect timeout + connect-only retry, `starter_oneshot_ashen_dawn` hook scene IDs, `build_themed_pregen` gear notes preservation, and explicit user theme preservation in `scenario_gen`.

## [0.10.0] - 2026-12-19

### Для пользователей

- Принцип «ружья Чехова»: при генерации приключения бот сразу закладывает 2-4 сюжетные связки (коды, планы, ключевые предметы и стартовое снаряжение героев -> где и как они срабатывают, без тупиков, если партия пошла другой веткой).
- Предметы и зацепки стали полноценными: в карточке `/hero` теперь видны заметки, коды и пометки `[ключ]` / `[использован]`, в `/summary` активные улики и планы выделены в отдельный блок и больше не стираются историей.
- Инвентарь и найденные коды **всей партии** теперь реально работают в ставках: дают преимущество на бросок, снижают `DC` или открывают автоуспех, а мастер видит «ружья на стене» для текущей сцены и финала.

### Added

- Added `StoryHook` (`HookKind`, topological validation in `ScenarioGraph::validate_generated`, starter hooks in `starter_oneshot_ashen_dawn`), `Item` (`is_key`, `hook_id`, `status: ItemStatus`), `EpistemicEntry` (`kind`, `hook_id`, `resolved`, `resolution`, `pinned` with FIFO protection in `merge_summary_entries`), and `GameEvent::{ItemUsed, LeadPlanted, LeadResolved}`.
- Added DM tools `use_item`, `plant_lead`, `resolve_lead`, extended `grant_item` (`notes`, `is_key`, `hook_id`, case-insensitive dedup), added cross-party verified `leverage` (`advantage`, `dc_minus`, `auto_success`) in `propose_stakes`, added the «Ружья на стене» tracker in `dm_system_prompt`, target-scene hook hints in `advance_scene`, soft-gate unfired-hook check in `finish_campaign`, and updated `/hero`, `/summary`, and stakes cards in Telegram.

## [0.9.1] - 2026-12-19

### Для пользователей

- Генератор приключений переведен на двухэтапную схему с памятью прошлых партий чата: сначала придумываются 4 непохожие концепции (разные миры, свет/погода, типы угроз и сенсорная палитра), затем бот выбирает самую свежую для этого чата и собирает по ней граф сцен.
- Описания ходов ДМ теперь опираются на сенсорную палитру конкретного приключения и не пересказывают вступление сцены заново; убраны следы стартового ваншота из финалов и часов угрозы.

### Added

- Added `ScenarioConcept` (`palette`, `seed_tags`) on `ScenarioGraph`, `Storage::list_recent_chat_scenarios` (SQLite & Postgres), `dnd_engine::scenario_gen` (orthogonal positive seed deck with draw-without-replacement, `propose_premises` two-stage pitching, Rust novelty selection), `LLM_MODEL_BUILDER` and `LLM_REASONING_EFFORT_BUILDER` config, and cleaned all negative ban-lists and starter-oneshot leaks from DM and generator prompts.

## [0.9.0] - 2026-12-19

### Для пользователей

- При генерации нового приключения бот теперь создает и 4 тематических героев под сеттинг (свои имена и снаряжение для Воина, Плута, Жреца и Мага, имена видны прямо на кнопках выбора класса).
- При запуске `/new_oneshot` без указания темы бот теперь подбирает случайную комбинацию сеттинга, жанра и зацепки (768 вариантов), чтобы приключения не повторялись.
- В стартовом ваншоте вместо одного и того же Торина теперь используется пул из 6 имен на каждый класс.
- Появилась команда `/rename <имя>`, чтобы любой игрок мог переименовать своего героя прямо в чате.
- Если бота удалили из чата, закрыли топик или за весь ход никто не заявил действие, партия аккуратно ставится на паузу без лишних обращений к ИИ и бесконечных повторов доставки.

### Added

- Added `ScenarioPregen` (`ScenarioGraph.pregens` with `#[serde(default)]` for full backward compatibility), `pregens` schema in `create_scenario` tool & prompt, `build_themed_pregen` + 6-name archetype pools in `dnd-rules`, `TurnCoordinator::rename_character`, thematic class button labels in `build_join_keyboard`, and `/rename <name>` command in Telegram.
- Added P0 zombie-campaign and bot-removal protections: `list_expired_open_windows` skips `left` chats, `mark_chat_left` transactionally closes open windows and clears pending outbox deliveries (also invoked from `handle_my_chat_member`), expired empty `Action` windows close cleanly with zero LLM calls and no auto-reopened window, and outbox delivery classifies `is_chat_gone` / `is_topic_gone` permanent errors via `close_open_windows_for_campaign`.

## [0.8.1] - 2026-12-19

### Для пользователей

- Пока бот генерирует новое приключение в `/new_oneshot`, сообщение ожидания каждые несколько секунд обновляется забавными репликами мастера о подготовке ловушек, улик и кубиков, а после старта автоматически убирается за собой.

### Added

- Added `GenerationProgress` live-updating status message (`edit_message_text` every 3.5s with rotating D&D quips and automatic cleanup on completion/failure) for both `/new_oneshot` and `replace_oneshot`.

## [0.8.0] - 2026-12-19

### Для пользователей

- Бот переведен на гибридную схему моделей: быстрая модель отвечает за ставки и уточняющие вопросы, а старшая модель ведет повествование и генерирует новые приключения.
- Если у бота закончится баланс или лимит API, игроки получат понятное сообщение (с опциональной ссылкой на поддержку проекта), а администратор сразу получит уведомление.

### Added

- Hybrid model routing (`LLM_MODEL_ROUTER` for `propose_stakes` / `answer_question`, `LLM_MODEL_DM` for `dm_resolution_loop` / `generate_scenario`) and optional `LLM_REASONING_EFFORT` passthrough (`ChatCompletionsRequest.reasoning_effort`) for thinking DM models such as `gemini-4-helium`.
- Structured `LlmError::BillingExhausted` detection (HTTP `402`, billing `403`, quota `429`), rate-limited admin Telegram alerts (`ADMIN_ALERT_CHAT_ID` / `ADMIN_ALERT_THREAD_ID`), and optional validated `DONATE_URL` support in billing notices, `/start`, and `/rules`.

## [0.7.1] - 2026-12-19

### Для пользователей

- Повысили стабильность генерации новых приключений в `/new_oneshot`: бот теперь надежнее собирает 5-сценовый граф с развилкой голосования и корректными идентификаторами сцен с первой попытки.

### Fixed

- Tightened `generate_scenario` system prompt with an explicit 5-scene graph skeleton, non-mixed `requires_vote` fork rules, and `escalation_steps` count alignment; normalized underscores to hyphens in scene IDs and edge targets (`normalize_scene_id`); switched validation retry to proper `tool_call`/`tool_result` feedback; added `live_llm_generate_scenario_smoke` verified against live Gemini.

## [0.7.0] - 2026-12-19

### Для пользователей

- Команда `/new_oneshot` теперь генерирует новое уникальное приключение под каждую партию: можно указать тему и тон прямо в команде (например, `/new_oneshot мрачный детектив в порту`) или запустить без параметров для случайного сюжета.
- Готовый стартовый ваншот «Тень «Пепельного рассвета»» остался доступен явно через `/new_oneshot starter` (или `/new_oneshot старт`).
- Каждое приключение сохраняется за своей партией в базе данных, переживает перезапуск бота и полностью изолировано между чатами.
- Если генерация сорвалась или вернула некорректный граф сцен, текущая активная партия остается нетронутой.

### Added & Fixed

- Closed `#31` and completed epic `#11`: added `0008_campaign_scenarios.sql` (SQLite + PostgreSQL), atomic `ScenarioGraph` persistence inside `Storage::create_oneshot` transaction, `ScenarioGraph::version` and strict `validate_generated()` (vote-fork integrity, clock steps alignment, scene reachability from start, ID/length bounds), `TurnCoordinator::generate_scenario` (`create_scenario` tool + validation retry + theme sanitization), per-chat generation guard + TOCTOU re-checks, per-campaign scenario loading across all turn/vote/resume/map paths, and `/new_oneshot [тема | starter]` UX in Telegram.

## [0.6.0] - 2026-12-19

### Для пользователей

- Ответы AI-мастера стали живее и разнообразнее: бот учитывает три предыдущих ответа, чтобы не повторять одни и те же зачины и штампы, и строже следит за естественным русским языком.
- В групповой партии после каждого броска, подтверждения или голоса бот показывает, кто уже готов, кого еще ждут и кто на паузе; табло `/status` теперь отображает и текущие голоса.
- Во время голосования за маршрут можно задать мастеру уточняющий вопрос реплаем: он ответит по знаниям героев, не тратя ход и не засчитывая голос.
- Если ответить реплаем на старое сообщение из уже закрытого окна, бот не запишет действие задним числом, а подскажет текущую сцену и последние изменения.

### Added & Fixed

- Closed `#18` (natural Russian DM style + anti-repetition): added `GameEvent::DmNarrated` (persisted per resolved action window, truncated safely to 800 chars, passed as a non-instruction reference user message on subsequent turns) and upgraded `dm_system_prompt` style/grammar guidance. Note: campaigns that record `DmNarrated` events require `v0.6.0+` (no downgrade to `v0.5.x`).
- Closed `#15` (multiplayer Telegram turn windows): `WindowKind::Vote` replies route strictly through `answer_question` without consuming votes or failing with `WrongWindowKind`; `actions_digest` resolves hero names alongside `user_id`; `dm_system_prompt` adds multiplayer fairness/conflict/split rules when 2+ heroes are active; `format_scoreboard` supports vote windows; `format_waiting_summary` shows ready/waiting/paused players with window-ID guard; `record_window_prompt_message` (optimistic-lock retry on first chunk) powers late-reply detection with recent summary facts.

## [0.5.0] - 2026-12-18

### Для пользователей

- Новые ваншоты теперь работают на упрощенных правилах Rules-Lite по умолчанию: формулу и модификатор броска считает сам движок по листу героя, а при 0 HP герой автоматически теряет сознание до помощи союзников.
- На информационные вопросы к мастеру бот отвечает сразу без траты хода, а для безопасных действий без броска показывает кнопку «Ок, подтвердить действие».
- При старте ваншота и выборе класса бот показывает карточку героя (HP, AC, характеристики и снаряжение); сменить класс можно кнопками до первого хода.
- Голосования за маршрут больше не спойлерят заметки мастера, команда `/map` показывает карту текущей сцены, а активная партия защищена от случайного перезапуска через `/new_oneshot`.
- Запущены часы ритуала, многоходовый финал по разрешению конфликта, накопление фактов между ходами и повторная доставка итогов при сбоях Telegram.

### Added & Fixed

- Merged contributor PRs `#30` (`#21` deterministic route votes & `player_intro`), `#28` (`#24` scene-aware `/map`), `#29` (`#25` atomic active oneshot restart guard), and `#16` (`docs/proposals/ai-gm-product.md`).
- Closed all P0 issues (`#12`, `#13`, `#14`, `#20`, `#22`, `#26`) plus `#19`, `#23`, `#27`: `RulesetKind::RulesLite` default, engine-computed roll formulas via `dnd_rules::create_ruleset`, `answer_question` without consuming turn slots, cumulative `EpisodeSummary` memory, `finish_campaign` multi-turn finale, `FrontClock` (`GameEvent::ClockAdvanced` + `advance_clock`), `pending_deliveries` outbox (`0007`), hero card & pre-turn class switching, and Markdown heading conversion in `render_dm_html`.

## [0.4.2] - 2026-12-18

### Для пользователей

- В одном и том же чате или топике теперь можно запускать новые партии через `/new_oneshot` после завершения предыдущего ваншота.

### Fixed

- Migration `0006_multiple_campaigns_per_chat` (SQLite + PostgreSQL): removed `UNIQUE` constraint on `campaigns.telegram_chat_id`, added ordered `get_campaign_by_chat` lookup, and closed stale open windows when starting a new oneshot in the same chat.
- Enabled `reqwest-blocking-client` on `opentelemetry-otlp` so OTLP/HTTP `BatchSpanProcessor` exports traces to Tempo cleanly (verified by local HTTP export test).

## [0.4.1] - 2026-12-18

### Для пользователей

- Исправлено форматирование ответов мастера в Telegram: жирный текст, курсив и код отображаются аккуратно без сырых звездочек и разделителей.
- Мастер активнее обновляет HP, состояния и предметы героев при опасных сценах и находках.

### Fixed

- Safe Markdown-to-Telegram-HTML renderer (`render_dm_html`) for DM narration and catch-ups, eliminating literal `**bold**`, `*italic*`, and `***` artifacts.
- Normalized OTLP HTTP traces endpoint (`normalize_otlp_traces_endpoint` appending `/v1/traces`) with explicit exporter error logging for Tempo trace delivery.

## [0.4.0] - 2026-12-18

### Для пользователей

- Стартовый ваншот теперь доигрывается до полноценного финального хода на чердаке «Кривого ключа» с эпилогом, итоговой сводкой и выгрузкой хроники через `/export`.
- Мастер видит реальные HP, AC и состояния героев, автоматически меняет HP, предметы и состояния в ходе партии и показывает блок «Состояние отряда» в итоге каждого хода.
- При переходе в новую сцену бот сразу показывает ее вводную и вопрос «Что делаете?».
- Обновлен формат `/changelog` и анонсов релизов: спокойный стиль без лишних эмодзи и без предпросмотра ссылок.

### Added

- Playable finale window (`current_is_finale` checked before transition, `is_campaign_finished` flag, finale epilogue prompt, and party completion footer in Telegram).
- Deterministic `set_condition` DM tool with Russian condition labels, party roster injection (`user_id`, HP, AC, conditions) into `dm_system_prompt`, and `state_changes` summary rendered in `format_resolution`.
- `#[tracing::instrument]` spans on Telegram handlers for Tempo distributed tracing.

### Changed

- Disabled Telegram link previews (`LinkPreviewOptions { is_disabled: true }`) in `send_text_html` and switched `/changelog` (last 2 releases) and release announcements to the calm `slovobot-pro` format without emojis.

## [0.3.1] - 2026-12-18

### Для пользователей

- Поддержка топиков в группах-форумах (Forum Topics): бот отвечает, присылает карты, итоги ходов и анонсы обновлений строго в выбранный топик, не засоряя General.
- Новая команда `/topic` переносит партию в текущий топик форума.
- В приветственном сообщении теперь прямо указано, что права администратора боту не нужны, а Privacy Mode включен (бот не читает обычную переписку).

### Added

- Telegram Forum Topics (`ChatTarget`, `message_thread_id` guarded by `is_topic_message`, automatic General fallback on `TOPIC_CLOSED` / `message thread not found`, `/topic` command, and `forum_topic_created` false-reply filter).
- Migration `0005_topics_and_backfill.sql` (SQLite and PostgreSQL 19) adding `campaigns.telegram_thread_id`, `bot_chats.changelog_thread_id`, and idempotent backfill of `bot_chats` from existing `campaigns`.
- `.release-surfaces.yml` configuration for automated post-release documentation and SEO/GEO surface checks.

## [0.3.0] - 2026-12-18

### Для пользователей

- Бот теперь сам убирает за собой служебный шум (справку `/help` и `/rules`, технические ошибки, старые карточки ставок и табло `/status`) через 5 минут, но никогда не трогает сцены мастера, итоги ходов, карты и сообщения игроков.
- Настроить время уборки можно командой `/cleanup 300` (от 10 до 3600 секунд) или отключить через `/cleanup off`.
- Со старых карточек ставок и завершенных голосований автоматически снимаются кнопки, чтобы в истории чата не копились нерабочие кнопки.
- Появились команды `/changelog` (последние обновления бота простым языком), `/changelog_post` (включить или выключить анонсы новых версий в чате) и `/changelog_status`.

### Added

- Per-chat service message auto-cleanup (`CleanupTracker`, migration `0004_chat_settings.sql` for SQLite and PostgreSQL 19, default 300s TTL, 60s transient error TTL, inline button pruning on resolved stakes/votes, `/cleanup` command).
- Embedded release changelog parser and startup announcement broadcaster (`/changelog`, `/changelog_post`, `/changelog_status`, enabled by default for active groups with idempotent `last_announced_version` tracking).
- Telemetry counters `ironscribe_cleanup_deleted_total`, `ironscribe_cleanup_cancelled_total`, and `ironscribe_changelog_announced_total`.

## [0.2.0] - 2026-12-17

### Для пользователей

- Добавлен внутренний мониторинг стабильности бота, скорости ответов мастера и честности бросков d20.

### Added

- Full observability crate (`dnd-telemetry`) with structured JSON/pretty logging (`LOG_FORMAT`), OpenMetrics/Prometheus `/metrics`, DB-backed `/healthz`, and loopback `/admin/stats` JSON business API on `METRICS_BIND` (`127.0.0.1:9096`).
- OpenTelemetry OTLP/HTTP trace exporter (`OTEL_EXPORTER_OTLP_ENDPOINT`) for Tempo/Jaeger and optional Sentry/GlitchTip error reporting (`SENTRY_DSN`).
- Persistent Telegram chat registry (`bot_chats` migration `0003` for SQLite and PostgreSQL 19) tracking installed/active/left chats, turns, rolls, commands, and last activity, plus business-event logs (`target="ironscribe::biz"`), LLM latency/token metrics, and d20 fairness counters.
- Provisioned Grafana dashboard template (`deploy/grafana/ironscribe-overview.json`) with KPI cards, chat/campaign tables, Loki business-event stream, and Tempo trace search.

## [0.1.1] - 2026-12-17

### Added

- Explicit outbound proxy support (`HTTPS_PROXY` and `TELEGRAM_PROXY`) for both Telegram Bot API and OpenAI-compatible LLM clients.
- Group-join welcome message (`my_chat_member`), plain-Russian `/rules` and `/help` guides without technical jargon, and automatic command menu registration.

## [0.1.0] - 2026-12-17

### Added

- Cargo workspace in Rust (edition 2024, `#![forbid(unsafe_code)]`) split into domain, rules, storage, memory, AI, engine, i18n, tactical map, Telegram, and CLI crates.
- Deterministic dice expression parser and CSPRNG roller with anti-DoS caps and compact output (`1d20 [15] + 3 = 18`).
- D&D 5e rulesets for SRD 2014, SRD 2024, and Rules-Lite, plus four starter level-1 pregen heroes, concentration checks, reactions, opportunity attacks, and a 6-monster SRD bestiary.
- Character JSON importer supporting native Ironscribe sheets, Foundry VTT `dnd5e` actor exports, and D&D Beyond character JSON (256 KiB payload cap, tenant isolation).
- Async turn-window engine with 2h/12h/24h presets, reply-to-scene action capture, edit-in-place stakes cards, group voting with tie-breakers, safe `/pause` and `/resume` catch-ups, `/extend`, and `/export` to Markdown.
- Dual storage backends for SQLite (WAL + FTS5) and PostgreSQL 19 (JSONB + GIN full-text search) with optimistic locking and automatic migrations.
- OpenAI-compatible LLM client with SSRF host checks, `XChaCha20-Poly1305` BYOK key encryption, and multi-turn `extra_content` (`thought_signature`) forwarding for thinking models.
- Pure-Rust 2D tactical battlemap renderer (`dnd-map` on `tiny-skia 0.12`) with 5e Chebyshev distance, line of sight, half/three-quarters cover, AoE templates, and `/map` PNG delivery in Telegram.
- Hardened multi-stage distroless `Dockerfile`, `docker-compose.yml` for SQLite and PostgreSQL 19, and GitHub Actions CI/CD (tests, Cargo Deny, Hadolint, actionlint, Trivy, GHCR releases, and GitHub Pages).
