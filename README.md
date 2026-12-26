# Ironscribe

[Русская версия](README.ru.md) | [Project page](https://websanya.github.io/ironscribe/)

Ironscribe is an open-source Telegram bot for asynchronous D&D 5e games. An AI Dungeon Master narrates scenes and plans adventures. The Rust engine rolls the dice, applies the rules, tracks turns and character sheets, and draws tactical maps.

## Why it exists

Tabletop bots in real Telegram groups usually break in two ways. Either the bot jumps into casual chatter and floods the group, or the LLM invents fake dice results and stalls the whole party waiting on one quiet player.

Ironscribe keeps Telegram Group Privacy enabled so players discuss plans freely without triggering the bot. In groups, you commit an action by replying to the current scene; in direct messages, you can write actions directly. The bot shows the check, modifier breakdown, DC, failure stakes, and optional safe fallback before you click roll on freeform replies, while preset scene buttons run instant 1-tap checks (including an urgent boss-telegraph dodge). Both paths use a local CSPRNG roll from Rust, and the turn closes on schedule or once every active player is ready.

## What it does

- Deterministic dice parser and CSPRNG roller (`1d20 [15] + 3 = 18`) with anti-DoS caps on dice count, sides, and expression length.
- Stakes-before-roll protocol with four outcomes (critical success, full success, success with a cost, failure) on freeform replies, engine-computed modifiers from hero stats and conditions, edit-in-place stakes cards, and a `Safe` button when a no-roll path exists; preset scene buttons run instant 1-tap Rust CSPRNG checks with a compact roll card, including an urgent boss-telegraph dodge.
- Combat against a 10-monster CC-BY-4.0 SRD bestiary (`goblin`, `skeleton`, `wolf`, `bandit`, `orc`, `cultist`, `bugbear`, `ogre`, `cult_fanatic`, `wight`) with deterministic enemy attacks against hero AC, two-phase bosses with telegraphed save attacks, a 1 HP survival floor for full-HP heroes outside Brutal tone (a single hit cannot drop them straight to `0 HP`), and counter-attack staggers on hero critical hits and boss phase-2 transitions.
- Class signature abilities and spell slots (`●●○`) in `/hero` for Fighter, Rogue, Cleric, and Wizard, party Aid and Revive for unconscious (`0 HP`) allies, Inspiration on a natural 20 (spendable for Advantage, `2d20kh1`), and complications on a natural 1.
- Async turn windows (2h, 12h, or 24h) with early close, 1-hour deadline reminders on 2h windows, a single early warm reminder 20 minutes into 12h/24h windows when part of the party is ready or 45 minutes when nobody has acted yet, `/extend` for owners, safe `/pause` and `/resume` catch-ups, AFK auto-pause, group voting where silence never counts as a vote, and `/rest` (short rest vs long rest advancing the threat clock, blocked during combat).
- Two-stage procedural adventure generator (`/new_oneshot [theme | starter]`) with three lengths (Oneshot 1 act, Evening 2 acts up to level 2, Saga 3 acts up to level 3 with perk cards), scenario memory, Chekhov's gun story hooks, themed pregen heroes, scene tracks (negotiation, chase, heist flashbacks, investigation), faction standing (`-3..+3`), and a bundled 5-scene starter adventure.
- Epistemic episode summaries (`/summary`) separating pinned clues/leads from facts, hypotheses, and open questions, plus `/export` to Markdown.
- Pure-Rust 2D battlemap renderer (`dnd-map` on `tiny-skia`) with 5e distances, line of sight, cover, AoE templates, Latin/Cyrillic 3x5 glyphs, and `/map` PNG delivery.
- Telegram Bot API 10.5 styled and disabled inline buttons, ephemeral group `/hero` cards (with a button to share with the party), non-leaking personal DM secrets with a private DM deep-link fallback, opt-in `/tags on|off` (restores prior tags after the finale, requires the tag-management permission for the bot), Forum Topics (`/topic`), group-to-supergroup migration, and `/cleanup` for the bot's own service messages.
- Optional disabled-by-default Telegram Stars (`XTR` via `/donate`, `/paysupport`, `/terms`, admin `/refund`) and private-DM `/byok` (`XChaCha20-Poly1305` encryption with SSRF protection).
- Dual storage backends for SQLite (dual-pool WAL + FTS5) and PostgreSQL 19 (JSONB + GIN), plus dual-stack observability (`/metrics` OpenMetrics with the privacy-safe `ironscribe_play_*` play funnel, zero-PII `GET /metrics.json` for Zabbix or HTTP JSON agents, flat JSON logs for Loki including the `ironscribe::play` funnel, test-chat marking via `TEST_CHAT_IDS` with `is_test` and organic business stats, Grafana panels for `p90` latency, `/healthz`, fail-closed `/admin/stats`, OTLP traces for Tempo, GlitchTip/Sentry, and Grafana dashboards in `deploy/grafana/`).

## Non-goals in v0.18.0

- No Telegram Mini App UI yet.
- No voice-to-text transcription.
- No open-for-all or player-prompted AI image generation in chats (background AI scene covers run only in operator-allowlisted `LIVE_ILLUSTRATED_CHAT_IDS` when `LLM_MODEL_IMAGE` is set, capped at 4 covers per adventure; other chats can enable reviewed local covers via `/illustrations`).
- No hidden GM dice rolls behind a screen (every roll is shown with its breakdown in the chat where the action is declared).
- No non-SRD proprietary D&D content (bundled mechanics follow CC-BY-4.0 SRD 5.1 and 5.2).

## Quick start

Copy `.env.example` to `.env` and set `TELEGRAM_BOT_TOKEN`, `LLM_BASE_URL`, `LLM_API_KEY`, and `LLM_MODEL_DM` (any OpenAI-compatible API works, including Google AI Studio, OpenRouter, OpenAI, or local Ollama with `LLM_ALLOW_PRIVATE_URLS=true`). Optionally set `LLM_MODEL_ROUTER` for faster stakes routing, `HTTPS_PROXY` / `TELEGRAM_PROXY` for outbound proxies, and `ADMIN_STATS_TOKEN` if you connect Grafana Infinity.

Run with Docker Compose (SQLite profile):

```bash
cp .env.example .env
# Edit .env with your Telegram bot token and LLM API key
docker compose --profile sqlite up -d
```

Or run with PostgreSQL 19:

```bash
docker compose --profile postgres up -d
```

Or build from source (Rust 1.94+):

```bash
cargo build --release --locked -p dnd-app
set -a && source .env && set +a
./target/release/ironscribe
```

## Telegram commands

- `/start` shows the quick guide (tailored for groups vs direct messages), supports deep-link payloads, and adds a quick-starter button that launches a ready-made oneshot instantly with no generation wait; when a campaign is already active it redirects to the current scene instead of starting a duplicate.
- `/rules` or `/help` prints the plain-language gameplay guide.
- `/new_oneshot [theme | starter]` opens the 1/2/3-act format picker (or generates from a theme / launches the bundled starter oneshot); with an empty theme the picker adds a ready-made oneshot row that starts instantly without generation.
- `/join [class]` opens the class picker keyboard or joins directly (`fighter`, `rogue`, `cleric`, `wizard`). In groups, non-members who reply to an active turn or tap a scene button receive a join card queued for `/cleanup` (45s per-chat cooldown), while paused members see a `/resume` hint.
- `/hero` shows your hero sheet (class abilities, spell slots, HP, AC, conditions, modifiers, and inventory) as an ephemeral message in groups with a button to share with the party, and `/rename <name>` renames your hero.
- `/rest` opens a short or long party rest when no living enemies remain in the scene (long rest restores spell slots and advances the threat clock).
- `/status` prints who already acted and how much time remains.
- `/summary` shows pinned clues, active leads, and episode facts.
- `/map` renders and sends the current tactical battlemap as PNG.
- `/pause` and `/resume` pause your hero safely and deliver a short catch-up on return.
- `/extend` adds 6 hours to the active turn deadline (campaign owner or Co-DM).
- `/export` sends heroes, episode summary, and narrative chronicle as a Markdown file.
- `/cleanup [seconds | off]` configures automatic deletion of service messages (group admins).
- `/brief [on|off]` switches between compact single-card turn posts (with an inline button for paginated ephemeral or DM turn details) and full multi-chunk narrative posts.
- `/illustrations [on|off|default]` opts this chat in or out of scene covers (group admins in groups, any member in DMs). `default` is on for `LIVE_ILLUSTRATED_CHAT_IDS` (groups and DMs) and `ILLUSTRATED_CHAT_IDS` (groups only), and off everywhere else. Background AI covers need both `LIVE_ILLUSTRATED_CHAT_IDS` and `LLM_MODEL_IMAGE`; without the model, those chats get reviewed local covers. Up to 4 covers per adventure, works with `/brief on`.
- `/topic` binds the active party to the current Forum Topic.
- `/tags on|off` enables or disables opt-in role tags for group members and restores prior tags after the finale (group admins; requires the tag-management permission for the bot).
- `/donate`, `/paysupport`, and `/terms` cover optional Telegram Stars (`XTR`) support, payment help, and terms; `/refund` handles admin refunds (all disabled by default).
- `/byok` stores an encrypted per-chat LLM key (`XChaCha20-Poly1305`) in private DMs only with SSRF protection (disabled by default).
- `/changelog`, `/changelog_post`, and `/changelog_status` show recent release notes and toggle release announcements.

## Workspace layout

- `crates/dnd-domain` holds core models, dice parser, scenario graph, turn windows, and epistemic memory types.
- `crates/dnd-rules` implements SRD 2014, SRD 2024, Rules-Lite, pregens, combat rules, SRD bestiary, and JSON importers.
- `crates/dnd-storage` provides SQLite and PostgreSQL 19 repositories with migrations, atomic turn commits, outbox claims, and full-text search.
- `crates/dnd-ai` wraps OpenAI-compatible providers, DNS/host SSRF guards, thinking-model `extra_content` passthrough, and `XChaCha20-Poly1305` key encryption.
- `crates/dnd-engine` coordinates turn windows, procedural scenario generation, stakes proposals, dice rolls, and strict tool-calling loops.
- `crates/dnd-map` handles 2D grids, line of sight, cover, AoE templates, and pure-Rust PNG rendering.
- `crates/dnd-telemetry` serves OpenMetrics `/metrics`, zero-PII `GET /metrics.json`, `/healthz`, fail-closed `/admin/stats`, structured Loki JSON logs with `trace_id` (including `target="ironscribe::play"` funnel events), OTel traces, and Sentry reporting.
- `crates/dnd-telegram` runs the throttled `teloxide` + `tg-raw` bot adapter, outbox delivery, deadline reminders, and sweeper.
- `crates/dnd-app` ships the `ironscribe` binary (including `--migrate-only` and `--healthcheck`).

## Security and licensing

Report vulnerabilities privately via [SECURITY.md](SECURITY.md). Rules attributions live in [ATTRIBUTION.md](ATTRIBUTION.md). Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
