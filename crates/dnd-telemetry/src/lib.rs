//! Full observability for Ironscribe:
//! - Cardinality-safe Prometheus/OpenMetrics (`GET /metrics`)
//! - O(1)-friendly health probe with DB timeout & sweeper liveness (`GET /healthz`)
//! - Fail-closed per-chat and per-campaign business summary JSON for Grafana Infinity (`GET /admin/stats`)
//! - Structured JSON logs with `trace_id`/`span_id` for Alloy -> Loki (`LOG_FORMAT=json`)
//! - Optional OpenTelemetry OTLP traces for Tempo (`OTEL_EXPORTER_OTLP_ENDPOINT`)
//! - Optional GlitchTip/Sentry error reporting (`SENTRY_DSN`)

#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use dnd_storage::{BusinessStats, Storage};
use opentelemetry::KeyValue;
use opentelemetry::trace::{TraceContextExt as _, TracerProvider as _};
use opentelemetry_otlp::WithExportConfig;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::trace::SdkTracerProvider;
use prometheus_client::encoding::text::encode;
use prometheus_client::encoding::{EncodeLabelSet, EncodeLabelValue};
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::histogram::{Histogram, exponential_buckets};
use prometheus_client::registry::Registry;
use serde::Serialize;
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

static LOG_PII_ENABLED: AtomicBool = AtomicBool::new(false);
static PII_PSEUDONYM_KEY: OnceLock<[u8; 32]> = OnceLock::new();

const HEALTHZ_DB_TIMEOUT: Duration = Duration::from_millis(1_500);
const SWEEPER_GRACE_SECS: u64 = 90;
const SWEEPER_STALE_SECS: u64 = 120;
const ADMIN_STATS_STALE_MS: u64 = 120_000;

#[derive(Debug, Clone)]
pub struct TelemetryConfig {
    pub log_format: String,
    pub otel_endpoint: Option<String>,
    pub service_name: String,
    pub environment: String,
    pub sentry_dsn: Option<String>,
    pub version: String,
    pub db_backend: String,
    pub log_pii: bool,
    pub pii_pseudonym_key: Option<String>,
}

pub struct TelemetryGuard {
    sentry: Option<sentry::ClientInitGuard>,
    tracer_provider: Option<SdkTracerProvider>,
}

impl TelemetryGuard {
    /// Explicitly flush and shut down OpenTelemetry and Sentry exporters.
    ///
    /// Call this synchronously **after** the Tokio runtime exits so blocking OTLP
    /// exporters flush safely without panicking inside an async context.
    pub fn shutdown(mut self) {
        self.flush_inner();
    }

    fn flush_inner(&mut self) {
        if let Some(provider) = self.tracer_provider.take() {
            // `shutdown()` flushes pending spans once under the exporter's bounded timeout.
            let _ = provider.shutdown();
        }
        if let Some(sentry_guard) = self.sentry.take() {
            let _ = sentry_guard.flush(Some(Duration::from_secs(3)));
        }
    }
}

impl Drop for TelemetryGuard {
    fn drop(&mut self) {
        self.flush_inner();
    }
}

/// Normalize an OTLP HTTP traces endpoint: trim, strip trailing `/`, and
/// append `/v1/traces` unless already present. Preserves optional `?query`.
#[must_use]
pub fn normalize_otlp_traces_endpoint(endpoint: &str) -> String {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let (base, query) = match trimmed.split_once('?') {
        Some((base, query)) => (base, format!("?{query}")),
        None => (trimmed, String::new()),
    };
    let base = base.trim_end_matches('/');
    if base.ends_with("/v1/traces") {
        format!("{base}{query}")
    } else {
        format!("{base}/v1/traces{query}")
    }
}

/// Extract current OpenTelemetry `(trace_id, span_id)` as lowercase hex strings
/// (or empty strings if tracing is disabled / no active span).
#[must_use]
pub fn current_otel_trace_ids() -> (String, String) {
    let ctx = tracing::Span::current().context();
    let span_ref = ctx.span();
    let sc = span_ref.span_context();
    if sc.is_valid() {
        (sc.trace_id().to_string(), sc.span_id().to_string())
    } else {
        (String::new(), String::new())
    }
}

/// Initialize tracing (JSON or pretty), optional OpenTelemetry OTLP exporter, and optional GlitchTip/Sentry.
///
/// Must be called from synchronous `main()` **before** creating the Tokio runtime so
/// `sentry::init` installs its transport cleanly.
#[must_use]
pub fn init_telemetry(cfg: &TelemetryConfig) -> TelemetryGuard {
    LOG_PII_ENABLED.store(cfg.log_pii, Ordering::Relaxed);
    if let Some(raw_key) = cfg
        .pii_pseudonym_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let _ = PII_PSEUDONYM_KEY.set(sha256_bytes(raw_key));
    }
    let sentry_guard = cfg
        .sentry_dsn
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|dsn| {
            let mut opts = sentry::ClientOptions::default();
            opts.release = Some(cfg.version.clone().into());
            opts.environment = Some(cfg.environment.clone().into());
            sentry::init((dsn, opts))
        });

    let tracer_provider = cfg
        .otel_endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|endpoint| {
            let endpoint = normalize_otlp_traces_endpoint(endpoint);
            let exporter = match opentelemetry_otlp::SpanExporter::builder()
                .with_http()
                .with_endpoint(endpoint.as_str())
                .with_timeout(Duration::from_secs(3))
                .build()
            {
                Ok(exporter) => exporter,
                Err(err) => {
                    eprintln!("dnd-telemetry: OTLP exporter build failed for `{endpoint}`: {err}");
                    return None;
                }
            };
            let resource = Resource::builder()
                .with_service_name(cfg.service_name.clone())
                .with_attribute(KeyValue::new(
                    "deployment.environment.name",
                    cfg.environment.clone(),
                ))
                .with_attribute(KeyValue::new("service.version", cfg.version.clone()))
                .build();
            Some(
                SdkTracerProvider::builder()
                    .with_batch_exporter(exporter)
                    .with_resource(resource)
                    .build(),
            )
        });

    let mut env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    // Prevent OTel HTTP exporter / internal client spans from creating self-feedback loops.
    for directive in [
        "hyper=off",
        "h2=off",
        "reqwest=off",
        "tower=off",
        "opentelemetry=off",
        "opentelemetry_sdk=off",
        "opentelemetry_otlp=off",
    ] {
        if let Ok(parsed) = directive.parse() {
            env_filter = env_filter.add_directive(parsed);
        }
    }

    let fmt_layer = if cfg.log_format.eq_ignore_ascii_case("json") {
        tracing_subscriber::fmt::layer()
            .json()
            .flatten_event(true)
            .with_current_span(true)
            .with_span_list(false)
            .boxed()
    } else {
        tracing_subscriber::fmt::layer().boxed()
    };

    let otel_layer = tracer_provider.as_ref().map(|provider| {
        let tracer = provider.tracer(cfg.service_name.clone());
        tracing_opentelemetry::layer().with_tracer(tracer)
    });

    #[allow(deprecated)]
    let sentry_layer = sentry_guard.as_ref().map(|_| sentry_tracing::layer());

    let _ = tracing_subscriber::registry()
        .with(env_filter)
        .with(fmt_layer)
        .with(otel_layer)
        .with(sentry_layer)
        .try_init();

    TelemetryGuard {
        sentry: sentry_guard,
        tracer_provider,
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelValue)]
pub enum UpdateKind {
    Message,
    EditedMessage,
    CallbackQuery,
    MyChatMember,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelValue)]
pub enum ChatTypeLabel {
    Private,
    Group,
    Supergroup,
    Channel,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelValue)]
pub enum CommandLabel {
    Start,
    Help,
    Rules,
    NewOneshot,
    Join,
    Hero,
    Rename,
    Pause,
    Resume,
    Status,
    Summary,
    Map,
    Extend,
    Export,
    Cleanup,
    Changelog,
    ChangelogPost,
    ChangelogStatus,
    Topic,
    Rest,
    Tags,
    Donate,
    PaySupport,
    Terms,
    Byok,
    Refund,
    Brief,
    Illustrations,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelValue)]
pub enum OutcomeLabel {
    Ok,
    Error,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelValue)]
pub enum MembershipEventLabel {
    Added,
    Removed,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelValue)]
pub enum WindowCloseLabel {
    Early,
    Timeout,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelValue)]
pub enum TokenDirection {
    Input,
    Output,
    Cached,
    Reasoning,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelValue)]
pub enum ActiveWindowLabel {
    H24,
    D7,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, EncodeLabelValue)]
pub enum GameModeLabel {
    D20,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, EncodeLabelValue)]
pub enum PartySizeLabel {
    Solo,
    Duo,
    SmallGroup,
    LargeGroup,
}

impl PartySizeLabel {
    #[must_use]
    pub const fn from_count(count: usize) -> Self {
        match count {
            0 | 1 => Self::Solo,
            2 => Self::Duo,
            3 | 4 => Self::SmallGroup,
            _ => Self::LargeGroup,
        }
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, EncodeLabelValue)]
pub enum InputSourceLabel {
    System,
    TextReply,
    SceneButton,
    Callback,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, EncodeLabelValue)]
pub enum PlayStageLabel {
    UiReply,
    OverdueCloseLag,
    CommitToDelivery,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, EncodeLabelValue)]
pub enum PlayEventLabel {
    LobbyOpened,
    CampaignStarted,
    CampaignFinished,
    CampaignPaused,
    PlayerPaused,
    CampaignAbandoned,
    SceneDelivered,
    FinaleDelivered,
    DeliveryFailed,
    DeliveryDead,
    SlotStarted,
    SlotConfirmed,
    SlotCancelled,
    SlotDroppedDeadline,
    AssistConfirmed,
    ProposalOffered,
    ProposalSelected,
    ItemSpent,
    /// Counts delivered item-button impressions (not unique offers).
    ItemOffered,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, EncodeLabelValue)]
pub enum PostKindLabel {
    Start,
    LocationEntry,
    TurnOutcome,
    Reward,
    Rest,
    UrgentCombat,
    Twist,
    Vote,
    PauseSummary,
    Finale,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, EncodeLabelValue)]
pub enum PostBudgetOutcomeLabel {
    WithinBudget,
    JournalOverflow,
    Clamped,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, EncodeLabelValue)]
pub enum PhotoSourceLabel {
    Catalog,
    LiveAi,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, EncodeLabelValue)]
pub enum PhotoOutcomeLabel {
    Applied,
    CapReached,
    ApiError,
    NetworkError,
    Timeout,
    GenerationError,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct BuildInfoLabels {
    version: String,
    db_backend: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct UpdateLabels {
    kind: UpdateKind,
    chat_type: ChatTypeLabel,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct CommandLabels {
    command: CommandLabel,
    outcome: OutcomeLabel,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct MembershipLabels {
    event: MembershipEventLabel,
    chat_type: ChatTypeLabel,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct WindowCloseLabels {
    reason: WindowCloseLabel,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct D20FaceLabels {
    face: u8,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct LlmRequestLabels {
    model: String,
    stage: &'static str,
    outcome: OutcomeLabel,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct LlmCostLabels {
    model: String,
    stage: &'static str,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct TokenLabels {
    model: String,
    stage: &'static str,
    direction: TokenDirection,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct DbOpLabels {
    op: &'static str,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct TgApiLabels {
    method: &'static str,
    outcome: OutcomeLabel,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct ActiveWindowLabels {
    window: ActiveWindowLabel,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct ChatStatusLabels {
    status: &'static str,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct PlayStageLabels {
    mode: GameModeLabel,
    party_size: PartySizeLabel,
    stage: PlayStageLabel,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct PlayEventLabels {
    mode: GameModeLabel,
    party_size: PartySizeLabel,
    source: InputSourceLabel,
    event: PlayEventLabel,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct PostBudgetLabels {
    mode: GameModeLabel,
    kind: PostKindLabel,
    outcome: PostBudgetOutcomeLabel,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct PhotoOutcomeLabels {
    mode: GameModeLabel,
    source: PhotoSourceLabel,
    reason: PhotoOutcomeLabel,
}

pub struct Metrics {
    registry: Registry,
    started_at: Instant,
    version: String,
    telegram_updates: Family<UpdateLabels, Counter>,
    commands: Family<CommandLabels, Counter>,
    membership_events: Family<MembershipLabels, Counter>,
    chats_gauge: Family<ChatStatusLabels, Gauge>,
    chats_active_gauge: Family<ActiveWindowLabels, Gauge>,
    chats_zero_turns_gauge: Gauge,
    campaigns_gauge: Gauge,
    resolved_turns_gauge: Gauge,
    open_windows_gauge: Gauge,
    outbox_pending_gauge: Gauge,
    outbox_dead_gauge: Gauge,
    characters_gauge: Gauge,
    turns_submitted: Counter,
    actions_edited: Counter,
    windows_closed: Family<WindowCloseLabels, Counter>,
    votes_cast: Counter,
    dice_rolls: Counter,
    d20_faces: Family<D20FaceLabels, Counter>,
    map_renders: Counter,
    llm_requests: Family<LlmRequestLabels, Counter>,
    llm_tokens: Family<TokenLabels, Counter>,
    llm_cost_usd_micros: Family<LlmCostLabels, Counter>,
    llm_duration: Family<LlmRequestLabels, Histogram>,
    llm_inflight: Gauge,
    llm_consecutive_errors: AtomicU64,
    llm_consecutive_errors_gauge: Gauge,
    turn_resolution_duration: Histogram,
    db_query_duration: Family<DbOpLabels, Histogram>,
    db_conflicts: Counter,
    db_busy: Counter,
    tg_api_duration: Family<TgApiLabels, Histogram>,
    tg_429: Counter,
    tg_polling_errors: Counter,
    consecutive_polling_errors: AtomicU64,
    sweeper_tick_duration: Histogram,
    last_sweeper_tick_ms: AtomicU64,
    cleanup_deleted: Counter,
    cleanup_cancelled: Counter,
    changelog_announced: Counter,
    play_stage_duration: Family<PlayStageLabels, Histogram>,
    play_events: Family<PlayEventLabels, Counter>,
    play_post_budget: Family<PostBudgetLabels, Counter>,
    play_photo_outcomes: Family<PhotoOutcomeLabels, Counter>,
    rt_updates_total: AtomicU64,
    rt_commands_ok_total: AtomicU64,
    rt_commands_error_total: AtomicU64,
    rt_turns_submitted_total: AtomicU64,
    rt_dice_rolls_total: AtomicU64,
    rt_windows_closed_ready_total: AtomicU64,
    rt_windows_closed_timeout_total: AtomicU64,
    rt_llm_calls_ok_total: AtomicU64,
    rt_llm_calls_error_total: AtomicU64,
    rt_llm_cost_usd_micros_total: AtomicU64,
    rt_llm_inflight: AtomicU64,
    rt_tg_api_errors_total: AtomicU64,
    rt_tg_429_total: AtomicU64,
    rt_db_busy_total: AtomicU64,
    rt_db_conflicts_total: AtomicU64,
    rt_polling_errors_total: AtomicU64,
    pf_lobby_opened: AtomicU64,
    pf_campaign_started: AtomicU64,
    pf_campaign_finished: AtomicU64,
    pf_campaign_abandoned: AtomicU64,
    pf_player_paused: AtomicU64,
    pf_slot_offered: AtomicU64,
    pf_slot_started: AtomicU64,
    pf_slot_confirmed: AtomicU64,
    pf_slot_timed_out: AtomicU64,
    pf_item_offered: AtomicU64,
}

impl Metrics {
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn new(version: &str, db_backend: &str) -> Self {
        let mut registry = Registry::default();

        let build_info = Family::<BuildInfoLabels, Gauge>::default();
        build_info
            .get_or_create(&BuildInfoLabels {
                version: version.to_owned(),
                db_backend: db_backend.to_owned(),
            })
            .set(1);
        registry.register("ironscribe_build_info", "Build metadata", build_info);

        let telegram_updates = Family::<UpdateLabels, Counter>::default();
        registry.register(
            "ironscribe_telegram_updates",
            "Incoming Telegram updates by kind and chat type",
            telegram_updates.clone(),
        );

        let play_stage_duration =
            Family::<PlayStageLabels, Histogram>::new_with_constructor(|| {
                Histogram::new(exponential_buckets(0.05, 2.0, 15))
            });
        registry.register(
            "ironscribe_play_stage_duration_seconds",
            "Play stage latency in seconds (UI reply, overdue close lag, commit to delivery)",
            play_stage_duration.clone(),
        );

        let play_events = Family::<PlayEventLabels, Counter>::default();
        registry.register(
            "ironscribe_play_events",
            "Privacy-safe play lifecycle, slot participation, proposal, and item events",
            play_events.clone(),
        );

        let play_post_budget = Family::<PostBudgetLabels, Counter>::default();
        registry.register(
            "ironscribe_play_post_budget",
            "Short post budget compliance and overflow outcomes",
            play_post_budget.clone(),
        );

        let play_photo_outcomes = Family::<PhotoOutcomeLabels, Counter>::default();
        registry.register(
            "ironscribe_play_photo_outcomes",
            "Scene illustration cover outcomes by source and reason",
            play_photo_outcomes.clone(),
        );

        let commands = Family::<CommandLabels, Counter>::default();
        registry.register(
            "ironscribe_commands",
            "Telegram bot commands handled",
            commands.clone(),
        );

        let membership_events = Family::<MembershipLabels, Counter>::default();
        registry.register(
            "ironscribe_chat_membership_events",
            "Bot added/removed membership transitions",
            membership_events.clone(),
        );

        let chats_gauge = Family::<ChatStatusLabels, Gauge>::default();
        registry.register(
            "ironscribe_chats",
            "Known Telegram chats by status",
            chats_gauge.clone(),
        );

        let chats_active_gauge = Family::<ActiveWindowLabels, Gauge>::default();
        registry.register(
            "ironscribe_chats_active",
            "Chats with activity in rolling 24h / 7d windows",
            chats_active_gauge.clone(),
        );

        let chats_zero_turns_gauge = Gauge::default();
        registry.register(
            "ironscribe_chats_zero_turns",
            "Active chats that have not played any turn yet",
            chats_zero_turns_gauge.clone(),
        );

        let campaigns_gauge = Gauge::default();
        registry.register(
            "ironscribe_campaigns",
            "Total stored campaigns",
            campaigns_gauge.clone(),
        );

        let resolved_turns_gauge = Gauge::default();
        registry.register(
            "ironscribe_resolved_turns",
            "Total resolved turns across all campaigns",
            resolved_turns_gauge.clone(),
        );

        let open_windows_gauge = Gauge::default();
        registry.register(
            "ironscribe_open_windows",
            "Currently open turn/vote windows",
            open_windows_gauge.clone(),
        );

        let outbox_pending_gauge = Gauge::default();
        registry.register(
            "ironscribe_outbox_pending_rows",
            "Pending rows in the Telegram delivery outbox",
            outbox_pending_gauge.clone(),
        );

        let outbox_dead_gauge = Gauge::default();
        registry.register(
            "ironscribe_outbox_dead_rows",
            "Dead-letter rows in the Telegram delivery outbox",
            outbox_dead_gauge.clone(),
        );

        let characters_gauge = Gauge::default();
        registry.register(
            "ironscribe_characters",
            "Total created player characters",
            characters_gauge.clone(),
        );

        let turns_submitted = Counter::default();
        registry.register(
            "ironscribe_turns_submitted",
            "Player action replies recorded",
            turns_submitted.clone(),
        );

        let actions_edited = Counter::default();
        registry.register(
            "ironscribe_actions_edited",
            "Player action replies edited before roll",
            actions_edited.clone(),
        );

        let windows_closed = Family::<WindowCloseLabels, Counter>::default();
        registry.register(
            "ironscribe_windows_closed",
            "Turn windows closed early or by deadline timeout",
            windows_closed.clone(),
        );

        let votes_cast = Counter::default();
        registry.register(
            "ironscribe_votes_cast",
            "Group votes cast",
            votes_cast.clone(),
        );

        let dice_rolls = Counter::default();
        registry.register(
            "ironscribe_dice_rolls",
            "Deterministic Rust dice rolls",
            dice_rolls.clone(),
        );

        let d20_faces = Family::<D20FaceLabels, Counter>::default();
        registry.register(
            "ironscribe_d20_faces",
            "Distribution of natural d20 faces (1..=20) for fairness and nat20/nat1 tracking",
            d20_faces.clone(),
        );

        let map_renders = Counter::default();
        registry.register(
            "ironscribe_map_renders",
            "2D tactical PNG battlemaps rendered",
            map_renders.clone(),
        );

        let llm_requests = Family::<LlmRequestLabels, Counter>::default();
        registry.register(
            "ironscribe_llm_requests",
            "Outbound LLM requests by bucketed model and outcome",
            llm_requests.clone(),
        );

        let llm_tokens = Family::<TokenLabels, Counter>::default();
        registry.register(
            "ironscribe_llm_tokens",
            "LLM prompt and completion tokens",
            llm_tokens.clone(),
        );

        let llm_cost_usd_micros = Family::<LlmCostLabels, Counter>::default();
        registry.register(
            "ironscribe_llm_cost_usd_micros",
            "Estimated cumulative LLM cost in micro-dollars (1e-6 USD)",
            llm_cost_usd_micros.clone(),
        );

        let llm_duration = Family::<LlmRequestLabels, Histogram>::new_with_constructor(|| {
            Histogram::new(exponential_buckets(0.25, 2.0, 10))
        });
        registry.register(
            "ironscribe_llm_duration_seconds",
            "LLM request latency in seconds by model, stage and outcome",
            llm_duration.clone(),
        );

        let llm_inflight = Gauge::default();
        registry.register(
            "ironscribe_llm_inflight",
            "Currently in-flight outbound LLM requests",
            llm_inflight.clone(),
        );

        let llm_consecutive_errors_gauge = Gauge::default();
        registry.register(
            "ironscribe_llm_consecutive_errors",
            "Current streak of consecutive LLM call failures",
            llm_consecutive_errors_gauge.clone(),
        );

        let turn_resolution_duration = Histogram::new(exponential_buckets(0.5, 2.0, 9));
        registry.register(
            "ironscribe_turn_resolution_seconds",
            "End-to-end turn resolution duration in seconds",
            turn_resolution_duration.clone(),
        );

        let db_query_duration = Family::<DbOpLabels, Histogram>::new_with_constructor(|| {
            Histogram::new(exponential_buckets(0.001, 2.0, 14))
        });
        registry.register(
            "ironscribe_db_query_duration_seconds",
            "Database query latency in seconds by operation",
            db_query_duration.clone(),
        );

        let db_conflicts = Counter::default();
        registry.register(
            "ironscribe_db_conflicts",
            "Optimistic locking version conflicts in storage",
            db_conflicts.clone(),
        );

        let db_busy = Counter::default();
        registry.register(
            "ironscribe_db_busy",
            "Database busy/locked transient errors",
            db_busy.clone(),
        );

        let tg_api_duration = Family::<TgApiLabels, Histogram>::new_with_constructor(|| {
            Histogram::new(exponential_buckets(0.05, 2.0, 9))
        });
        registry.register(
            "ironscribe_tg_api_duration_seconds",
            "Telegram Bot API call latency in seconds",
            tg_api_duration.clone(),
        );

        let tg_429 = Counter::default();
        registry.register(
            "ironscribe_tg_429",
            "Telegram Bot API 429 Too Many Requests responses",
            tg_429.clone(),
        );

        let tg_polling_errors = Counter::default();
        registry.register(
            "ironscribe_tg_polling_errors",
            "Telegram long-polling errors observed by dispatcher",
            tg_polling_errors.clone(),
        );

        let sweeper_tick_duration = Histogram::new(exponential_buckets(0.01, 2.0, 10));
        registry.register(
            "ironscribe_sweeper_tick_seconds",
            "Background deadline and outbox sweeper tick duration in seconds",
            sweeper_tick_duration.clone(),
        );

        let cleanup_deleted = Counter::default();
        registry.register(
            "ironscribe_cleanup_deleted",
            "Service messages deleted by auto-cleanup",
            cleanup_deleted.clone(),
        );

        let cleanup_cancelled = Counter::default();
        registry.register(
            "ironscribe_cleanup_cancelled",
            "Scheduled cleanups cancelled due to user interaction",
            cleanup_cancelled.clone(),
        );

        let changelog_announced = Counter::default();
        registry.register(
            "ironscribe_changelog_announced",
            "Release changelog announcements delivered to chats",
            changelog_announced.clone(),
        );

        Self {
            registry,
            started_at: Instant::now(),
            version: version.to_owned(),
            telegram_updates,
            commands,
            membership_events,
            chats_gauge,
            chats_active_gauge,
            chats_zero_turns_gauge,
            campaigns_gauge,
            resolved_turns_gauge,
            open_windows_gauge,
            outbox_pending_gauge,
            outbox_dead_gauge,
            characters_gauge,
            turns_submitted,
            actions_edited,
            windows_closed,
            votes_cast,
            dice_rolls,
            d20_faces,
            map_renders,
            llm_requests,
            llm_tokens,
            llm_cost_usd_micros,
            llm_duration,
            llm_inflight,
            llm_consecutive_errors: AtomicU64::new(0),
            llm_consecutive_errors_gauge,
            turn_resolution_duration,
            db_query_duration,
            db_conflicts,
            db_busy,
            tg_api_duration,
            tg_429,
            tg_polling_errors,
            consecutive_polling_errors: AtomicU64::new(0),
            sweeper_tick_duration,
            last_sweeper_tick_ms: AtomicU64::new(0),
            cleanup_deleted,
            cleanup_cancelled,
            changelog_announced,
            play_stage_duration,
            play_events,
            play_post_budget,
            play_photo_outcomes,
            rt_updates_total: AtomicU64::new(0),
            rt_commands_ok_total: AtomicU64::new(0),
            rt_commands_error_total: AtomicU64::new(0),
            rt_turns_submitted_total: AtomicU64::new(0),
            rt_dice_rolls_total: AtomicU64::new(0),
            rt_windows_closed_ready_total: AtomicU64::new(0),
            rt_windows_closed_timeout_total: AtomicU64::new(0),
            rt_llm_calls_ok_total: AtomicU64::new(0),
            rt_llm_calls_error_total: AtomicU64::new(0),
            rt_llm_cost_usd_micros_total: AtomicU64::new(0),
            rt_llm_inflight: AtomicU64::new(0),
            rt_tg_api_errors_total: AtomicU64::new(0),
            rt_tg_429_total: AtomicU64::new(0),
            rt_db_busy_total: AtomicU64::new(0),
            rt_db_conflicts_total: AtomicU64::new(0),
            rt_polling_errors_total: AtomicU64::new(0),
            pf_lobby_opened: AtomicU64::new(0),
            pf_campaign_started: AtomicU64::new(0),
            pf_campaign_finished: AtomicU64::new(0),
            pf_campaign_abandoned: AtomicU64::new(0),
            pf_player_paused: AtomicU64::new(0),
            pf_slot_offered: AtomicU64::new(0),
            pf_slot_started: AtomicU64::new(0),
            pf_slot_confirmed: AtomicU64::new(0),
            pf_slot_timed_out: AtomicU64::new(0),
            pf_item_offered: AtomicU64::new(0),
        }
    }

    pub fn record_update(&self, kind: UpdateKind, chat_type: ChatTypeLabel) {
        self.consecutive_polling_errors.store(0, Ordering::Relaxed);
        self.rt_updates_total.fetch_add(1, Ordering::Relaxed);
        self.telegram_updates
            .get_or_create(&UpdateLabels { kind, chat_type })
            .inc();
    }

    pub fn record_command(&self, command: CommandLabel, outcome: OutcomeLabel) {
        match outcome {
            OutcomeLabel::Ok => self.rt_commands_ok_total.fetch_add(1, Ordering::Relaxed),
            OutcomeLabel::Error => self.rt_commands_error_total.fetch_add(1, Ordering::Relaxed),
        };
        self.commands
            .get_or_create(&CommandLabels { command, outcome })
            .inc();
    }

    pub fn record_membership(&self, event: MembershipEventLabel, chat_type: ChatTypeLabel) {
        self.membership_events
            .get_or_create(&MembershipLabels { event, chat_type })
            .inc();
    }

    pub fn record_turn_submitted(&self) {
        self.rt_turns_submitted_total
            .fetch_add(1, Ordering::Relaxed);
        self.turns_submitted.inc();
    }

    pub fn record_action_edited(&self) {
        self.actions_edited.inc();
    }

    pub fn record_window_closed(&self, reason: WindowCloseLabel) {
        match reason {
            WindowCloseLabel::Early => self
                .rt_windows_closed_ready_total
                .fetch_add(1, Ordering::Relaxed),
            WindowCloseLabel::Timeout => self
                .rt_windows_closed_timeout_total
                .fetch_add(1, Ordering::Relaxed),
        };
        self.windows_closed
            .get_or_create(&WindowCloseLabels { reason })
            .inc();
    }

    pub fn record_vote_cast(&self) {
        self.votes_cast.inc();
    }

    pub fn record_map_render(&self) {
        self.map_renders.inc();
    }

    pub fn record_cleanup_deleted(&self) {
        self.cleanup_deleted.inc();
    }

    pub fn record_cleanup_cancelled(&self) {
        self.cleanup_cancelled.inc();
    }

    pub fn record_changelog_announced(&self) {
        self.changelog_announced.inc();
    }

    pub fn record_polling_error(&self) -> u64 {
        self.rt_polling_errors_total.fetch_add(1, Ordering::Relaxed);
        self.tg_polling_errors.inc();
        self.consecutive_polling_errors
            .fetch_add(1, Ordering::Relaxed)
            + 1
    }

    pub fn record_play_stage_duration(
        &self,
        mode: GameModeLabel,
        party_size: PartySizeLabel,
        stage: PlayStageLabel,
        duration_secs: f64,
    ) {
        if duration_secs.is_finite() {
            let clamped = duration_secs.max(0.0);
            self.play_stage_duration
                .get_or_create(&PlayStageLabels {
                    mode,
                    party_size,
                    stage,
                })
                .observe(clamped);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let duration_ms = (clamped * 1000.0) as u64;
            let (trace_id, span_id) = current_otel_trace_ids();
            tracing::info!(
                target: "ironscribe::play",
                event = "play_stage",
                mode = ?mode,
                party_size = ?party_size,
                stage = ?stage,
                duration_ms = duration_ms,
                trace_id = %trace_id,
                span_id = %span_id,
                "play stage"
            );
        }
    }

    pub fn record_play_event(
        &self,
        mode: GameModeLabel,
        party_size: PartySizeLabel,
        source: InputSourceLabel,
        event: PlayEventLabel,
    ) {
        self.record_play_event_by(mode, party_size, source, event, 1);
    }

    pub fn record_play_event_by(
        &self,
        mode: GameModeLabel,
        party_size: PartySizeLabel,
        source: InputSourceLabel,
        event: PlayEventLabel,
        count: u64,
    ) {
        if count == 0 {
            return;
        }
        self.play_events
            .get_or_create(&PlayEventLabels {
                mode,
                party_size,
                source,
                event,
            })
            .inc_by(count);
        match event {
            PlayEventLabel::LobbyOpened => {
                self.pf_lobby_opened.fetch_add(count, Ordering::Relaxed);
            }
            PlayEventLabel::CampaignStarted => {
                self.pf_campaign_started.fetch_add(count, Ordering::Relaxed);
            }
            PlayEventLabel::CampaignFinished => {
                self.pf_campaign_finished
                    .fetch_add(count, Ordering::Relaxed);
            }
            PlayEventLabel::CampaignAbandoned => {
                self.pf_campaign_abandoned
                    .fetch_add(count, Ordering::Relaxed);
            }
            PlayEventLabel::PlayerPaused => {
                self.pf_player_paused.fetch_add(count, Ordering::Relaxed);
            }
            PlayEventLabel::ProposalOffered => {
                self.pf_slot_offered.fetch_add(count, Ordering::Relaxed);
            }
            PlayEventLabel::SlotStarted => {
                self.pf_slot_started.fetch_add(count, Ordering::Relaxed);
            }
            PlayEventLabel::SlotConfirmed => {
                self.pf_slot_confirmed.fetch_add(count, Ordering::Relaxed);
            }
            PlayEventLabel::SlotDroppedDeadline => {
                self.pf_slot_timed_out.fetch_add(count, Ordering::Relaxed);
            }
            PlayEventLabel::ItemOffered => {
                self.pf_item_offered.fetch_add(count, Ordering::Relaxed);
            }
            _ => {}
        }
        let (trace_id, span_id) = current_otel_trace_ids();
        tracing::info!(
            target: "ironscribe::play",
            event = "play_event",
            mode = ?mode,
            party_size = ?party_size,
            source = ?source,
            play_event = ?event,
            count = count,
            trace_id = %trace_id,
            span_id = %span_id,
            "play event"
        );
    }

    pub fn record_post_budget(
        &self,
        mode: GameModeLabel,
        kind: PostKindLabel,
        outcome: PostBudgetOutcomeLabel,
    ) {
        self.play_post_budget
            .get_or_create(&PostBudgetLabels {
                mode,
                kind,
                outcome,
            })
            .inc();
        let (trace_id, span_id) = current_otel_trace_ids();
        tracing::info!(
            target: "ironscribe::play",
            event = "post_budget",
            mode = ?mode,
            kind = ?kind,
            outcome = ?outcome,
            trace_id = %trace_id,
            span_id = %span_id,
            "post budget"
        );
    }

    pub fn record_photo_outcome(
        &self,
        mode: GameModeLabel,
        source: PhotoSourceLabel,
        reason: PhotoOutcomeLabel,
    ) {
        self.play_photo_outcomes
            .get_or_create(&PhotoOutcomeLabels {
                mode,
                source,
                reason,
            })
            .inc();
        let (trace_id, span_id) = current_otel_trace_ids();
        tracing::info!(
            target: "ironscribe::play",
            event = "photo_outcome",
            mode = ?mode,
            source = ?source,
            reason = ?reason,
            trace_id = %trace_id,
            span_id = %span_id,
            "photo outcome"
        );
    }

    pub fn record_roll(&self, natural_d20: Option<u8>) {
        self.rt_dice_rolls_total.fetch_add(1, Ordering::Relaxed);
        self.dice_rolls.inc();
        if let Some(face) = natural_d20
            && (1..=20).contains(&face)
        {
            self.d20_faces.get_or_create(&D20FaceLabels { face }).inc();
        }
    }

    pub fn inc_llm_inflight(&self) {
        self.rt_llm_inflight.fetch_add(1, Ordering::Relaxed);
        self.llm_inflight.inc();
    }

    pub fn dec_llm_inflight(&self) {
        let mut cur = self.rt_llm_inflight.load(Ordering::Relaxed);
        while cur > 0 {
            match self.rt_llm_inflight.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(next) => cur = next,
            }
        }
        self.llm_inflight.dec();
    }

    pub fn record_turn_resolution(&self, duration_secs: f64) {
        self.turn_resolution_duration.observe(duration_secs);
    }

    pub fn record_db_op(
        &self,
        op: &'static str,
        duration_secs: f64,
        is_conflict: bool,
        is_busy: bool,
    ) {
        self.db_query_duration
            .get_or_create(&DbOpLabels { op })
            .observe(duration_secs);
        if is_conflict {
            self.rt_db_conflicts_total.fetch_add(1, Ordering::Relaxed);
            self.db_conflicts.inc();
        }
        if is_busy {
            self.rt_db_busy_total.fetch_add(1, Ordering::Relaxed);
            self.db_busy.inc();
        }
    }

    pub fn record_tg_api(&self, method: &'static str, ok: bool, duration_secs: f64, is_429: bool) {
        let outcome = if ok {
            OutcomeLabel::Ok
        } else {
            self.rt_tg_api_errors_total.fetch_add(1, Ordering::Relaxed);
            OutcomeLabel::Error
        };
        self.tg_api_duration
            .get_or_create(&TgApiLabels { method, outcome })
            .observe(duration_secs);
        if is_429 {
            self.rt_tg_429_total.fetch_add(1, Ordering::Relaxed);
            self.tg_429.inc();
        }
    }

    pub fn record_sweeper_heartbeat(&self) {
        self.last_sweeper_tick_ms.store(now_ms(), Ordering::Relaxed);
    }

    pub fn record_sweeper_tick(&self, duration_secs: f64) {
        self.sweeper_tick_duration.observe(duration_secs);
        self.last_sweeper_tick_ms.store(now_ms(), Ordering::Relaxed);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_llm_call(
        &self,
        model: &str,
        stage: &'static str,
        ok: bool,
        duration_secs: f64,
        input_tokens: u32,
        output_tokens: u32,
        cached_tokens: u32,
        reasoning_tokens: u32,
    ) -> i64 {
        self.record_llm_call_with_error(
            model,
            stage,
            ok,
            None,
            duration_secs,
            input_tokens,
            output_tokens,
            cached_tokens,
            reasoning_tokens,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_llm_call_with_error(
        &self,
        model: &str,
        stage: &'static str,
        ok: bool,
        error_kind: Option<&'static str>,
        duration_secs: f64,
        input_tokens: u32,
        output_tokens: u32,
        cached_tokens: u32,
        reasoning_tokens: u32,
    ) -> i64 {
        let bucket = bucket_model_name(model).to_owned();
        let outcome = if ok {
            self.rt_llm_calls_ok_total.fetch_add(1, Ordering::Relaxed);
            self.llm_consecutive_errors.store(0, Ordering::Relaxed);
            self.llm_consecutive_errors_gauge.set(0);
            OutcomeLabel::Ok
        } else {
            self.rt_llm_calls_error_total
                .fetch_add(1, Ordering::Relaxed);
            let next = self.llm_consecutive_errors.fetch_add(1, Ordering::Relaxed) + 1;
            self.llm_consecutive_errors_gauge
                .set(i64::try_from(next).unwrap_or(i64::MAX));
            OutcomeLabel::Error
        };
        let req_labels = LlmRequestLabels {
            model: bucket.clone(),
            stage,
            outcome,
        };
        self.llm_requests.get_or_create(&req_labels).inc();
        self.llm_duration
            .get_or_create(&req_labels)
            .observe(duration_secs);
        if input_tokens > 0 {
            self.llm_tokens
                .get_or_create(&TokenLabels {
                    model: bucket.clone(),
                    stage,
                    direction: TokenDirection::Input,
                })
                .inc_by(u64::from(input_tokens));
        }
        if output_tokens > 0 {
            self.llm_tokens
                .get_or_create(&TokenLabels {
                    model: bucket.clone(),
                    stage,
                    direction: TokenDirection::Output,
                })
                .inc_by(u64::from(output_tokens));
        }
        if cached_tokens > 0 {
            self.llm_tokens
                .get_or_create(&TokenLabels {
                    model: bucket.clone(),
                    stage,
                    direction: TokenDirection::Cached,
                })
                .inc_by(u64::from(cached_tokens));
        }
        if reasoning_tokens > 0 {
            self.llm_tokens
                .get_or_create(&TokenLabels {
                    model: bucket.clone(),
                    stage,
                    direction: TokenDirection::Reasoning,
                })
                .inc_by(u64::from(reasoning_tokens));
        }

        let est_cost_micros =
            estimate_llm_cost_micros(&bucket, input_tokens, output_tokens, cached_tokens);
        if est_cost_micros > 0 {
            let micros_u64 = u64::try_from(est_cost_micros).unwrap_or(0);
            self.rt_llm_cost_usd_micros_total
                .fetch_add(micros_u64, Ordering::Relaxed);
            self.llm_cost_usd_micros
                .get_or_create(&LlmCostLabels {
                    model: bucket.clone(),
                    stage,
                })
                .inc_by(micros_u64);
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let duration_ms = (duration_secs * 1000.0).max(0.0) as u64;
        let (trace_id, span_id) = current_otel_trace_ids();
        tracing::info!(
            target: "ironscribe::llm",
            event = "llm_call",
            model = %bucket,
            stage = stage,
            ok = ok,
            error_kind = error_kind.unwrap_or(""),
            duration_ms = duration_ms,
            input_tokens = input_tokens,
            output_tokens = output_tokens,
            cached_tokens = cached_tokens,
            reasoning_tokens = reasoning_tokens,
            est_cost_micros = est_cost_micros,
            trace_id = %trace_id,
            span_id = %span_id,
            "llm call"
        );
        est_cost_micros
    }

    pub fn record_llm(
        &self,
        model: &str,
        ok: bool,
        duration_secs: f64,
        input_tokens: u32,
        output_tokens: u32,
    ) {
        let _ = self.record_llm_call(
            model,
            "dm_resolve",
            ok,
            duration_secs,
            input_tokens,
            output_tokens,
            0,
            0,
        );
    }

    pub fn refresh_from_stats(&self, stats: &BusinessStats) {
        self.chats_gauge
            .get_or_create(&ChatStatusLabels { status: "active" })
            .set(stats.active_chats);
        self.chats_gauge
            .get_or_create(&ChatStatusLabels { status: "left" })
            .set(stats.left_chats);
        self.chats_active_gauge
            .get_or_create(&ActiveWindowLabels {
                window: ActiveWindowLabel::H24,
            })
            .set(stats.chats_active_24h);
        self.chats_active_gauge
            .get_or_create(&ActiveWindowLabels {
                window: ActiveWindowLabel::D7,
            })
            .set(stats.chats_active_7d);
        self.chats_zero_turns_gauge.set(stats.chats_zero_turns);
        self.campaigns_gauge.set(stats.total_campaigns);
        self.resolved_turns_gauge.set(stats.total_resolved_turns);
        self.open_windows_gauge.set(stats.open_windows);
        self.outbox_pending_gauge.set(stats.outbox_pending);
        self.outbox_dead_gauge.set(stats.outbox_dead);
        self.characters_gauge.set(stats.total_characters);
    }

    #[must_use]
    pub fn encode_openmetrics(&self) -> String {
        let mut buf = String::new();
        let _ = encode(&mut buf, &self.registry);
        buf
    }

    #[must_use]
    pub fn uptime_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }

    #[must_use]
    pub fn llm_consecutive_errors(&self) -> u64 {
        self.llm_consecutive_errors.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn last_sweeper_tick_age_secs(&self) -> Option<u64> {
        let last = self.last_sweeper_tick_ms.load(Ordering::Relaxed);
        if last == 0 {
            None
        } else {
            Some(now_ms().saturating_sub(last) / 1_000)
        }
    }

    pub fn record_image_call(
        &self,
        model: &str,
        ok: bool,
        error_kind: Option<&'static str>,
        duration_secs: f64,
    ) -> i64 {
        let bucket = bucket_model_name(model).to_owned();
        let outcome = if ok {
            self.rt_llm_calls_ok_total.fetch_add(1, Ordering::Relaxed);
            OutcomeLabel::Ok
        } else {
            self.rt_llm_calls_error_total
                .fetch_add(1, Ordering::Relaxed);
            OutcomeLabel::Error
        };
        let req_labels = LlmRequestLabels {
            model: bucket.clone(),
            stage: "image",
            outcome,
        };
        self.llm_requests.get_or_create(&req_labels).inc();
        self.llm_duration
            .get_or_create(&req_labels)
            .observe(duration_secs.max(0.0));
        let est_cost_micros = if ok {
            estimate_image_cost_micros(&bucket)
        } else {
            0
        };
        if est_cost_micros > 0 {
            let micros_u64 = u64::try_from(est_cost_micros).unwrap_or(0);
            self.rt_llm_cost_usd_micros_total
                .fetch_add(micros_u64, Ordering::Relaxed);
            self.llm_cost_usd_micros
                .get_or_create(&LlmCostLabels {
                    model: bucket.clone(),
                    stage: "image",
                })
                .inc_by(micros_u64);
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let duration_ms = (duration_secs * 1000.0).max(0.0) as u64;
        let (trace_id, span_id) = current_otel_trace_ids();
        tracing::info!(
            target: "ironscribe::llm",
            event = "llm_call",
            model = %bucket,
            stage = "image",
            ok = ok,
            error_kind = error_kind.unwrap_or(""),
            duration_ms = duration_ms,
            input_tokens = 0_u32,
            output_tokens = 0_u32,
            cached_tokens = 0_u32,
            reasoning_tokens = 0_u32,
            est_cost_micros = est_cost_micros,
            trace_id = %trace_id,
            span_id = %span_id,
            "image generation call"
        );
        est_cost_micros
    }

    #[must_use]
    pub fn build_metrics_json(
        &self,
        db_ok: bool,
        db_latency_ms: u64,
        biz: Option<&BusinessStats>,
        business_stats_age_s: Option<u64>,
    ) -> MetricsJsonResponse {
        let uptime_s = self.uptime_secs();
        let last_tick_age_s = self.last_sweeper_tick_age_secs();
        let sweeper_ok = if uptime_s < SWEEPER_GRACE_SECS {
            true
        } else {
            last_tick_age_s.is_some_and(|age| age <= SWEEPER_STALE_SECS)
        };
        let consecutive_errors = self.llm_consecutive_errors();
        let (ok, status) = if !db_ok || !sweeper_ok {
            (0_u8, "down")
        } else if consecutive_errors >= 5 {
            (1_u8, "degraded")
        } else {
            (1_u8, "ok")
        };
        MetricsJsonResponse {
            observed_at: now_ms() / 1_000,
            uptime_s,
            version: self.version.clone(),
            health: MetricsJsonHealth {
                ok,
                status,
                db_ok: u8::from(db_ok),
                db_latency_ms,
                sweeper_ok: u8::from(sweeper_ok),
                last_sweeper_tick_age_s: last_tick_age_s,
                llm_consecutive_errors: consecutive_errors,
            },
            business_stats_age_s,
            business: biz.map(|b| MetricsJsonBusiness {
                active_chats: b.active_chats,
                left_chats: b.left_chats,
                organic_active_chats: b.organic_active_chats,
                test_active_chats: b.test_active_chats,
                organic_chats_active_24h: b.organic_chats_active_24h,
                organic_chats_active_7d: b.organic_chats_active_7d,
                organic_chats_zero_turns: b.organic_chats_zero_turns,
                total_campaigns: b.total_campaigns,
                organic_campaigns: b.organic_campaigns,
                total_resolved_turns: b.total_resolved_turns,
                organic_resolved_turns: b.organic_resolved_turns,
                open_windows: b.open_windows,
                outbox_pending: b.outbox_pending,
                outbox_dead: b.outbox_dead,
            }),
            runtime: MetricsJsonRuntime {
                updates_total: self.rt_updates_total.load(Ordering::Relaxed),
                commands_ok_total: self.rt_commands_ok_total.load(Ordering::Relaxed),
                commands_error_total: self.rt_commands_error_total.load(Ordering::Relaxed),
                turns_submitted_total: self.rt_turns_submitted_total.load(Ordering::Relaxed),
                dice_rolls_total: self.rt_dice_rolls_total.load(Ordering::Relaxed),
                windows_closed_ready_total: self
                    .rt_windows_closed_ready_total
                    .load(Ordering::Relaxed),
                windows_closed_timeout_total: self
                    .rt_windows_closed_timeout_total
                    .load(Ordering::Relaxed),
                llm_calls_ok_total: self.rt_llm_calls_ok_total.load(Ordering::Relaxed),
                llm_calls_error_total: self.rt_llm_calls_error_total.load(Ordering::Relaxed),
                llm_cost_usd_micros_total: self
                    .rt_llm_cost_usd_micros_total
                    .load(Ordering::Relaxed),
                llm_inflight: self.rt_llm_inflight.load(Ordering::Relaxed),
                tg_api_errors_total: self.rt_tg_api_errors_total.load(Ordering::Relaxed),
                tg_429_total: self.rt_tg_429_total.load(Ordering::Relaxed),
                db_busy_total: self.rt_db_busy_total.load(Ordering::Relaxed),
                db_conflicts_total: self.rt_db_conflicts_total.load(Ordering::Relaxed),
                polling_errors_total: self.rt_polling_errors_total.load(Ordering::Relaxed),
            },
            play_funnel: MetricsJsonPlayFunnel {
                lobby_opened: self.pf_lobby_opened.load(Ordering::Relaxed),
                campaign_started: self.pf_campaign_started.load(Ordering::Relaxed),
                campaign_finished: self.pf_campaign_finished.load(Ordering::Relaxed),
                campaign_abandoned: self.pf_campaign_abandoned.load(Ordering::Relaxed),
                player_paused: self.pf_player_paused.load(Ordering::Relaxed),
                slot_offered: self.pf_slot_offered.load(Ordering::Relaxed),
                slot_started: self.pf_slot_started.load(Ordering::Relaxed),
                slot_confirmed: self.pf_slot_confirmed.load(Ordering::Relaxed),
                slot_timed_out: self.pf_slot_timed_out.load(Ordering::Relaxed),
                item_offered: self.pf_item_offered.load(Ordering::Relaxed),
            },
        }
    }
}

/// Rough per-image generation cost estimate in micro-dollars (1e-6 USD).
#[must_use]
pub fn estimate_image_cost_micros(_model_bucket: &str) -> i64 {
    39_000
}

/// Bucket arbitrary model strings to keep Prometheus label cardinality bounded.
#[must_use]
pub fn bucket_model_name(model: &str) -> &'static str {
    let lower = model.to_ascii_lowercase();
    if lower.contains("gemini-4") {
        "gemini-4"
    } else if lower.contains("flash-lite") {
        "gemini-flash-lite"
    } else if lower.contains("gemini") && lower.contains("pro") {
        "gemini-pro"
    } else if lower.contains("gemini") && lower.contains("flash") {
        "gemini-flash"
    } else if lower.contains("gemini-3") {
        "gemini-pro"
    } else if lower.contains("claude") {
        "claude"
    } else if lower.contains("gpt") {
        "gpt"
    } else if lower.contains("qwen") {
        "qwen"
    } else if lower.contains("deepseek") {
        "deepseek"
    } else {
        "other"
    }
}

/// Rough cost estimate in micro-dollars (1e-6 USD) per LLM call for cost telemetry.
#[must_use]
pub fn estimate_llm_cost_micros(
    model_bucket: &str,
    input_tokens: u32,
    output_tokens: u32,
    cached_tokens: u32,
) -> i64 {
    // Rates in micro-dollars per 1M tokens (= USD/1M * 1_000_000).
    let (in_per_m, cached_per_m, out_per_m): (i64, i64, i64) = match model_bucket {
        "gemini-flash-lite" => (100_000, 10_000, 400_000),
        "gemini-flash" => (300_000, 30_000, 2_500_000),
        "gemini-pro" | "gemini-4" => (1_250_000, 125_000, 10_000_000),
        "claude" => (3_000_000, 300_000, 15_000_000),
        "gpt" => (2_500_000, 625_000, 10_000_000),
        _ => (500_000, 100_000, 2_000_000),
    };
    let uncached = i64::from(input_tokens.saturating_sub(cached_tokens));
    let cached = i64::from(cached_tokens);
    let output = i64::from(output_tokens);
    (uncached * in_per_m + cached * cached_per_m + output * out_per_m) / 1_000_000
}

/// Emit a structured business event to `target = "ironscribe::biz"` for Alloy -> Loki.
pub fn log_biz_event(
    event: &'static str,
    chat_id: i64,
    chat_title: Option<&str>,
    campaign_id: Option<&str>,
    detail: &str,
) {
    let safe_title = if LOG_PII_ENABLED.load(Ordering::Relaxed) {
        chat_title.unwrap_or("")
    } else {
        ""
    };
    let safe_chat_id = redact_chat_id_for_log(chat_id);
    let (trace_id, span_id) = current_otel_trace_ids();
    tracing::info!(
        target: "ironscribe::biz",
        event = event,
        chat_id = safe_chat_id,
        chat_title = safe_title,
        campaign_id = campaign_id.unwrap_or(""),
        detail = detail,
        trace_id = %trace_id,
        span_id = %span_id,
        "business event"
    );
}

fn sha256_bytes(input: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hasher.finalize().into()
}

fn hmac_sha256(key: &[u8; 32], msg: &[u8]) -> [u8; 32] {
    let mut ipad = [0x36_u8; 64];
    let mut opad = [0x5c_u8; 64];
    for i in 0..32 {
        ipad[i] ^= key[i];
        opad[i] ^= key[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    outer.finalize().into()
}

fn pii_pseudonym_key() -> &'static [u8; 32] {
    PII_PSEUDONYM_KEY.get_or_init(|| {
        let mut key = [0_u8; 32];
        key[..16].copy_from_slice(&uuid::Uuid::new_v4().into_bytes());
        key[16..].copy_from_slice(&uuid::Uuid::new_v4().into_bytes());
        key
    })
}

fn parse_bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    if raw.len() < 7 || !raw[..7].eq_ignore_ascii_case("bearer ") {
        return None;
    }
    let token = raw[7..].trim();
    (!token.is_empty()).then_some(token)
}

fn pseudonymize_private_chat_id(chat_id: i64) -> i64 {
    if chat_id <= 0 {
        return chat_id;
    }
    let digest = hmac_sha256(pii_pseudonym_key(), &chat_id.to_be_bytes());
    let raw = u64::from_be_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ]);
    // Positive keyed 53-bit pseudonym distinct from real group IDs (negative).
    i64::try_from((raw & 0x001F_FFFF_FFFF_FFFF).max(1)).unwrap_or(1)
}

/// Redact private Telegram chat IDs (`> 0`) for logs and tracing spans unless `LOG_PII=true`.
#[must_use]
pub fn redact_chat_id_for_log(chat_id: i64) -> i64 {
    if LOG_PII_ENABLED.load(Ordering::Relaxed) || chat_id <= 0 {
        return chat_id;
    }
    pseudonymize_private_chat_id(chat_id)
}

fn redact_stats_if_needed(mut stats: BusinessStats, include_pii: bool) -> BusinessStats {
    if include_pii {
        return stats;
    }
    for chat in &mut stats.chats {
        chat.title = None;
        if chat.chat_type == "private" || chat.chat_id > 0 {
            chat.chat_id = pseudonymize_private_chat_id(chat.chat_id);
        }
    }
    for camp in &mut stats.recent_campaigns {
        camp.chat_title = None;
        if camp.chat_id > 0 {
            camp.chat_id = pseudonymize_private_chat_id(camp.chat_id);
        }
    }
    for usage in &mut stats.llm_usage_7d {
        usage.chat_title = None;
        if usage.chat_id > 0 {
            usage.chat_id = pseudonymize_private_chat_id(usage.chat_id);
        }
    }
    stats
}

#[derive(Clone)]
enum AdminStatsAuth {
    /// Require constant-time SHA-256 match against the configured Bearer token.
    BearerHash([u8; 32]),
    /// Explicitly opt-in unauthenticated access on loopback only (`ADMIN_STATS_INSECURE=true`).
    InsecureLoopbackAllowed,
    /// Fail-closed default when no token is configured.
    Disabled,
}

#[derive(Clone)]
struct CachedStats {
    stats: BusinessStats,
    generated_at_ms: u64,
}

#[derive(Serialize)]
struct AdminStatsResponse {
    #[serde(flatten)]
    stats: BusinessStats,
    generated_at_ms: u64,
    stale: bool,
}

#[derive(Clone)]
struct HttpState {
    storage: Arc<dyn Storage>,
    metrics: Arc<Metrics>,
    cached_stats: Arc<RwLock<Option<CachedStats>>>,
    admin_auth: AdminStatsAuth,
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    version: String,
    uptime_s: u64,
    db: DbHealth,
    llm: LlmHealth,
    sweeper: SweeperHealth,
}

#[derive(Serialize)]
struct DbHealth {
    ok: bool,
    latency_ms: u64,
}

#[derive(Serialize)]
struct LlmHealth {
    consecutive_errors: u64,
}

#[derive(Serialize)]
struct SweeperHealth {
    ok: bool,
    last_tick_age_s: Option<u64>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[derive(Debug, Clone, Serialize)]
pub struct MetricsJsonResponse {
    pub observed_at: u64,
    pub uptime_s: u64,
    pub version: String,
    pub health: MetricsJsonHealth,
    pub business_stats_age_s: Option<u64>,
    pub business: Option<MetricsJsonBusiness>,
    pub runtime: MetricsJsonRuntime,
    pub play_funnel: MetricsJsonPlayFunnel,
}

#[derive(Debug, Clone, Serialize)]
pub struct MetricsJsonHealth {
    pub ok: u8,
    pub status: &'static str,
    pub db_ok: u8,
    pub db_latency_ms: u64,
    pub sweeper_ok: u8,
    pub last_sweeper_tick_age_s: Option<u64>,
    pub llm_consecutive_errors: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct MetricsJsonBusiness {
    pub active_chats: i64,
    pub left_chats: i64,
    pub organic_active_chats: i64,
    pub test_active_chats: i64,
    pub organic_chats_active_24h: i64,
    pub organic_chats_active_7d: i64,
    pub organic_chats_zero_turns: i64,
    pub total_campaigns: i64,
    pub organic_campaigns: i64,
    pub total_resolved_turns: i64,
    pub organic_resolved_turns: i64,
    pub open_windows: i64,
    pub outbox_pending: i64,
    pub outbox_dead: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct MetricsJsonRuntime {
    pub updates_total: u64,
    pub commands_ok_total: u64,
    pub commands_error_total: u64,
    pub turns_submitted_total: u64,
    pub dice_rolls_total: u64,
    pub windows_closed_ready_total: u64,
    pub windows_closed_timeout_total: u64,
    pub llm_calls_ok_total: u64,
    pub llm_calls_error_total: u64,
    pub llm_cost_usd_micros_total: u64,
    pub llm_inflight: u64,
    pub tg_api_errors_total: u64,
    pub tg_429_total: u64,
    pub db_busy_total: u64,
    pub db_conflicts_total: u64,
    pub polling_errors_total: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct MetricsJsonPlayFunnel {
    pub lobby_opened: u64,
    pub campaign_started: u64,
    pub campaign_finished: u64,
    pub campaign_abandoned: u64,
    pub player_paused: u64,
    pub slot_offered: u64,
    pub slot_started: u64,
    pub slot_confirmed: u64,
    pub slot_timed_out: u64,
    pub item_offered: u64,
}

async fn handle_metrics(State(state): State<HttpState>) -> impl IntoResponse {
    let body = state.metrics.encode_openmetrics();
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "application/openmetrics-text; version=1.0.0; charset=utf-8",
        )],
        body,
    )
}

async fn handle_metrics_json(State(state): State<HttpState>) -> impl IntoResponse {
    let t0 = Instant::now();
    let db_ok = tokio::time::timeout(HEALTHZ_DB_TIMEOUT, state.storage.ping())
        .await
        .is_ok_and(|res| res.is_ok());
    let db_latency_ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
    let now = now_ms();
    let cached_opt = {
        let guard = state.cached_stats.read().await;
        guard.clone()
    };
    let (biz, stats_age_s) = if let Some(cached) = cached_opt {
        let age_s = now.saturating_sub(cached.generated_at_ms) / 1_000;
        (Some(cached.stats), Some(age_s))
    } else if db_ok {
        match state.storage.get_business_stats(now).await {
            Ok(summary) => {
                state.metrics.refresh_from_stats(&summary);
                *state.cached_stats.write().await = Some(CachedStats {
                    stats: summary.clone(),
                    generated_at_ms: now,
                });
                (Some(summary), Some(0))
            }
            Err(_) => (None, None),
        }
    } else {
        (None, None)
    };
    let payload = state
        .metrics
        .build_metrics_json(db_ok, db_latency_ms, biz.as_ref(), stats_age_s);
    (StatusCode::OK, Json(payload))
}

async fn handle_healthz(State(state): State<HttpState>) -> impl IntoResponse {
    let t0 = Instant::now();
    let db_ok = tokio::time::timeout(HEALTHZ_DB_TIMEOUT, state.storage.ping())
        .await
        .is_ok_and(|res| res.is_ok());
    let latency_ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
    let consecutive_errors = state.metrics.llm_consecutive_errors();
    let uptime_s = state.metrics.uptime_secs();
    let last_tick_age_s = state.metrics.last_sweeper_tick_age_secs();
    let sweeper_ok = if uptime_s < SWEEPER_GRACE_SECS {
        true
    } else {
        last_tick_age_s.is_some_and(|age| age <= SWEEPER_STALE_SECS)
    };

    let (code, status) = if !db_ok || !sweeper_ok {
        (StatusCode::SERVICE_UNAVAILABLE, "down")
    } else if consecutive_errors >= 5 {
        (StatusCode::OK, "degraded")
    } else {
        (StatusCode::OK, "ok")
    };

    (
        code,
        Json(HealthResponse {
            status,
            version: state.metrics.version.clone(),
            uptime_s,
            db: DbHealth {
                ok: db_ok,
                latency_ms,
            },
            llm: LlmHealth { consecutive_errors },
            sweeper: SweeperHealth {
                ok: sweeper_ok,
                last_tick_age_s,
            },
        }),
    )
}

async fn handle_admin_stats(
    State(state): State<HttpState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    match &state.admin_auth {
        AdminStatsAuth::Disabled => {
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({
                    "error": "admin_stats_disabled",
                    "hint": "Set ADMIN_STATS_TOKEN (or ADMIN_STATS_INSECURE=true on 127.0.0.1)"
                })),
            )
                .into_response();
        }
        AdminStatsAuth::BearerHash(expected_hash) => {
            let authorized = parse_bearer_token(&headers).is_some_and(|provided| {
                let provided_hash = sha256_bytes(provided);
                bool::from(provided_hash.ct_eq(expected_hash))
            });
            if !authorized {
                return (
                    StatusCode::UNAUTHORIZED,
                    [(header::WWW_AUTHENTICATE, "Bearer realm=\"ironscribe\"")],
                    Json(serde_json::json!({ "error": "unauthorized" })),
                )
                    .into_response();
            }
        }
        AdminStatsAuth::InsecureLoopbackAllowed => {}
    }

    let include_pii = LOG_PII_ENABLED.load(Ordering::Relaxed);
    let now = now_ms();
    if let Some(cached) = state.cached_stats.read().await.clone() {
        let out = AdminStatsResponse {
            stats: redact_stats_if_needed(cached.stats, include_pii),
            generated_at_ms: cached.generated_at_ms,
            stale: now.saturating_sub(cached.generated_at_ms) > ADMIN_STATS_STALE_MS,
        };
        return (StatusCode::OK, Json(out)).into_response();
    }

    match state.storage.get_business_stats(now).await {
        Ok(summary) => {
            state.metrics.refresh_from_stats(&summary);
            *state.cached_stats.write().await = Some(CachedStats {
                stats: summary.clone(),
                generated_at_ms: now,
            });
            let out = AdminStatsResponse {
                stats: redact_stats_if_needed(summary, include_pii),
                generated_at_ms: now,
                stale: false,
            };
            (StatusCode::OK, Json(out)).into_response()
        }
        Err(err) => {
            tracing::warn!("admin/stats error: {err}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "failed to load stats" })),
            )
                .into_response()
        }
    }
}

fn build_observability_router(
    bind: SocketAddr,
    storage: Arc<dyn Storage>,
    metrics: Arc<Metrics>,
    cached_stats: Arc<RwLock<Option<CachedStats>>>,
    admin_stats_token: Option<String>,
    admin_stats_insecure: bool,
) -> Router {
    let clean_token = admin_stats_token
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let admin_auth = if let Some(tok) = clean_token {
        AdminStatsAuth::BearerHash(sha256_bytes(&tok))
    } else if admin_stats_insecure && bind.ip().is_loopback() {
        tracing::warn!(
            addr = %bind,
            "ADMIN_STATS_INSECURE=true on loopback: /admin/stats is accessible without Bearer token"
        );
        AdminStatsAuth::InsecureLoopbackAllowed
    } else {
        if admin_stats_insecure {
            tracing::warn!(
                addr = %bind,
                "Ignoring ADMIN_STATS_INSECURE=true on non-loopback bind; /admin/stats stays disabled without ADMIN_STATS_TOKEN"
            );
        }
        AdminStatsAuth::Disabled
    };

    let state = HttpState {
        storage,
        metrics,
        cached_stats,
        admin_auth,
    };
    Router::new()
        .route("/metrics", get(handle_metrics))
        .route("/metrics.json", get(handle_metrics_json))
        .route("/healthz", get(handle_healthz))
        .route("/admin/stats", get(handle_admin_stats))
        .with_state(state)
}

/// Start the observability HTTP server (`/metrics`, `/healthz`, `/admin/stats`)
/// and a 30-second background DB gauge + RAM stats cache refresher.
///
/// Fails immediately if `bind` cannot be opened, and shuts down cleanly when `cancel` fires.
pub async fn start_observability_server(
    bind: SocketAddr,
    storage: Arc<dyn Storage>,
    metrics: Arc<Metrics>,
    admin_stats_token: Option<String>,
    admin_stats_insecure: bool,
    cancel: CancellationToken,
) -> std::io::Result<tokio::task::JoinHandle<()>> {
    let listener = tokio::net::TcpListener::bind(bind).await?;
    let actual_addr = listener.local_addr().unwrap_or(bind);
    let cached_stats: Arc<RwLock<Option<CachedStats>>> = Arc::new(RwLock::new(None));

    let refresh_storage = storage.clone();
    let refresh_metrics = metrics.clone();
    let refresh_cache = cached_stats.clone();
    let refresh_cancel = cancel.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(30));
        loop {
            tokio::select! {
                () = refresh_cancel.cancelled() => return,
                _ = ticker.tick() => {}
            }
            let at = now_ms();
            if let Ok(stats) = refresh_storage.get_business_stats(at).await {
                refresh_metrics.refresh_from_stats(&stats);
                *refresh_cache.write().await = Some(CachedStats {
                    stats,
                    generated_at_ms: at,
                });
            }
        }
    });

    let app = build_observability_router(
        actual_addr,
        storage,
        metrics,
        cached_stats,
        admin_stats_token,
        admin_stats_insecure,
    );

    tracing::info!(
        addr = %actual_addr,
        "Observability HTTP server listening (/metrics, /healthz, /admin/stats)"
    );
    let handle = tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app)
            .with_graceful_shutdown(cancel.cancelled_owned())
            .await
        {
            tracing::error!("Observability HTTP server error: {err}");
        }
    });
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_encode_openmetrics_and_track_d20_faces_and_cost() {
        let m = Metrics::new("0.11.1", "sqlite");
        m.record_update(UpdateKind::Message, ChatTypeLabel::Supergroup);
        m.record_command(CommandLabel::NewOneshot, OutcomeLabel::Ok);
        m.record_roll(Some(20));
        m.record_roll(Some(1));
        let cost = m.record_llm_call(
            "gemini-flash-lite-latest",
            "dm_resolve",
            true,
            1.4,
            1000,
            1000,
            0,
            0,
        );
        assert!(cost > 0);

        let text = m.encode_openmetrics();
        assert!(text.contains("ironscribe_build_info"));
        assert!(text.contains("ironscribe_d20_faces_total{face=\"20\"} 1"));
        assert!(text.contains("ironscribe_d20_faces_total{face=\"1\"} 1"));
        assert!(text.contains(
            "ironscribe_llm_tokens_total{model=\"gemini-flash-lite\",stage=\"dm_resolve\",direction=\"Input\"} 1000"
        ));
        assert!(text.contains("ironscribe_llm_cost_usd_micros_total"));
        assert!(text.contains("ironscribe_llm_consecutive_errors"));
        assert!(text.contains("ironscribe_outbox_dead_rows"));
    }

    #[test]
    fn model_bucketing_separates_pro_flash_and_lite() {
        assert_eq!(bucket_model_name("gemini-4-hydrogen"), "gemini-4");
        assert_eq!(bucket_model_name("gemini-3-pro-preview"), "gemini-pro");
        assert_eq!(bucket_model_name("gemini-3-flash-preview"), "gemini-flash");
        assert_eq!(
            bucket_model_name("gemini-flash-lite-latest"),
            "gemini-flash-lite"
        );
        assert_eq!(bucket_model_name("anthropic/claude-sonnet-4"), "claude");
        assert_eq!(bucket_model_name("custom/my-local-model"), "other");
        assert!(
            estimate_llm_cost_micros("gemini-pro", 1_000_000, 0, 0)
                > estimate_llm_cost_micros("gemini-flash", 1_000_000, 0, 0)
        );
    }

    #[test]
    fn bearer_parsing_is_case_insensitive_and_redaction_strips_pii() {
        let mut h = HeaderMap::new();
        h.insert(
            header::AUTHORIZATION,
            "bearer my-secret-token".parse().unwrap(),
        );
        assert_eq!(parse_bearer_token(&h), Some("my-secret-token"));
        h.insert(header::AUTHORIZATION, "BEARER   other  ".parse().unwrap());
        assert_eq!(parse_bearer_token(&h), Some("other"));
        h.insert(header::AUTHORIZATION, "Basic abc".parse().unwrap());
        assert_eq!(parse_bearer_token(&h), None);

        let raw = BusinessStats {
            chats: vec![
                dnd_storage::BotChatRecord {
                    chat_id: 42_4242,
                    chat_type: "private".into(),
                    title: Some("alice".into()),
                    status: "active".into(),
                    added_at_ms: 1,
                    last_activity_ms: 2,
                    left_at_ms: None,
                    turns_count: 1,
                    rolls_count: 1,
                    commands_count: 1,
                    is_test: false,
                },
                dnd_storage::BotChatRecord {
                    chat_id: -10099,
                    chat_type: "supergroup".into(),
                    title: Some("Secret Club".into()),
                    status: "active".into(),
                    added_at_ms: 1,
                    last_activity_ms: 2,
                    left_at_ms: None,
                    turns_count: 1,
                    rolls_count: 1,
                    commands_count: 1,
                    is_test: false,
                },
            ],
            llm_usage_7d: vec![dnd_storage::LlmUsageRecord {
                chat_id: 42_4242,
                chat_title: Some("alice".into()),
                day_utc: "2026-12-20".into(),
                model: "gemini-flash".into(),
                stage: "dm_resolve".into(),
                calls: 1,
                errors: 0,
                input_tokens: 100,
                output_tokens: 50,
                cached_tokens: 0,
                reasoning_tokens: 0,
                est_cost_micros: 120,
                is_test: false,
            }],
            ..Default::default()
        };
        let redacted = redact_stats_if_needed(raw, false);
        assert!(redacted.chats[0].title.is_none());
        assert_ne!(redacted.chats[0].chat_id, 42_4242);
        assert!(redacted.chats[0].chat_id > 0);
        assert_eq!(
            redact_chat_id_for_log(42_4242),
            redacted.chats[0].chat_id,
            "log redaction and /admin/stats redaction must share the same keyed pseudonym"
        );
        assert!(redacted.chats[1].title.is_none());
        assert_eq!(redacted.chats[1].chat_id, -10099);
        assert_eq!(redact_chat_id_for_log(-10099), -10099);
        assert!(redacted.llm_usage_7d[0].chat_title.is_none());
        assert_ne!(redacted.llm_usage_7d[0].chat_id, 42_4242);

        let wrapped = serde_json::to_value(AdminStatsResponse {
            stats: redacted,
            generated_at_ms: 123_456,
            stale: false,
        })
        .unwrap();
        assert_eq!(wrapped["generated_at_ms"], 123_456);
        assert_eq!(wrapped["stale"], false);
        assert!(wrapped.get("active_chats").is_some());
    }

    #[test]
    fn normalize_otlp_traces_endpoint_appends_traces_path() {
        assert_eq!(
            normalize_otlp_traces_endpoint("http://172.28.8.1:4318"),
            "http://172.28.8.1:4318/v1/traces"
        );
        assert_eq!(
            normalize_otlp_traces_endpoint("http://172.28.8.1:4318/v1/traces/"),
            "http://172.28.8.1:4318/v1/traces"
        );
        assert_eq!(
            normalize_otlp_traces_endpoint("http://172.28.8.1:4318?compression=gzip"),
            "http://172.28.8.1:4318/v1/traces?compression=gzip"
        );
        assert_eq!(normalize_otlp_traces_endpoint(""), "");
    }

    #[test]
    fn otlp_http_span_exporter_delivers_traces_over_http() {
        use opentelemetry::trace::{Tracer, TracerProvider as _};
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local OTLP mock");
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept OTLP request");
            let mut buf = [0_u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
            req
        });

        let endpoint = normalize_otlp_traces_endpoint(&format!("http://{addr}"));
        let exporter = opentelemetry_otlp::SpanExporter::builder()
            .with_http()
            .with_endpoint(endpoint)
            .build()
            .expect("build OTLP HTTP exporter with reqwest-blocking-client");
        let provider = SdkTracerProvider::builder()
            .with_batch_exporter(exporter)
            .build();
        let tracer = provider.tracer("ironscribe-test");
        tracer.in_span("test_otlp_span", |_| {});
        provider.force_flush().expect("force_flush OTLP spans");
        let _ = provider.shutdown();

        let received = server.join().expect("join OTLP mock server");
        assert!(
            received.starts_with("POST /v1/traces HTTP/"),
            "unexpected OTLP request: {received}"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn grafana_dashboards_match_code_metrics_and_stats_schema() {
        let overview_raw = include_str!("../../../deploy/grafana/ironscribe-overview.json");
        let prom_raw = include_str!("../../../deploy/grafana/ironscribe-prometheus.json");
        let overview: serde_json::Value =
            serde_json::from_str(overview_raw).expect("valid ironscribe-overview.json");
        let prom: serde_json::Value =
            serde_json::from_str(prom_raw).expect("valid ironscribe-prometheus.json");

        // Ensure `stats_url` is a constant (not user-editable textbox) to prevent Viewer SSRF.
        let stats_var = overview["templating"]["list"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v.get("name").and_then(|n| n.as_str()) == Some("stats_url"))
            .expect("stats_url variable must exist");
        assert_eq!(
            stats_var.get("type").and_then(|t| t.as_str()),
            Some("constant"),
            "stats_url must be constant to prevent Viewer SSRF"
        );

        // Verify Infinity backend parser, explicit columns, schema keys, and Loki __error__="" hygiene.
        let sample_stats = serde_json::to_value(BusinessStats::default()).unwrap();
        let stats_obj = sample_stats.as_object().unwrap();
        for panel in overview["panels"].as_array().unwrap() {
            let ds_type = panel
                .get("datasource")
                .and_then(|d| d.get("type"))
                .and_then(|t| t.as_str())
                .unwrap_or("");
            let panel_type = panel.get("type").and_then(|t| t.as_str()).unwrap_or("");
            if let Some(targets) = panel.get("targets").and_then(|t| t.as_array()) {
                for target in targets {
                    if ds_type == "yesoreyeram-infinity-datasource" {
                        assert_eq!(
                            target.get("parser").and_then(|v| v.as_str()),
                            Some("backend"),
                            "Infinity panel {} must use parser=backend",
                            panel["id"]
                        );
                        let cols = target
                            .get("columns")
                            .and_then(|c| c.as_array())
                            .expect("Infinity target must declare explicit columns");
                        assert!(
                            !cols.is_empty(),
                            "Infinity panel {} must declare non-empty columns",
                            panel["id"]
                        );
                        if let Some(sel) = target.get("root_selector").and_then(|s| s.as_str()) {
                            if sel.is_empty() {
                                for col in cols {
                                    let field = col["selector"].as_str().unwrap_or("");
                                    assert!(
                                        stats_obj.contains_key(field),
                                        "overview column selector '{field}' missing from BusinessStats"
                                    );
                                }
                            } else {
                                assert!(
                                    stats_obj.contains_key(sel),
                                    "overview dashboard root_selector '{sel}' missing from BusinessStats"
                                );
                            }
                        }
                    }
                    if ds_type == "loki"
                        && let Some(expr) = target.get("expr").and_then(|e| e.as_str())
                        && expr.contains("| json")
                    {
                        assert!(
                            expr.contains("__error__=\"\""),
                            "Loki panel {} query must filter __error__=\"\": {expr}",
                            panel["id"]
                        );
                        if panel_type != "logs" {
                            assert!(
                                !expr.contains("| json |"),
                                "Loki metric panel {} must use selective `| json <fields>` to prevent cardinality explosion: {expr}",
                                panel["id"]
                            );
                        }
                        if panel_type == "stat" {
                            assert_eq!(
                                target.get("queryType").and_then(|v| v.as_str()),
                                Some("instant"),
                                "Loki stat panel {} must set queryType=instant",
                                panel["id"]
                            );
                        }
                    }
                }
            }
        }

        // Populate every metric family and verify every ironscribe_* metric in prom dashboard exists,
        // plus validate barchart targets use instant + table format.
        let m = Metrics::new("0.11.1", "sqlite");
        m.refresh_from_stats(&BusinessStats::default());
        m.record_roll(Some(20));
        let _ = m.record_llm_call("gemini-4", "dm_resolve", true, 1.2, 100, 50, 10, 5);
        m.inc_llm_inflight();
        m.record_turn_resolution(1.5);
        m.record_db_op("upsert_window", 0.005, true, true);
        m.record_tg_api("sendMessage", true, 0.2, true);
        m.record_sweeper_tick(0.02);
        m.record_play_stage_duration(
            GameModeLabel::D20,
            PartySizeLabel::Duo,
            PlayStageLabel::UiReply,
            0.25,
        );
        m.record_play_event(
            GameModeLabel::D20,
            PartySizeLabel::Duo,
            InputSourceLabel::System,
            PlayEventLabel::LobbyOpened,
        );
        m.record_post_budget(
            GameModeLabel::D20,
            PostKindLabel::Start,
            PostBudgetOutcomeLabel::WithinBudget,
        );
        m.record_photo_outcome(
            GameModeLabel::D20,
            PhotoSourceLabel::Catalog,
            PhotoOutcomeLabel::Applied,
        );
        let openmetrics = m.encode_openmetrics();

        for panel in prom["panels"].as_array().unwrap() {
            let panel_type = panel.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if let Some(targets) = panel.get("targets").and_then(|t| t.as_array()) {
                for target in targets {
                    if panel_type == "barchart" {
                        assert_eq!(
                            target.get("instant").and_then(serde_json::Value::as_bool),
                            Some(true),
                            "barchart panel {} must set instant=true",
                            panel["id"]
                        );
                        assert_eq!(
                            target.get("format").and_then(|v| v.as_str()),
                            Some("table"),
                            "barchart panel {} must set format=table",
                            panel["id"]
                        );
                        let xforms = panel
                            .get("transformations")
                            .and_then(|v| v.as_array())
                            .expect("barchart panel must declare numeric sort transformations");
                        assert!(xforms.iter().any(|x| x["id"] == "convertFieldType"));
                        assert!(xforms.iter().any(|x| x["id"] == "sortBy"));
                    }
                    if panel.get("id").and_then(serde_json::Value::as_i64) == Some(26) {
                        assert_eq!(
                            target.get("instant").and_then(serde_json::Value::as_bool),
                            Some(true),
                            "cost range stat panel 26 must set instant=true"
                        );
                    }
                    if let Some(expr) = target.get("expr").and_then(|e| e.as_str()) {
                        for token in expr
                            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                            .filter(|t| t.starts_with("ironscribe_"))
                        {
                            let base = token
                                .strip_suffix("_bucket")
                                .or_else(|| token.strip_suffix("_total"))
                                .or_else(|| token.strip_suffix("_count"))
                                .or_else(|| token.strip_suffix("_sum"))
                                .unwrap_or(token);
                            assert!(
                                openmetrics.contains(base),
                                "prom dashboard references unknown metric '{token}' (base '{base}')"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn play_telemetry_encodes_closed_labels_without_pii() {
        assert_eq!(PartySizeLabel::from_count(0), PartySizeLabel::Solo);
        assert_eq!(PartySizeLabel::from_count(1), PartySizeLabel::Solo);
        assert_eq!(PartySizeLabel::from_count(2), PartySizeLabel::Duo);
        assert_eq!(PartySizeLabel::from_count(3), PartySizeLabel::SmallGroup);
        assert_eq!(PartySizeLabel::from_count(4), PartySizeLabel::SmallGroup);
        assert_eq!(PartySizeLabel::from_count(5), PartySizeLabel::LargeGroup);
        assert_eq!(PartySizeLabel::from_count(12), PartySizeLabel::LargeGroup);

        let m = Metrics::new("test", "sqlite");

        m.record_play_stage_duration(
            GameModeLabel::D20,
            PartySizeLabel::SmallGroup,
            PlayStageLabel::UiReply,
            0.42,
        );
        m.record_play_stage_duration(
            GameModeLabel::D20,
            PartySizeLabel::SmallGroup,
            PlayStageLabel::OverdueCloseLag,
            1.5,
        );
        m.record_play_stage_duration(
            GameModeLabel::D20,
            PartySizeLabel::Solo,
            PlayStageLabel::CommitToDelivery,
            2.0,
        );
        // NaN is ignored entirely: no Solo/UiReply series is created.
        m.record_play_stage_duration(
            GameModeLabel::D20,
            PartySizeLabel::Solo,
            PlayStageLabel::UiReply,
            f64::NAN,
        );
        // Negative durations clamp to 0.0 instead of poisoning the sum.
        m.record_play_stage_duration(
            GameModeLabel::D20,
            PartySizeLabel::SmallGroup,
            PlayStageLabel::CommitToDelivery,
            -0.5,
        );

        m.record_play_event(
            GameModeLabel::D20,
            PartySizeLabel::SmallGroup,
            InputSourceLabel::TextReply,
            PlayEventLabel::SlotStarted,
        );
        // count == 0 is a no-op: SlotStarted stays at 1.
        m.record_play_event_by(
            GameModeLabel::D20,
            PartySizeLabel::SmallGroup,
            InputSourceLabel::TextReply,
            PlayEventLabel::SlotStarted,
            0,
        );
        m.record_play_event(
            GameModeLabel::D20,
            PartySizeLabel::SmallGroup,
            InputSourceLabel::TextReply,
            PlayEventLabel::SlotCancelled,
        );
        m.record_play_event(
            GameModeLabel::D20,
            PartySizeLabel::SmallGroup,
            InputSourceLabel::TextReply,
            PlayEventLabel::SlotDroppedDeadline,
        );
        m.record_play_event_by(
            GameModeLabel::D20,
            PartySizeLabel::LargeGroup,
            InputSourceLabel::SceneButton,
            PlayEventLabel::ItemSpent,
            0,
        );
        m.record_play_event_by(
            GameModeLabel::D20,
            PartySizeLabel::LargeGroup,
            InputSourceLabel::SceneButton,
            PlayEventLabel::ItemSpent,
            2,
        );
        // A zero-only count must not create a series at all.
        m.record_play_event_by(
            GameModeLabel::D20,
            PartySizeLabel::Duo,
            InputSourceLabel::Callback,
            PlayEventLabel::ProposalOffered,
            0,
        );
        m.record_play_event(
            GameModeLabel::D20,
            PartySizeLabel::Duo,
            InputSourceLabel::TextReply,
            PlayEventLabel::PlayerPaused,
        );
        m.record_play_event(
            GameModeLabel::D20,
            PartySizeLabel::Duo,
            InputSourceLabel::System,
            PlayEventLabel::CampaignAbandoned,
        );
        m.record_play_event_by(
            GameModeLabel::D20,
            PartySizeLabel::Duo,
            InputSourceLabel::Callback,
            PlayEventLabel::ItemOffered,
            0,
        );

        m.record_post_budget(
            GameModeLabel::D20,
            PostKindLabel::Start,
            PostBudgetOutcomeLabel::WithinBudget,
        );
        m.record_post_budget(
            GameModeLabel::D20,
            PostKindLabel::Finale,
            PostBudgetOutcomeLabel::JournalOverflow,
        );
        m.record_post_budget(
            GameModeLabel::D20,
            PostKindLabel::TurnOutcome,
            PostBudgetOutcomeLabel::Clamped,
        );
        m.record_post_budget(
            GameModeLabel::D20,
            PostKindLabel::Reward,
            PostBudgetOutcomeLabel::WithinBudget,
        );
        m.record_post_budget(
            GameModeLabel::D20,
            PostKindLabel::Rest,
            PostBudgetOutcomeLabel::WithinBudget,
        );

        m.record_photo_outcome(
            GameModeLabel::D20,
            PhotoSourceLabel::Catalog,
            PhotoOutcomeLabel::Applied,
        );
        m.record_photo_outcome(
            GameModeLabel::D20,
            PhotoSourceLabel::Catalog,
            PhotoOutcomeLabel::CapReached,
        );
        m.record_photo_outcome(
            GameModeLabel::D20,
            PhotoSourceLabel::Catalog,
            PhotoOutcomeLabel::ApiError,
        );
        m.record_photo_outcome(
            GameModeLabel::D20,
            PhotoSourceLabel::LiveAi,
            PhotoOutcomeLabel::Applied,
        );
        m.record_photo_outcome(
            GameModeLabel::D20,
            PhotoSourceLabel::LiveAi,
            PhotoOutcomeLabel::GenerationError,
        );

        let openmetrics = m.encode_openmetrics();

        assert!(openmetrics.contains("ironscribe_play_stage_duration_seconds_bucket"));
        assert!(openmetrics.contains(
            "ironscribe_play_events_total{mode=\"D20\",party_size=\"SmallGroup\",source=\"TextReply\",event=\"SlotStarted\"} 1"
        ));
        assert!(openmetrics.contains("ironscribe_play_post_budget_total"));
        assert!(openmetrics.contains("ironscribe_play_photo_outcomes_total"));
        // NaN observation left no series behind.
        assert!(!openmetrics.contains("party_size=\"Solo\",stage=\"UiReply\""));
        // -0.5 clamped to 0.0: no negative value leaked into the sum.
        assert!(!openmetrics.contains("-0.5"));
        // Zero-count events created no series.
        assert!(!openmetrics.contains("event=\"ProposalOffered\""));
        assert!(!openmetrics.contains("event=\"ItemOffered\""));
        assert!(openmetrics.contains("event=\"PlayerPaused\""));
        assert!(openmetrics.contains("event=\"CampaignAbandoned\""));
        assert!(openmetrics.contains("kind=\"Reward\""));
        assert!(openmetrics.contains("kind=\"Rest\""));

        for pii in ["chat_id", "user_id", "campaign_id", "window_id"] {
            assert!(
                !openmetrics.contains(pii),
                "PII label '{pii}' leaked into OpenMetrics output"
            );
        }
    }

    #[tokio::test]
    async fn metrics_json_exposes_health_organic_and_image_cost_without_pii() {
        let m = Arc::new(Metrics::new("0.18.0", "sqlite"));
        let cost = m.record_image_call("gemini-2.5-flash-image", true, None, 1.2);
        assert_eq!(cost, 39_000);
        assert_eq!(m.record_polling_error(), 1);
        assert_eq!(m.record_polling_error(), 2);
        m.record_update(UpdateKind::Message, ChatTypeLabel::Supergroup);
        assert_eq!(m.record_polling_error(), 1);
        m.record_play_event(
            GameModeLabel::D20,
            PartySizeLabel::Duo,
            InputSourceLabel::Callback,
            PlayEventLabel::CampaignStarted,
        );

        let stats = BusinessStats {
            active_chats: 10,
            left_chats: 2,
            organic_active_chats: 7,
            test_active_chats: 3,
            organic_chats_active_24h: 4,
            organic_chats_active_7d: 6,
            organic_chats_zero_turns: 1,
            total_campaigns: 12,
            organic_campaigns: 8,
            total_resolved_turns: 40,
            organic_resolved_turns: 25,
            open_windows: 2,
            outbox_pending: 1,
            outbox_dead: 0,
            ..Default::default()
        };
        let payload = m.build_metrics_json(true, 3, Some(&stats), Some(15));
        assert_eq!(payload.health.ok, 1);
        assert_eq!(payload.health.status, "ok");
        assert_eq!(payload.health.db_ok, 1);
        assert_eq!(payload.business_stats_age_s, Some(15));
        let biz = payload.business.as_ref().unwrap();
        assert_eq!(biz.organic_active_chats, 7);
        assert_eq!(biz.test_active_chats, 3);
        assert_eq!(biz.organic_campaigns, 8);
        assert_eq!(biz.organic_resolved_turns, 25);
        assert_eq!(payload.runtime.llm_cost_usd_micros_total, 39_000);
        assert_eq!(payload.runtime.polling_errors_total, 3);
        assert_eq!(payload.play_funnel.campaign_started, 1);

        let down_payload = m.build_metrics_json(false, 50, None, None);
        assert_eq!(down_payload.health.ok, 0);
        assert_eq!(down_payload.health.status, "down");
        assert!(down_payload.business.is_none());
        assert!(down_payload.business_stats_age_s.is_none());

        let json_str = serde_json::to_string(&payload).unwrap();
        for pii in ["chat_id", "user_id", "title", "campaign_id", "window_id"] {
            assert!(
                !json_str.contains(pii),
                "PII field '{pii}' leaked into /metrics.json"
            );
        }
        let openmetrics = m.encode_openmetrics();
        assert!(openmetrics.contains("ironscribe_tg_polling_errors_total 3"));
        assert!(openmetrics.contains("stage=\"image\""));
    }
}
