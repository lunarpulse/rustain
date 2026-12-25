use serde::{Deserialize, Serialize};

use crate::domain::models::budget::BudgetConfig;
use crate::domain::models::pricing::PricingConfig;

/// Header scheme for ordinary Anthropic-compatible API keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuthHeaderScheme {
    #[serde(rename = "x-api-key")]
    ApiKey,
    #[serde(rename = "bearer")]
    Bearer,
}

/// How an OpenAI-compatible Chat endpoint takes a reasoning effort. Named by the
/// operator for an endpoint whose dialect rustain cannot know from its kind
/// (`effort_dialect` of a `[provider.*]` entry); the built-in `openai`,
/// `deepseek` and `moonshot` kinds carry theirs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EffortDialect {
    /// Top-level `reasoning_effort`.
    OpenAi,
    /// `thinking.type` plus `reasoning_effort` (`low`/`high`/`max`).
    DeepSeek,
    /// `thinking.type` (`enabled`/`disabled`); no tiers.
    Zai,
    /// Top-level `enable_thinking` (boolean); no tiers.
    DashScope,
    /// `reasoning_effort` (`low`/`high`/`max`), `thinking.type` to disable.
    Moonshot,
}

impl EffortDialect {
    /// The dialect the kind of an operator-authorized entry carries by itself: the
    /// built-in `deepseek` and `moonshot` kinds. It is attached only where the
    /// operator (or the bundled table) authorizes the entry; a kind named by any
    /// other layer carries none.
    pub fn of_builtin_kind(kind: &str) -> Option<Self> {
        match kind {
            "deepseek" => Some(Self::DeepSeek),
            "moonshot" => Some(Self::Moonshot),
            _ => None,
        }
    }

    /// The spellings, for the error message.
    pub const VALUES: &'static str = "openai, deepseek, zai, dashscope, moonshot";
}

impl<'de> Deserialize<'de> for EffortDialect {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Value-free on purpose: a stored value never reaches a diagnostic.
        let text = String::deserialize(deserializer)?;
        match text.to_ascii_lowercase().as_str() {
            "openai" => Ok(Self::OpenAi),
            "deepseek" => Ok(Self::DeepSeek),
            "zai" => Ok(Self::Zai),
            "dashscope" => Ok(Self::DashScope),
            "moonshot" => Ok(Self::Moonshot),
            _ => Err(serde::de::Error::custom(format!(
                "not a valid effort dialect (valid: {})",
                Self::VALUES
            ))),
        }
    }
}

/// Configuration for a single LLM provider.
///
/// `api_key_env` names an environment variable — the adapter reads
/// the actual key at startup; the domain config never stores secrets.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderConfig {
    /// Unique provider identifier (e.g., `"anthropic"`).
    pub provider_id: String,
    /// The model to use (e.g., `"claude-sonnet-4-6"`).
    pub model_id: String,
    /// Environment variable name that holds the API key or bearer token.
    pub api_key_env: String,
    /// Explicit ordinary-key header; subscription credentials always use Bearer.
    #[serde(default)]
    pub auth_header: Option<AuthHeaderScheme>,
    /// Whether this provider is enabled.
    #[serde(default = "ProviderConfig::default_enabled")]
    pub enabled: bool,
    /// Adapter selector — `"anthropic"`, `"openai"`, `"openrouter"`, `"google"`,
    /// `"deepseek"`, `"moonshot"`, `"ollama"`, or `"openai-compatible"`.
    /// When absent, `provider_id` is used as the kind (back-compat).
    #[serde(default)]
    pub kind: Option<String>,
    /// Overrides the adapter's default endpoint URL.
    #[serde(default)]
    pub base_url: Option<crate::domain::models::redacted_url::RedactedUrl>,
    /// Context window for single-model servers that cannot self-describe.
    #[serde(default)]
    pub context_window: Option<u32>,
    /// Whether the model supports tool use (for single-model servers).
    #[serde(default)]
    pub supports_tools: Option<bool>,
    /// Enable dynamic model discovery from /v1/models endpoint.
    #[serde(default)]
    pub discover_models: bool,
    /// Glob patterns to filter discovered models. AND-intersected with the bundled allowlist.
    #[serde(default = "ProviderConfig::default_model_filter")]
    pub model_filter: Vec<String>,
    /// Seconds before cached catalog is considered stale.
    #[serde(default = "ProviderConfig::default_cache_ttl_seconds")]
    pub cache_ttl_seconds: u64,
    /// The reasoning-effort dialect of an `openai-compatible` endpoint, named
    /// explicitly (Story 22.4). Absent: such an endpoint takes the OpenAI enum;
    /// a built-in kind keeps its own dialect.
    #[serde(default)]
    pub effort_dialect: Option<EffortDialect>,
}

impl ProviderConfig {
    /// Migration guidance for configs that previously inferred Bearer from env names.
    pub fn auth_header_migration_warning(&self) -> Option<String> {
        (self.kind.as_deref().unwrap_or(&self.provider_id) == "anthropic"
            && self.auth_header.is_none()
            && !self.api_key_env.is_empty()
            && !self.api_key_env.contains("API_KEY")
            && self.api_key_env != "ANTHROPIC_AUTH_TOKEN")
            .then(|| format!(
                "provider.{}: auth_header is unset; ordinary keys now use x-api-key. Set auth_header = \"bearer\" explicitly if your gateway requires it.",
                self.provider_id
            ))
    }

    fn default_enabled() -> bool {
        true
    }

    fn default_model_filter() -> Vec<String> {
        vec!["*".to_string()]
    }

    fn default_cache_ttl_seconds() -> u64 {
        3600
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SkillsConfig {
    #[serde(default)]
    pub disabled: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventBusConfig {
    #[serde(default = "EventBusConfig::default_raw_capacity")]
    pub raw_capacity: usize,
}

impl EventBusConfig {
    fn default_raw_capacity() -> usize {
        1024
    }
}

impl Default for EventBusConfig {
    fn default() -> Self {
        Self { raw_capacity: 1024 }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RuntimeConfig {
    #[serde(default)]
    pub event_bus: EventBusConfig,
}

/// Story 10.6: sub-task failure handling policy.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum SubTaskFailurePolicy {
    #[serde(rename = "fail_fast")]
    FailFast,
    #[serde(rename = "best_effort")]
    BestEffort,
}

impl Default for SubTaskFailurePolicy {
    fn default() -> Self {
        SubTaskFailurePolicy::FailFast
    }
}

/// Story 10.X-AUTO: subagent tool-call approval routing policy.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum AutoApprovePolicy {
    #[serde(rename = "ask")]
    Ask,
    #[serde(rename = "deny")]
    Deny,
    #[serde(rename = "allow")]
    Allow,
}

impl Default for AutoApprovePolicy {
    fn default() -> Self {
        AutoApprovePolicy::Ask
    }
}

/// Workspace backend for isolated subagents (Story 23.7).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SubagentIsolation {
    /// A private scratch copy with a fresh repository (the original backend).
    #[default]
    Scratch,
    /// A linked Git worktree per child over a runtime-managed store. An
    /// unusable baseline or unavailable confinement refuses the launch; it
    /// never falls back to a scratch copy.
    Worktree,
}

/// Subagent configuration (Story 10.X-AUTO).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentsConfig {
    #[serde(default)]
    pub auto_approve: AutoApprovePolicy,
    /// Story 23.7: which workspace backend isolated children use.
    #[serde(default)]
    pub isolation: SubagentIsolation,
    /// Story 23.7 (AC5): the most tokens one child may spend across all its
    /// provider operations (prompt + completion, reserved before each request).
    /// Unset keeps children unmetered.
    #[serde(default)]
    pub child_token_limit: Option<u64>,
    /// Story 23.7 (AC5): the most one child may spend, in micro-dollars
    /// (USD millionths) at the serving route's configured price. A route
    /// without a usable price is refused while this is set. Unset: unmetered.
    #[serde(default)]
    pub child_cost_limit_micros: Option<u64>,
    /// Story 23.7 (AC5): wall-clock allowance of one child in seconds, from
    /// admission; it also stops a blocked stream or tool. Unset: no deadline.
    #[serde(default)]
    pub child_time_limit_secs: Option<u64>,
}

impl Default for SubagentsConfig {
    fn default() -> Self {
        Self {
            auto_approve: AutoApprovePolicy::default(),
            isolation: SubagentIsolation::default(),
            child_token_limit: None,
            child_cost_limit_micros: None,
            child_time_limit_secs: None,
        }
    }
}

/// Plan execution configuration (Story 10.5).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanConfig {
    /// Maximum number of tasks to delegate in parallel.
    /// Default: 4. Bounded by NFR15 children cap (10).
    #[serde(default = "PlanConfig::default_concurrent_tasks_max")]
    pub concurrent_tasks_max: usize,
    /// Story 10.6: how to handle sub-task failures.
    #[serde(default)]
    pub subtask_failure_policy: SubTaskFailurePolicy,
}

impl PlanConfig {
    fn default_concurrent_tasks_max() -> usize {
        4
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.concurrent_tasks_max == 0 {
            return Err("plan.concurrent_tasks_max must be >= 1".to_string());
        }
        Ok(())
    }
}

impl Default for PlanConfig {
    fn default() -> Self {
        Self {
            concurrent_tasks_max: Self::default_concurrent_tasks_max(),
            subtask_failure_policy: SubTaskFailurePolicy::default(),
        }
    }
}

/// Mouse configuration. Story 16.8, AC6 + AC14.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MouseConfig {
    /// Lines per wheel tick. Default 3 per UX-DR-MOUSE.
    /// Clamped to [1, u16::MAX] on deserialize (0 → 1 with warn).
    #[serde(default = "MouseConfig::default_wheel_lines")]
    pub wheel_lines: u16,
    /// Enable terminal mouse capture. Default true.
    /// Set to false in config or via RUSTAIN_NO_MOUSE=1 env to opt out.
    #[serde(default = "MouseConfig::default_capture")]
    pub capture: bool,
}

impl MouseConfig {
    fn default_wheel_lines() -> u16 {
        3
    }
    fn default_capture() -> bool {
        true
    }
}

impl Default for MouseConfig {
    fn default() -> Self {
        Self {
            wheel_lines: 3,
            capture: true,
        }
    }
}

/// Tool progress configuration. Story 16.9, AC4.
///
/// `live_tail` is the kill-switch — default OFF so the bash-adapter refactor
/// can prove stable before the visible surface is turned on.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolProgressConfig {
    /// Enable streaming stdout tail for long-running tools. Default false.
    #[serde(default = "ToolProgressConfig::default_live_tail")]
    pub live_tail: bool,
    /// Consumer ring-buffer line cap (for the producer). Clamped to [1, 16].
    #[serde(default = "ToolProgressConfig::default_tail_lines")]
    pub tail_lines: u8,
    /// Minimum elapsed ms before the producer emits its first event. Default 3000.
    #[serde(default = "ToolProgressConfig::default_threshold_ms")]
    pub threshold_ms: u64,
}

impl ToolProgressConfig {
    fn default_live_tail() -> bool {
        false
    }
    fn default_tail_lines() -> u8 {
        4
    }
    fn default_threshold_ms() -> u64 {
        3000
    }

    pub fn tail_lines_clamped(&self) -> usize {
        self.tail_lines.clamp(1, 16) as usize
    }

    /// Validates the config, emitting `tracing::warn!` when clamping is applied.
    /// Returns the clamped `tail_lines` value.
    pub fn validate(&self) -> usize {
        let clamped = self.tail_lines_clamped();
        if self.tail_lines < 1 {
            tracing::warn!(
                tail_lines = self.tail_lines,
                clamped,
                "tool_progress.tail_lines below minimum (1); clamped up"
            );
        } else if self.tail_lines > 16 {
            tracing::warn!(
                tail_lines = self.tail_lines,
                clamped,
                "tool_progress.tail_lines above maximum (16); clamped down"
            );
        }
        clamped
    }
}

impl Default for ToolProgressConfig {
    fn default() -> Self {
        Self {
            live_tail: false,
            tail_lines: 4,
            threshold_ms: 3000,
        }
    }
}

/// Notification lifetimes (Story 21.1 AC1, OD-1). `[notifications]` keys are
/// whole seconds, clamped to `[MIN_TTL_SECS, MAX_TTL_SECS]`; the 60 s ceiling is
/// not configurable (an error must never outlive a minute on screen).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationsConfig {
    #[serde(default = "NotificationsConfig::default_info_ttl_secs")]
    pub info_ttl_secs: u64,
    #[serde(default = "NotificationsConfig::default_success_ttl_secs")]
    pub success_ttl_secs: u64,
    #[serde(default = "NotificationsConfig::default_warning_ttl_secs")]
    pub warning_ttl_secs: u64,
    #[serde(default = "NotificationsConfig::default_error_ttl_secs")]
    pub error_ttl_secs: u64,
}

/// The effective (clamped) lifetimes in whole seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotificationTtlSecs {
    pub info: u64,
    pub success: u64,
    pub warning: u64,
    pub error: u64,
}

impl NotificationsConfig {
    pub const MIN_TTL_SECS: u64 = 1;
    pub const MAX_TTL_SECS: u64 = 60;

    fn default_info_ttl_secs() -> u64 {
        4
    }
    fn default_success_ttl_secs() -> u64 {
        4
    }
    fn default_warning_ttl_secs() -> u64 {
        10
    }
    fn default_error_ttl_secs() -> u64 {
        60
    }

    fn clamp_one(key: &str, value: u64) -> u64 {
        let clamped = value.clamp(Self::MIN_TTL_SECS, Self::MAX_TTL_SECS);
        if clamped != value {
            tracing::warn!(
                key,
                value,
                clamped,
                "notifications ttl outside [1, 60] seconds; clamped"
            );
        }
        clamped
    }

    /// Clamp every lifetime to `[1, 60]` seconds, warning for each change.
    pub fn clamped(&self) -> NotificationTtlSecs {
        NotificationTtlSecs {
            info: Self::clamp_one("notifications.info_ttl_secs", self.info_ttl_secs),
            success: Self::clamp_one("notifications.success_ttl_secs", self.success_ttl_secs),
            warning: Self::clamp_one("notifications.warning_ttl_secs", self.warning_ttl_secs),
            error: Self::clamp_one("notifications.error_ttl_secs", self.error_ttl_secs),
        }
    }
}

impl Default for NotificationsConfig {
    fn default() -> Self {
        Self {
            info_ttl_secs: Self::default_info_ttl_secs(),
            success_ttl_secs: Self::default_success_ttl_secs(),
            warning_ttl_secs: Self::default_warning_ttl_secs(),
            error_ttl_secs: Self::default_error_ttl_secs(),
        }
    }
}

/// How the local Stage shows committed reasoning (Story 21.9 D6): `Folded` is
/// one `◇ Thinking · …` row; `Expanded` keeps that row and the body under it.
/// The type's default is `Expanded` (nothing hidden for a caller that never
/// chose); the `[markdown]` setting defaults to `Folded`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReasoningDisplay {
    Folded,
    #[default]
    Expanded,
}

/// Onboarding (`[onboarding]`). `offer_tour` offers the guided tour once on a local launch until
/// it is answered; `persistent_hints` keeps the contextual status hints after the usual five
/// sessions; `team` adds the team defaults layer (Plan mode, expanded reasoning, persistent
/// hints, the tour offer) below every explicit setting. Each is off unless a user or a team file
/// turns it on.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OnboardingConfig {
    #[serde(default)]
    pub team: bool,
    #[serde(default)]
    pub offer_tour: bool,
    #[serde(default)]
    pub persistent_hints: bool,
}

/// Markdown presentation (`[markdown]`, Story 21.13 D5). `code_max_rows` caps a
/// fenced code block on the local Stage; the rest is reached in the block
/// viewer. Read as an `i64` so a negative or zero value clamps instead of
/// invalidating the whole config. `reasoning` (Story 21.9 D9) is read as a
/// string for the same reason: an unknown value never invalidates the config.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarkdownConfig {
    #[serde(default = "MarkdownConfig::default_code_max_rows")]
    pub code_max_rows: i64,
    #[serde(default = "MarkdownConfig::default_reasoning")]
    pub reasoning: String,
    /// Story 21.15: colour closed fenced code of the curated languages. A display-only
    /// switch (no geometry changes); `false` leaves every block plain.
    #[serde(default = "MarkdownConfig::default_syntax_highlight")]
    pub syntax_highlight: bool,
}

impl MarkdownConfig {
    pub const MIN_CODE_MAX_ROWS: i64 = 1;
    pub const MAX_CODE_MAX_ROWS: i64 = 1000;

    fn default_code_max_rows() -> i64 {
        30
    }

    fn default_reasoning() -> String {
        "folded".to_owned()
    }

    fn default_syntax_highlight() -> bool {
        true
    }

    /// The effective cap in rows, clamped to `[1, 1000]` with a warning.
    pub fn code_max_rows(&self) -> u16 {
        let clamped = self
            .code_max_rows
            .clamp(Self::MIN_CODE_MAX_ROWS, Self::MAX_CODE_MAX_ROWS);
        if clamped != self.code_max_rows {
            tracing::warn!(
                value = self.code_max_rows,
                clamped,
                "markdown.code_max_rows outside [1, 1000]; clamped"
            );
        }
        u16::try_from(clamped).unwrap_or(30)
    }

    /// The effective reasoning display: `"expanded"` expands; `"folded"` and
    /// any unknown value fold (an unknown value warns).
    pub fn reasoning(&self) -> ReasoningDisplay {
        match self.reasoning.as_str() {
            "expanded" => ReasoningDisplay::Expanded,
            "folded" => ReasoningDisplay::Folded,
            other => {
                tracing::warn!(
                    value = other,
                    "markdown.reasoning must be \"folded\" or \"expanded\"; folding"
                );
                ReasoningDisplay::Folded
            }
        }
    }
}

impl Default for MarkdownConfig {
    fn default() -> Self {
        Self {
            code_max_rows: Self::default_code_max_rows(),
            reasoning: Self::default_reasoning(),
            syntax_highlight: Self::default_syntax_highlight(),
        }
    }
}

/// Sandbox enforcement configuration (Story 9.5 ADR-06-04, amended by
/// Story 23.1 ADR-23-1-01).
///
/// Threaded through the existing 7-layer Figment stack.
///
/// `adapter`: `"auto"` (default: Landlock on Linux when the kernel has ABI 3+,
/// otherwise unconfined with a notice and YOLO refused), `"landlock"`
/// (required: startup fails without it) or `"noop"` (off).
/// `writable_roots` widen the writable set, `network = false` blocks TCP
/// bind/connect (Landlock ABI 4+), `deny_read` adds paths tool commands cannot
/// read. Relative paths resolve against the workspace; `~/` against home.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SandboxConfig {
    #[serde(default = "SandboxConfig::default_adapter")]
    pub adapter: String,
    #[serde(default)]
    pub writable_roots: Vec<std::path::PathBuf>,
    #[serde(default = "SandboxConfig::default_network")]
    pub network: bool,
    #[serde(default)]
    pub deny_read: Vec<std::path::PathBuf>,
    /// Story 23.1 (review H1): where the effective values came from, filled by
    /// the config loader. Workspace layers can only tighten `[sandbox]`; their
    /// ignored weakening attempts are recorded here. Never read from a file.
    #[serde(skip)]
    pub provenance: crate::domain::models::sandbox::SandboxProvenance,
}

impl SandboxConfig {
    fn default_adapter() -> String {
        "auto".to_string()
    }

    fn default_network() -> bool {
        true
    }
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            adapter: Self::default_adapter(),
            writable_roots: Vec::new(),
            network: Self::default_network(),
            deny_read: Vec::new(),
            provenance: crate::domain::models::sandbox::SandboxProvenance::default(),
        }
    }
}

/// Per-turn tool exposure strategy configuration (Story 9.4).
///
/// Threaded through the existing 7-layer Figment stack at
/// `src/infrastructure/config.rs:96-132` — no new precedence rules.
///
/// # Phase A
///
/// Accepts ONLY `"static-full"` (the default). Selecting `"meta-search"`
/// produces an actionable startup error pointing at ADR-09-01 v2.2
/// §Phase B Prerequisites — the `MetaSearchExposure` impl is deferred to
/// Story 9.7.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolsExposureConfig {
    /// Strategy kind. Phase A: `"static-full"` only. Reserved Phase B values:
    /// `"meta-search"` (ADR-09-02 v1 §Decision shared infrastructure).
    #[serde(default = "ToolsExposureConfig::default_exposure")]
    pub exposure: String,
}

impl ToolsExposureConfig {
    fn default_exposure() -> String {
        "static-full".to_string()
    }
}

impl Default for ToolsExposureConfig {
    fn default() -> Self {
        Self {
            exposure: Self::default_exposure(),
        }
    }
}

/// Message-tier context-assembler strategy selection (Story 11.6).
///
/// The ONLY config touchpoint Story 11.6 adds — an opt-in *strategy name*,
/// never a parameter. `GroupingConfig` thresholds are internal constants and
/// are deliberately NOT exposed here (FR121 / ADR-11-2 "zero user-visible
/// settings"). Mirrors the `[tools].exposure` precedent: accepts only known
/// names; an unknown name produces an actionable startup error.
///
/// Accepts `"passthrough"` (the default — byte-identical to pre-11.0 behaviour,
/// so AC-11.6.5 holds out of the box) and `"windowing"` (Algorithm A+).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssemblerConfig {
    /// Strategy name: `"passthrough"` (default) or `"windowing"`.
    #[serde(default = "AssemblerConfig::default_strategy")]
    pub strategy: String,
}

impl AssemblerConfig {
    fn default_strategy() -> String {
        "passthrough".to_string()
    }
}

impl Default for AssemblerConfig {
    fn default() -> Self {
        Self {
            strategy: Self::default_strategy(),
        }
    }
}

/// Daemon-mode lifecycle configuration (Story 12.1a — `[daemon]` table).
///
/// Only consulted in daemon mode (`rustain daemon …`); the one-shot TUI ignores
/// it (the lifecycle boundaries it drives are daemon-gated per AC-12-1a-7).
///
/// Parsing is deferred to the typed accessors (`parsed_daily_reset` /
/// `parsed_idle_timeout`) so that loading config for non-daemon runs never fails
/// on a malformed `[daemon]` value; the daemon body validates eagerly at startup
/// via [`DaemonConfig::validate`] (AC-12-1a-7 Task 7) and surfaces an actionable
/// error instead of silently falling back to a surprising default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DaemonConfig {
    /// Wall-clock daily-reset time in `"HH:MM"` (24h). At this time the daemon
    /// resets its conversation context and finalizes the daily log, emitting a
    /// single `SessionBoundary::DailyReset` (AC-12-1a-5).
    #[serde(default = "DaemonConfig::default_daily_reset")]
    pub daily_reset: String,
    /// Idle window after which the daemon enters its low-power state, e.g.
    /// `"4h"`, `"30m"`, `"90s"`, `"1d"`. Grammar: `^\d+[smhd]$` (AC-12-1a-6).
    #[serde(default = "DaemonConfig::default_idle_timeout")]
    pub idle_timeout: String,
    /// Whether entering the low-power (idle) state also emits a
    /// `SessionBoundary::IdleTimeout` (AC-12-1a-6 — configurable; default on).
    #[serde(default = "DaemonConfig::default_low_power_emits_boundary")]
    pub low_power_emits_boundary: bool,
}

impl DaemonConfig {
    fn default_daily_reset() -> String {
        "04:00".to_string()
    }
    fn default_idle_timeout() -> String {
        "4h".to_string()
    }
    fn default_low_power_emits_boundary() -> bool {
        true
    }

    /// Parse `daily_reset` (`"HH:MM"`) into a `chrono::NaiveTime`.
    pub fn parsed_daily_reset(&self) -> Result<chrono::NaiveTime, String> {
        chrono::NaiveTime::parse_from_str(&self.daily_reset, "%H:%M").map_err(|_| {
            format!(
                "[daemon] daily_reset = \"{}\" is not a valid 24h time — expected \"HH:MM\" (e.g. \"04:00\")",
                self.daily_reset
            )
        })
    }

    /// Parse `idle_timeout` (`^\d+[smhd]$`) into a `std::time::Duration`.
    ///
    /// Hand-rolled (no `humantime` dep — Story 12.1a Q#3, recommendation taken):
    /// the grammar is a single integer followed by one of `s`/`m`/`h`/`d`.
    pub fn parsed_idle_timeout(&self) -> Result<std::time::Duration, String> {
        parse_duration_smhd(&self.idle_timeout)
    }

    /// Eager validation for the daemon startup path (Task 7): both fields must
    /// parse, else return an actionable error rather than a surprising default.
    pub fn validate(&self) -> Result<(), String> {
        self.parsed_daily_reset()?;
        self.parsed_idle_timeout()?;
        Ok(())
    }
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            daily_reset: Self::default_daily_reset(),
            idle_timeout: Self::default_idle_timeout(),
            low_power_emits_boundary: Self::default_low_power_emits_boundary(),
        }
    }
}

/// Parse the `^\d+[smhd]$` duration grammar (Story 12.1a Task 7). Pure, so it is
/// unit-testable without any timers (project law: determinism > realism).
pub fn parse_duration_smhd(s: &str) -> Result<std::time::Duration, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err(
            "[daemon] idle_timeout is empty — expected e.g. \"4h\", \"30m\", \"90s\", \"1d\""
                .to_string(),
        );
    }
    let (num_str, unit) = s.split_at(s.len() - 1);
    let unit_char = unit
        .chars()
        .next()
        .expect("split_at leaves one trailing char");
    let multiplier_secs: u64 = match unit_char {
        's' => 1,
        'm' => 60,
        'h' => 60 * 60,
        'd' => 24 * 60 * 60,
        other => {
            return Err(format!(
                "[daemon] idle_timeout = \"{s}\" has unknown unit '{other}' — expected one of s/m/h/d (e.g. \"4h\")"
            ));
        }
    };
    let value: u64 = num_str.parse().map_err(|_| {
        format!(
            "[daemon] idle_timeout = \"{s}\" is not a number followed by s/m/h/d (e.g. \"4h\", \"30m\")"
        )
    })?;
    value
        .checked_mul(multiplier_secs)
        .map(std::time::Duration::from_secs)
        .ok_or_else(|| format!("[daemon] idle_timeout = \"{s}\" overflows the supported range"))
}

/// Per-turn skill exposure strategy configuration (Story 9.6).
///
/// Threaded through the existing 7-layer Figment stack at
/// `src/infrastructure/config.rs` — no new precedence rules.
///
/// # Phase A
///
/// Accepts ONLY `"l1-metadata"` (the DEFAULT per ADR-09-02 §Decision, INVERTED
/// from Tools' `static-full` default per evidence asymmetry) and `"static-full"`
/// (codex-parity opt-in fallback). Selecting `"meta-search"` produces an
/// actionable startup error pointing at ADR-09-02 §Phase B Prerequisites.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkillExposureConfig {
    /// Strategy kind. Phase A: `"l1-metadata"` (default) or `"static-full"`.
    /// Reserved Phase B: `"meta-search"` (Story 9.7).
    #[serde(default = "SkillExposureConfig::default_kind")]
    pub kind: String,
}

impl SkillExposureConfig {
    fn default_kind() -> String {
        "l1-metadata".to_string()
    }
}

impl Default for SkillExposureConfig {
    fn default() -> Self {
        Self {
            kind: Self::default_kind(),
        }
    }
}

/// Phase B search configuration per ADR-09-02 v2 §Audience Split.
///
/// `skills` and `tools` are independent per-port runtime knobs (NOT
/// compile-time forks — the `meta-search` cargo feature gates both;
/// Figment chooses which port indexes when the feature is compiled).
///
/// # Asymmetric defaults
///
/// `skills = "on"`: Skills ecosystem evidence saturates (7 signals per
/// ADR-09-02 §Context). When the user opts into `[skill_exposure].kind = "meta-search"`,
/// the `MetaSearchExposure` skill-side adapter substitutes the per-turn
/// L1 metadata block with the `search_skills` / `search_tools` builtin tools.
///
/// `tools = "off"`: MCP ecosystem evidence is partial (Arcade single-anchor
/// per Mary Round 2). When the user sets `[tools].exposure = "meta-search"`
/// without flipping `[search] tools = "on"`, the system rejects at startup
/// with an actionable error pointing at the evidence asymmetry.
///
/// # DO NOT silently restore symmetry
///
/// See `composition/mod.rs::build_tool_exposure` + `build_skill_exposure`
/// asymmetry-by-design guard comments (extended Phase B for the search
/// table) and `epic-9-design-flags-2026-05-20.md` Flag 4 + Flag 5.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchConfig {
    #[serde(default = "default_search_skills")]
    pub skills: String,
    #[serde(default = "default_search_tools")]
    pub tools: String,
}

fn default_search_skills() -> String {
    "on".into()
}
fn default_search_tools() -> String {
    "off".into()
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            skills: default_search_skills(),
            tools: default_search_tools(),
        }
    }
}

impl SearchConfig {
    pub fn validate(&self) -> Result<(), String> {
        for (field, val) in [("skills", &self.skills), ("tools", &self.tools)] {
            if val != "on" && val != "off" {
                return Err(format!(
                    "[search].{} = '{}' is invalid — must be \"on\" or \"off\"",
                    field, val
                ));
            }
        }
        Ok(())
    }
}

/// Application configuration loaded from file + env.
///
/// NOTE (Story 5-1 Task 3.5): we intentionally do NOT use
/// `#[serde(deny_unknown_fields)]`. Skills (Story 5-1), agents (Story 5-4),
/// and future profile/provider config blocks will be added incrementally;
/// rejecting unknown top-level keys would force users to upgrade rustain in
/// lockstep with any shared team config.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default = "AppConfig::default_model")]
    pub model: String,
    /// Active profile name (Story 8.2 AC-13). Default: "coding".
    /// Overridable via --profile CLI flag (highest), RUSTAIN_PROFILE env var, or this field.
    #[serde(default = "AppConfig::default_active_profile", alias = "activeProfile")]
    pub active_profile: String,
    #[serde(default = "AppConfig::default_log_level")]
    pub log_level: String,
    #[serde(default = "AppConfig::default_log_max_size_mb")]
    pub log_max_size_mb: u64,
    #[serde(default = "AppConfig::default_log_retain_count")]
    pub log_retain_count: usize,
    /// Maximum number of checkpoints to retain per conversation.
    /// Older checkpoints (and their file snapshots) are pruned when a new
    /// checkpoint is created and the count exceeds this threshold.
    /// `None` means unlimited retention (not recommended for long sessions).
    /// Config key: `[storage] snapshot_retention_count`. Default: 100.
    #[serde(default = "AppConfig::default_snapshot_retention_count")]
    pub snapshot_retention_count: Option<usize>,
    #[serde(default)]
    pub skills: SkillsConfig,
    #[serde(default)]
    pub runtime: RuntimeConfig,
    /// Start new sessions in Plan mode by default.
    #[serde(default)]
    pub default_plan_mode: bool,
    /// Provider configurations keyed by provider_id.
    /// If no `[provider]` section exists, the default Anthropic config is used.
    ///
    /// `BTreeMap` (not `HashMap`): startup picks the active provider as the
    /// lexicographically-first enabled entry — iteration order must be
    /// deterministic across launches.
    #[serde(default)]
    pub provider: std::collections::BTreeMap<String, ProviderConfig>,
    /// Mouse configuration (scroll lines, capture on/off). Story 16.8, AC6 + AC14.
    #[serde(default)]
    pub mouse: MouseConfig,
    /// Tool progress configuration (stdout tail, counter). Story 16.9, AC4.
    #[serde(default)]
    pub tool_progress: ToolProgressConfig,
    /// Notification lifetimes (`[notifications]`). Story 21.1 AC1.
    #[serde(default)]
    pub notifications: NotificationsConfig,
    /// Markdown presentation (`[markdown]`). Story 21.13 D5.
    #[serde(default)]
    pub markdown: MarkdownConfig,
    /// First-launch onboarding (`[onboarding]`).
    #[serde(default)]
    pub onboarding: OnboardingConfig,
    /// Tiered model router configuration. Story 7.1c, AC2.
    #[serde(default)]
    pub router: crate::domain::models::router::RouterConfig,
    /// Per-model pricing rates keyed by `model_id`. Story 7.5 AC1.
    /// Missing entries fall back to `n/a` cost display (AC6).
    #[serde(default = "AppConfig::default_pricing_catalog")]
    pub pricing: std::collections::HashMap<String, PricingConfig>,
    /// Daily budget configuration. Story 7.5 AC5.
    #[serde(default)]
    pub budget: BudgetConfig,
    /// Per-turn tool exposure strategy configuration. Story 9.4.
    #[serde(default)]
    pub tools: ToolsExposureConfig,
    /// Message-tier context-assembler strategy selection. Story 11.6.
    /// Defaults to `"passthrough"` (behaviour-preserving).
    #[serde(default)]
    pub assembler: AssemblerConfig,
    /// Per-turn skill exposure strategy configuration. Story 9.6.
    /// Defaults to `"l1-metadata"` (the spec-aligned default per ADR-09-02 §Decision,
    /// INVERTED from the Tools track which defaults to `static-full`).
    #[serde(default)]
    pub skill_exposure: SkillExposureConfig,
    /// OS-level sandbox enforcement configuration (Story 9.5, Story 23.1).
    /// Defaults to `"auto"`: Landlock on Linux when the kernel supports it.
    #[serde(default)]
    pub sandbox: SandboxConfig,
    /// Phase B search configuration per ADR-09-02 v2 §Audience Split.
    ///
    /// `skills` and `tools` are independent per-port runtime knobs (NOT
    /// compile-time forks — the `meta-search` cargo feature gates both;
    /// Figment chooses which port indexes when the feature is compiled).
    #[serde(default)]
    pub search: SearchConfig,
    /// Plan execution configuration (Story 10.5).
    #[serde(default)]
    pub plan: PlanConfig,
    /// Subagent approval routing policy (Story 10.X-AUTO).
    #[serde(default)]
    pub subagents: SubagentsConfig,
    /// Daemon-mode lifecycle configuration (Story 12.1a). Only consulted in
    /// daemon mode; the one-shot TUI ignores it. Last field, mirrors `subagents`.
    #[serde(default)]
    pub daemon: DaemonConfig,
    /// Adaptive `/fanout` review-burden threshold. Requests above this value
    /// surface the spawn gate; requests at-or-below proceed silently. The
    /// executor's static `FORK_JOIN_SPAWN_CAP` still hard-bounds all requests.
    #[serde(default = "AppConfig::default_fanout_spawn_gate_threshold")]
    pub fanout_spawn_gate_threshold: usize,
    /// Story 23.6 — ordered provider/model alternatives and per-role models.
    /// Operator-owned: `ConfigSnapshot::load` replaces whatever the merged layers
    /// carried with the table read from trusted layers only, so a workspace file
    /// or an active profile can neither add nor rebind a route.
    #[serde(default)]
    pub failover: crate::domain::models::failover::FailoverConfig,
    /// Story 23.3 — oversized tool-output offload. Consulted only by builds with the
    /// `tool-output-offload` feature, on a host whose sandbox protects the session store.
    #[serde(default)]
    pub tool_output: ToolOutputConfig,
    /// Story 24.3 — the durable per-task work record. Operator-owned: `ConfigSnapshot::load`
    /// replaces whatever the merged layers carried with the value read from operator-owned
    /// layers only, so a workspace file or a profile can never turn recording off.
    #[serde(default)]
    pub work_record: WorkRecordConfig,
    /// Story 28.1 — shared rooms, off by default. Operator-owned: `ConfigSnapshot::load`
    /// sets it from `-c`, the environment, an explicit config file and the user config
    /// only, so a workspace file, a local override or a profile can neither turn rooms on
    /// nor override the operator's choice.
    #[serde(default)]
    pub rooms: RoomsConfig,
    /// The layer that decided `rooms.enabled`. Runtime-only.
    #[serde(skip)]
    pub rooms_source: RoomsSettingSource,
    /// Story 22.1a — the requested reasoning effort; `default` sends nothing.
    /// A profile layer may override it; `ask --effort` overrides it for one run.
    #[serde(default)]
    pub effort: crate::domain::models::reasoning::Reasoning,
    /// Story 22.1a — per-model reasoning overrides keyed `"<provider>/<model>"`.
    #[serde(default)]
    pub models: std::collections::BTreeMap<
        String,
        crate::domain::models::reasoning::ModelReasoningOverride,
    >,
    /// The same two settings as read from operator-owned layers only (never the
    /// workspace file, local override or profile). Runtime-only; unattended hosts use it.
    #[serde(skip)]
    pub operator_effort: OperatorEffort,
    /// Story 24.2 (D-93): the one channel-approval recipient, read from
    /// operator-owned layers only (`[channel_approvals] recipient`). Never from the
    /// workspace file, a local override or a profile, and never selected by a
    /// workspace-chosen profile. `None` = channel approvals are off.
    #[serde(skip)]
    pub operator_channel_approval_recipient: Option<String>,
}

/// Effort settings from operator-owned configuration layers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OperatorEffort {
    pub effort: crate::domain::models::reasoning::Reasoning,
    pub models: std::collections::BTreeMap<
        String,
        crate::domain::models::reasoning::ModelReasoningOverride,
    >,
}

/// `[work_record]`: the durable per-task record of what the agent did (Story 24.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkRecordConfig {
    /// Record every admitted turn. On by default; only an operator-owned layer can turn it off.
    #[serde(default = "WorkRecordConfig::default_enabled")]
    pub enabled: bool,
}

impl WorkRecordConfig {
    fn default_enabled() -> bool {
        true
    }
}

impl Default for WorkRecordConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// `[rooms]`: the trusted switch for shared rooms and the labels this host declares in a room
/// (Story 28.1). Nothing listens, sends or signs for a room while it is off. Every key is read
/// from operator-owned layers only: the labels are this host's own claim, signed into rooms it
/// creates and joins, so a workspace file, a local override or a profile must not set them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoomsConfig {
    /// Off unless an operator-owned layer sets it.
    #[serde(default)]
    pub enabled: bool,
    /// The operator label. `ConfigSnapshot::load` defaults it to the process's account name;
    /// the built-in default below is only for configurations built without a load.
    #[serde(default = "RoomsConfig::default_operator")]
    pub operator: String,
    /// The agent's declared name.
    #[serde(default = "RoomsConfig::default_agent")]
    pub agent: String,
    /// The agent's declared domain.
    #[serde(default = "RoomsConfig::default_domain")]
    pub domain: String,
}

impl RoomsConfig {
    pub const DEFAULT_OPERATOR: &'static str = "operator";
    pub const DEFAULT_AGENT: &'static str = "agent";
    pub const DEFAULT_DOMAIN: &'static str = "general";

    fn default_operator() -> String {
        Self::DEFAULT_OPERATOR.to_owned()
    }

    fn default_agent() -> String {
        Self::DEFAULT_AGENT.to_owned()
    }

    fn default_domain() -> String {
        Self::DEFAULT_DOMAIN.to_owned()
    }
}

impl Default for RoomsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            operator: Self::default_operator(),
            agent: Self::default_agent(),
            domain: Self::default_domain(),
        }
    }
}

/// The operator-owned layer whose `rooms.enabled` is in force.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum RoomsSettingSource {
    /// No layer sets the key: the built-in default.
    #[default]
    Default,
    /// The user config file.
    User,
    /// The file named with `--config-file`.
    ExplicitFile(std::path::PathBuf),
    /// A `RUSTAIN_ROOMS__ENABLED` environment variable.
    Environment,
    /// A `-c rooms.enabled=...` override.
    Override,
}

/// `[tool_output]`: when a tool result is large enough to be kept out of the conversation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolOutputConfig {
    /// A result of more than this many bytes is offloaded; exactly this many stays inline.
    /// Unset: 64 KiB. Values below 256 are refused when the session store is bound.
    #[serde(default)]
    pub offload_threshold_bytes: Option<usize>,
}

impl AppConfig {
    /// The permission mode a session starts in: `Plan` when `default_plan_mode` is on
    /// (explicitly or through the `onboarding.team` switch), otherwise `Normal`.
    pub fn initial_permission_mode(&self) -> crate::domain::models::permission::PermissionMode {
        use crate::domain::models::permission::PermissionMode;
        if self.default_plan_mode {
            PermissionMode::Plan
        } else {
            PermissionMode::Normal
        }
    }

    fn default_model() -> String {
        "claude-sonnet-4-6".to_string()
    }
    fn default_active_profile() -> String {
        "coding".to_string()
    }
    fn default_log_level() -> String {
        "info".to_string()
    }
    fn default_log_max_size_mb() -> u64 {
        10
    }
    fn default_log_retain_count() -> usize {
        3
    }
    fn default_snapshot_retention_count() -> Option<usize> {
        Some(100)
    }
    fn default_fanout_spawn_gate_threshold() -> usize {
        crate::domain::models::orchestration::FORK_JOIN_SPAWN_CAP
    }

    /// Curated default pricing catalog (Story 7.5 AC1; Dev Notes §"Default
    /// pricing catalog"). USD per 1,000,000 tokens, verified May 2026.
    ///
    /// Local LLMs (Ollama, llama.cpp via `OpenAiCompatibleVariant::Custom`)
    /// ship NO catalog entry — `cost_for_entry` returns `None` for them and
    /// the panel renders `n/a` per AC6.
    pub fn default_pricing_catalog() -> std::collections::HashMap<String, PricingConfig> {
        use std::collections::HashMap;
        let mut m = HashMap::new();
        // Anthropic
        // `claude-sonnet-4-6` is the load-bearing key: returned by `default_model()`,
        // used 7x in `src/adapters/anthropic/mod.rs` as the model ID sent to the API,
        // and what the ledger records. There is exactly ONE Sonnet-4 catalog entry
        // (per Epic 7 retro AI-7.3 canonicalization, resolving DF-S76-2).
        m.insert(
            "claude-sonnet-4-6".to_string(),
            PricingConfig {
                input_per_million: 3.00,
                output_per_million: 15.00,
                cache_creation_per_million: Some(3.75),
                cache_read_per_million: Some(0.30),
                reasoning_per_million: None,
            },
        );
        m.insert(
            "claude-haiku-4-5-20251001".to_string(),
            PricingConfig {
                input_per_million: 0.80,
                output_per_million: 4.00,
                cache_creation_per_million: Some(1.00),
                cache_read_per_million: Some(0.08),
                reasoning_per_million: None,
            },
        );
        m.insert(
            "claude-opus-4-7".to_string(),
            PricingConfig {
                input_per_million: 15.00,
                output_per_million: 75.00,
                cache_creation_per_million: Some(18.75),
                cache_read_per_million: Some(1.50),
                reasoning_per_million: None,
            },
        );
        // OpenAI
        m.insert(
            "gpt-4o".to_string(),
            PricingConfig {
                input_per_million: 2.50,
                output_per_million: 10.00,
                cache_creation_per_million: None,
                cache_read_per_million: None,
                reasoning_per_million: None,
            },
        );
        m.insert(
            "gpt-4o-mini".to_string(),
            PricingConfig {
                input_per_million: 0.15,
                output_per_million: 0.60,
                cache_creation_per_million: None,
                cache_read_per_million: None,
                reasoning_per_million: None,
            },
        );
        m.insert(
            "o1".to_string(),
            PricingConfig {
                input_per_million: 15.00,
                output_per_million: 60.00,
                cache_creation_per_million: None,
                cache_read_per_million: None,
                reasoning_per_million: None,
            },
        );
        m.insert(
            "o3-mini".to_string(),
            PricingConfig {
                input_per_million: 1.10,
                output_per_million: 4.40,
                cache_creation_per_million: None,
                cache_read_per_million: None,
                reasoning_per_million: None,
            },
        );
        // Google
        m.insert(
            "gemini-2.0-flash".to_string(),
            PricingConfig {
                input_per_million: 0.10,
                output_per_million: 0.40,
                cache_creation_per_million: None,
                cache_read_per_million: None,
                reasoning_per_million: None,
            },
        );
        m.insert(
            "gemini-2.5-pro-preview-03-25".to_string(),
            PricingConfig {
                input_per_million: 1.25,
                output_per_million: 5.00,
                cache_creation_per_million: None,
                cache_read_per_million: None,
                reasoning_per_million: None,
            },
        );
        // DeepSeek
        m.insert(
            "deepseek-chat".to_string(),
            PricingConfig {
                input_per_million: 0.27,
                output_per_million: 1.10,
                cache_creation_per_million: None,
                cache_read_per_million: None,
                reasoning_per_million: None,
            },
        );
        m.insert(
            "deepseek-reasoner".to_string(),
            PricingConfig {
                input_per_million: 0.55,
                output_per_million: 2.19,
                cache_creation_per_million: None,
                cache_read_per_million: None,
                reasoning_per_million: None,
            },
        );
        m
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            model: "claude-sonnet-4-6".to_string(),
            active_profile: "coding".to_string(),
            log_level: "info".to_string(),
            log_max_size_mb: 10,
            log_retain_count: 3,
            snapshot_retention_count: Some(100),
            skills: SkillsConfig::default(),
            runtime: RuntimeConfig::default(),
            default_plan_mode: false,
            provider: std::collections::BTreeMap::new(),
            mouse: MouseConfig::default(),
            tool_progress: ToolProgressConfig::default(),
            notifications: NotificationsConfig::default(),
            markdown: MarkdownConfig::default(),
            onboarding: OnboardingConfig::default(),
            router: crate::domain::models::router::RouterConfig::default(),
            pricing: Self::default_pricing_catalog(),
            budget: BudgetConfig::default(),
            tools: ToolsExposureConfig::default(),
            assembler: AssemblerConfig::default(),
            skill_exposure: SkillExposureConfig::default(),
            sandbox: SandboxConfig::default(),
            search: SearchConfig::default(),
            plan: PlanConfig::default(),
            subagents: SubagentsConfig::default(),
            fanout_spawn_gate_threshold: Self::default_fanout_spawn_gate_threshold(),
            daemon: DaemonConfig::default(),
            failover: crate::domain::models::failover::FailoverConfig::default(),
            tool_output: ToolOutputConfig::default(),
            work_record: WorkRecordConfig::default(),
            rooms: RoomsConfig::default(),
            rooms_source: RoomsSettingSource::default(),
            effort: Default::default(),
            models: Default::default(),
            operator_effort: Default::default(),
            operator_channel_approval_recipient: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn story21_14_an_invalid_search_switch_names_the_field_and_the_allowed_values() {
        let config = SearchConfig {
            skills: "maybe".to_owned(),
            tools: "on".to_owned(),
        };
        assert_eq!(
            config.validate().expect_err("only on and off are accepted"),
            "[search].skills = 'maybe' is invalid — must be \"on\" or \"off\""
        );
    }

    #[test]
    fn daemon_config_defaults_are_valid() {
        let d = DaemonConfig::default();
        assert_eq!(d.daily_reset, "04:00");
        assert_eq!(d.idle_timeout, "4h");
        assert!(d.low_power_emits_boundary);
        assert!(d.validate().is_ok());
        assert_eq!(
            d.parsed_idle_timeout().unwrap(),
            std::time::Duration::from_secs(4 * 60 * 60)
        );
    }

    #[test]
    fn parse_duration_smhd_covers_all_units() {
        use std::time::Duration;
        assert_eq!(parse_duration_smhd("90s").unwrap(), Duration::from_secs(90));
        assert_eq!(
            parse_duration_smhd("30m").unwrap(),
            Duration::from_secs(1800)
        );
        assert_eq!(
            parse_duration_smhd("4h").unwrap(),
            Duration::from_secs(14400)
        );
        assert_eq!(
            parse_duration_smhd("1d").unwrap(),
            Duration::from_secs(86400)
        );
        assert_eq!(
            parse_duration_smhd(" 2h ").unwrap(),
            Duration::from_secs(7200)
        );
    }

    #[test]
    fn parse_duration_smhd_rejects_garbage() {
        assert!(parse_duration_smhd("").is_err());
        assert!(parse_duration_smhd("4").is_err()); // no unit
        assert!(parse_duration_smhd("4w").is_err()); // unknown unit
        assert!(parse_duration_smhd("abch").is_err()); // non-numeric
        assert!(parse_duration_smhd("h").is_err()); // no number
    }

    #[test]
    fn daemon_config_validate_rejects_bad_fields() {
        let bad_time = DaemonConfig {
            daily_reset: "25:99".into(),
            ..DaemonConfig::default()
        };
        assert!(bad_time.validate().is_err());
        let bad_dur = DaemonConfig {
            idle_timeout: "soon".into(),
            ..DaemonConfig::default()
        };
        assert!(bad_dur.validate().is_err());
    }

    #[test]
    fn daemon_table_deserializes_and_absent_uses_defaults() {
        let with_table: AppConfig = toml::from_str(
            "model = \"m\"\n[daemon]\ndaily_reset = \"06:30\"\nidle_timeout = \"2h\"\nlow_power_emits_boundary = false\n",
        )
        .expect("deserialize [daemon]");
        assert_eq!(with_table.daemon.daily_reset, "06:30");
        assert_eq!(with_table.daemon.idle_timeout, "2h");
        assert!(!with_table.daemon.low_power_emits_boundary);

        // Absent [daemon] table → defaults (non-daemon configs never fail to load).
        let no_table: AppConfig = toml::from_str("model = \"m\"\n").expect("deserialize");
        assert_eq!(no_table.daemon, DaemonConfig::default());
    }

    #[test]
    fn app_config_tool_progress_roundtrip() {
        let toml = r#"
model = "test-model"
[tool_progress]
live_tail = true
tail_lines = 8
threshold_ms = 5000
"#;
        let config: AppConfig = toml::from_str(toml).expect("deserialize");
        assert!(config.tool_progress.live_tail);
        assert_eq!(config.tool_progress.tail_lines, 8);
        assert_eq!(config.tool_progress.threshold_ms, 5000);

        // True round-trip: serialize back to TOML and verify key values preserved
        let serialized = toml::to_string(&config).expect("serialize");
        assert!(
            serialized.contains("live_tail = true"),
            "serialized TOML must contain live_tail"
        );
        assert!(
            serialized.contains("tail_lines = 8"),
            "serialized TOML must contain tail_lines"
        );
        assert!(
            serialized.contains("threshold_ms = 5000"),
            "serialized TOML must contain threshold_ms"
        );
    }

    #[test]
    fn tool_progress_tail_lines_clamps_out_of_range() {
        // Helper to construct a config with a specific tail_lines value
        // via serde deserialize (simulates user TOML input)
        fn parse_tail_lines(val: u8) -> ToolProgressConfig {
            let toml = format!("[tool_progress]\nlive_tail = false\ntail_lines = {}\n", val);
            let config: AppConfig = toml::from_str(&toml).expect("deserialize");
            config.tool_progress
        }

        let cfg = parse_tail_lines(4);
        assert_eq!(cfg.tail_lines_clamped(), 4);

        let cfg = parse_tail_lines(0);
        assert_eq!(cfg.tail_lines_clamped(), 1); // clamped up

        let cfg = parse_tail_lines(100);
        assert_eq!(cfg.tail_lines_clamped(), 16); // clamped down

        let cfg = parse_tail_lines(1);
        assert_eq!(cfg.tail_lines_clamped(), 1);

        let cfg = parse_tail_lines(16);
        assert_eq!(cfg.tail_lines_clamped(), 16);
    }

    #[test]
    fn app_config_router_roundtrip() {
        let toml = r#"
model = "test-model"
[router]
default_tier = "flagship"
threshold_tokens = 50000
max_retries = 3

[router.tier_models]
cheap_agentic = "cheap-model"
flagship = "flagship-model"

[router.step_tiers]
codegen = "flagship"
edit = "cheap_agentic"
test = "cheap_agentic"
plan = "flagship"
review = "flagship"
"#;
        let config: AppConfig = toml::from_str(toml).expect("deserialize");
        assert_eq!(
            config.router.default_tier,
            crate::domain::models::router::ModelTier::Flagship
        );
        assert_eq!(config.router.threshold_tokens, 50000);
        assert_eq!(config.router.max_retries, 3);
        assert_eq!(
            config
                .router
                .tier_models
                .get(&crate::domain::models::router::ModelTier::CheapAgentic),
            Some(&"cheap-model".to_string())
        );
        assert_eq!(
            config
                .router
                .tier_models
                .get(&crate::domain::models::router::ModelTier::Flagship),
            Some(&"flagship-model".to_string())
        );
        assert_eq!(
            config
                .router
                .step_tiers
                .get(&crate::domain::models::router::StepKind::Codegen),
            Some(&crate::domain::models::router::ModelTier::Flagship)
        );
        assert_eq!(
            config
                .router
                .step_tiers
                .get(&crate::domain::models::router::StepKind::Edit),
            Some(&crate::domain::models::router::ModelTier::CheapAgentic)
        );

        // Serialize back and assert key strings survive
        let serialized = toml::to_string(&config).expect("serialize");
        assert!(
            serialized.contains("default_tier = \"flagship\""),
            "serialized must contain default_tier"
        );
        assert!(
            serialized.contains("threshold_tokens = 50000"),
            "serialized must contain threshold_tokens"
        );
        assert!(
            serialized.contains("max_retries = 3"),
            "serialized must contain max_retries"
        );
        assert!(
            serialized.contains("cheap_agentic = \"cheap-model\""),
            "serialized must contain cheap_agentic tier model"
        );
        assert!(
            serialized.contains("codegen = \"flagship\""),
            "serialized must contain codegen step tier"
        );
    }

    #[test]
    fn app_config_router_defaults_when_missing() {
        let toml = r#"model = "test-model""#;
        let config: AppConfig = toml::from_str(toml).expect("deserialize");
        assert_eq!(
            config.router.default_tier,
            crate::domain::models::router::ModelTier::CheapAgentic
        );
        assert_eq!(config.router.threshold_tokens, 100_000);
        assert_eq!(config.router.max_retries, 2);
        assert!(
            config.router.tier_models.is_empty(),
            "tier_models should be empty by default (no hardcoded models)"
        );
        assert_eq!(
            config
                .router
                .step_tiers
                .get(&crate::domain::models::router::StepKind::Plan),
            Some(&crate::domain::models::router::ModelTier::Flagship)
        );
    }

    #[test]
    fn app_config_pricing_roundtrip() {
        // Canonical form is snake_case (post-Epic-7 AI-7.2 figment fix).
        // camelCase remains accepted as an alias for back-compat — see the
        // separate `app_config_pricing_camelcase_alias` test below.
        let toml_input = r#"
model = "test-model"

[pricing."claude-sonnet-4-6"]
input_per_million = 3.0
output_per_million = 15.0
"#;
        let config: AppConfig = toml::from_str(toml_input).expect("deserialize pricing");
        let p = config
            .pricing
            .get("claude-sonnet-4-6")
            .expect("sonnet pricing");
        assert_eq!(p.input_per_million, 3.0);
        assert_eq!(p.output_per_million, 15.0);
        assert_eq!(p.cache_creation_per_million, None);
        assert_eq!(p.cache_read_per_million, None);
        assert_eq!(p.reasoning_per_million, None);

        let serialized = toml::to_string(&config).expect("serialize");
        assert!(
            serialized.contains("input_per_million = 3.0"),
            "serialized must use snake_case canonical: {serialized}"
        );
        assert!(
            serialized.contains("output_per_million = 15.0"),
            "serialized must use snake_case canonical: {serialized}"
        );
    }

    /// camelCase alias accepted on deserialization (back-compat for any
    /// JSON-format configs migrated from Claude Code conventions).
    #[test]
    fn app_config_pricing_camelcase_alias() {
        let toml_input = r#"
model = "test-model"

[pricing."claude-sonnet-4-6"]
inputPerMillion = 3.0
outputPerMillion = 15.0
"#;
        let config: AppConfig =
            toml::from_str(toml_input).expect("deserialize pricing via camelCase alias");
        let p = config.pricing.get("claude-sonnet-4-6").unwrap();
        assert_eq!(p.input_per_million, 3.0);
        assert_eq!(p.output_per_million, 15.0);
    }

    #[test]
    fn app_config_pricing_snake_case_alias() {
        let toml_input = r#"
model = "test-model"

[pricing."deepseek/deepseek-v4-flash"]
input_per_million = 0.1122
output_per_million = 0.244
"#;
        let config: AppConfig = toml::from_str(toml_input).expect("deserialize pricing snake_case");
        let p = config
            .pricing
            .get("deepseek/deepseek-v4-flash")
            .expect("deepseek pricing");
        assert_eq!(p.input_per_million, 0.1122);
        assert_eq!(p.output_per_million, 0.244);
    }

    #[test]
    fn app_config_budget_snake_case_alias() {
        let toml_input = r#"
model = "test-model"

[budget]
daily_limit_usd = 10.0
"#;
        let config: AppConfig = toml::from_str(toml_input).expect("deserialize budget snake_case");
        assert_eq!(config.budget.daily_limit_usd, Some(10.0));
    }

    #[test]
    fn app_config_budget_roundtrip() {
        // Canonical form is snake_case (post-Epic-7 AI-7.2 figment fix).
        let toml_input = r#"
model = "test-model"

[budget]
daily_limit_usd = 5.0
"#;
        let config: AppConfig = toml::from_str(toml_input).expect("deserialize budget");
        assert_eq!(config.budget.daily_limit_usd, Some(5.0));

        let serialized = toml::to_string(&config).expect("serialize");
        assert!(
            serialized.contains("daily_limit_usd = 5.0"),
            "serialized must use snake_case canonical: {serialized}"
        );
    }

    /// camelCase alias still accepted on deserialization (back-compat).
    #[test]
    fn app_config_budget_camelcase_alias() {
        let toml_input = r#"
model = "test-model"

[budget]
dailyLimitUsd = 7.50
"#;
        let config: AppConfig =
            toml::from_str(toml_input).expect("deserialize budget via camelCase alias");
        assert_eq!(config.budget.daily_limit_usd, Some(7.50));
    }

    #[test]
    fn app_config_pricing_and_budget_defaults_when_missing() {
        let toml_input = r#"model = "test-model""#;
        let config: AppConfig = toml::from_str(toml_input).expect("deserialize");
        // Pricing defaults to the curated catalog
        assert!(
            config.pricing.contains_key("claude-sonnet-4-6"),
            "default pricing catalog must include claude-sonnet-4-6 \
             (the load-bearing key returned by default_model())"
        );
        assert!(
            config.pricing.contains_key("gpt-4o"),
            "default pricing catalog must include gpt-4o"
        );
        // Budget defaults to no daily_limit_usd
        assert_eq!(config.budget.daily_limit_usd, None);
        assert_eq!(config.budget, BudgetConfig::default());
    }

    /// Regression test for Epic 7 retro AI-7.3 (DF-S76-2): the default pricing
    /// catalog must NOT contain duplicate semantic entries for the same model
    /// family. Specifically, `claude-sonnet-4-6` (load-bearing) and
    /// `claude-sonnet-4-20250514` (dated-format alias, removed) must not coexist.
    #[test]
    fn app_config_default_pricing_catalog_has_no_sonnet4_duplicate() {
        let catalog = AppConfig::default_pricing_catalog();
        assert!(
            catalog.contains_key("claude-sonnet-4-6"),
            "canonical Sonnet-4 key claude-sonnet-4-6 missing from catalog"
        );
        assert!(
            !catalog.contains_key("claude-sonnet-4-20250514"),
            "dated-format Sonnet-4 alias claude-sonnet-4-20250514 must not be \
             present alongside the canonical key (DF-S76-2 / Epic 7 retro AI-7.3)"
        );
    }

    /// Regression test for AI-7.3 + Epic 8 future-proofing: the model returned by
    /// `default_model()` must have a matching entry in `default_pricing_catalog()`
    /// so an out-of-the-box config shows cost as a number, not `n/a`.
    #[test]
    fn app_config_default_model_has_pricing_entry() {
        let default_model = AppConfig::default_model();
        let catalog = AppConfig::default_pricing_catalog();
        assert!(
            catalog.contains_key(&default_model),
            "default_model() returns '{default_model}' but default_pricing_catalog() \
             has no entry for it — out-of-the-box config would show cost: n/a"
        );
    }

    #[test]
    fn app_config_provider_local_fields_roundtrip() {
        let toml = r#"
model = "test-model"

[provider.ollama]
provider_id = "ollama"
model_id = "llama3.3:70b"
api_key_env = ""
enabled = true
base_url = "http://192.168.1.50:11434"

[provider.local]
provider_id = "local"
model_id = "qwen2.5-coder"
api_key_env = ""
enabled = true
kind = "openai-compatible"
base_url = "http://localhost:8080/v1"
context_window = 32768
supports_tools = true
"#;
        let config: AppConfig = toml::from_str(toml).expect("deserialize");

        let ollama = config.provider.get("ollama").expect("ollama provider");
        assert_eq!(
            ollama.base_url.as_ref().map(|u| u.expose_url()),
            Some("http://192.168.1.50:11434")
        );
        assert_eq!(ollama.kind, None);
        assert_eq!(ollama.context_window, None);
        assert_eq!(ollama.supports_tools, None);

        let local = config.provider.get("local").expect("local provider");
        assert_eq!(local.kind.as_deref(), Some("openai-compatible"));
        assert_eq!(
            local.base_url.as_ref().map(|u| u.expose_url()),
            Some("http://localhost:8080/v1")
        );
        assert_eq!(local.context_window, Some(32_768));
        assert_eq!(local.supports_tools, Some(true));

        // Serialize back and assert key strings survive
        let serialized = toml::to_string(&config).expect("serialize");
        assert!(
            serialized.contains("base_url = \"http://192.168.1.50:11434\""),
            "serialized must contain ollama base_url"
        );
        assert!(
            serialized.contains("kind = \"openai-compatible\""),
            "serialized must contain local kind"
        );
        assert!(
            serialized.contains("context_window = 32768"),
            "serialized must contain local context_window"
        );
        assert!(
            serialized.contains("supports_tools = true"),
            "serialized must contain local supports_tools"
        );
    }

    #[test]
    fn provider_discover_models_roundtrip() {
        let toml = r#"
model = "test-model"

[provider.or]
provider_id = "openrouter"
model_id = "anthropic/claude-3.5-sonnet"
api_key_env = "OPENROUTER_API_KEY"
discover_models = true
model_filter = ["anthropic/*"]
cache_ttl_seconds = 1800
"#;
        let config: AppConfig = toml::from_str(toml).expect("deserialize");
        let or = config.provider.get("or").expect("openrouter provider");
        assert!(or.discover_models);
        assert_eq!(or.model_filter, vec!["anthropic/*"]);
        assert_eq!(or.cache_ttl_seconds, 1800);

        let serialized = toml::to_string(&config).expect("serialize");
        assert!(
            serialized.contains("discover_models = true"),
            "serialized must contain discover_models"
        );
        assert!(
            serialized.contains("cache_ttl_seconds = 1800"),
            "serialized must contain cache_ttl_seconds"
        );
        assert!(
            serialized.contains(r#"model_filter = ["anthropic/*"]"#),
            "serialized must contain model_filter: {serialized}"
        );
    }

    #[test]
    fn provider_discover_models_defaults() {
        let toml = r#"
model = "test-model"

[provider.an]
provider_id = "anthropic"
model_id = "claude-sonnet-4-6"
api_key_env = "ANTHROPIC_API_KEY"
"#;
        let config: AppConfig = toml::from_str(toml).expect("deserialize");
        let an = config.provider.get("an").expect("anthropic provider");
        assert!(!an.discover_models);
        assert_eq!(an.model_filter, vec!["*"]);
        assert_eq!(an.cache_ttl_seconds, 3600);
    }

    #[test]
    fn app_config_active_profile_default() {
        let toml = "model = \"test-model\"\n";
        let config: AppConfig = toml::from_str(toml).expect("deserialize");
        assert_eq!(config.active_profile, "coding");
    }

    #[test]
    fn app_config_active_profile_override() {
        let toml = r#"
model = "test-model"
active_profile = "personal-assistant"
"#;
        let config: AppConfig = toml::from_str(toml).expect("deserialize");
        assert_eq!(config.active_profile, "personal-assistant");
    }

    #[test]
    fn app_config_active_profile_camelcase_alias() {
        let json = r#"{"model":"test","activeProfile":"base"}"#;
        let config: AppConfig = serde_json::from_str(json).expect("deserialize");
        assert_eq!(config.active_profile, "base");
    }

    #[test]
    fn plan_config_defaults_to_concurrent_tasks_max_4() {
        let toml = r#"
model = "test-model"
"#;
        let config: AppConfig = toml::from_str(toml).expect("deserialize");
        assert_eq!(config.plan.concurrent_tasks_max, 4);
    }

    #[test]
    fn plan_config_override_concurrent_tasks_max() {
        let toml = r#"
model = "test-model"
[plan]
concurrent_tasks_max = 8
"#;
        let config: AppConfig = toml::from_str(toml).expect("deserialize");
        assert_eq!(config.plan.concurrent_tasks_max, 8);
    }

    #[test]
    fn subagents_config_defaults_to_ask() {
        let config = AppConfig::default();
        assert_eq!(config.subagents.auto_approve, AutoApprovePolicy::Ask);
    }

    #[test]
    fn subagents_config_toml_roundtrip() {
        let toml = r#"
model = "test-model"
[subagents]
auto_approve = "deny"
"#;
        let config: AppConfig = toml::from_str(toml).expect("deserialize");
        assert_eq!(config.subagents.auto_approve, AutoApprovePolicy::Deny);

        let serialized = toml::to_string(&config).expect("serialize");
        assert!(
            serialized.contains("auto_approve = \"deny\""),
            "serialized TOML must contain auto_approve = deny"
        );
    }

    #[test]
    fn story22_4_effort_dialect_is_an_explicit_enum_and_its_message_names_no_value() {
        let entry = |dialect: &str| {
            format!(
                "[provider.gw]\nprovider_id = \"gw\"\nmodel_id = \"m\"\napi_key_env = \"\"\n\
                 kind = \"openai-compatible\"\nbase_url = \"http://127.0.0.1:1/v1\"\n{dialect}"
            )
        };
        let parse = |dialect: &str| toml::from_str::<AppConfig>(&entry(dialect));
        let none = parse("").unwrap();
        assert_eq!(
            none.provider["gw"].effort_dialect, None,
            "absent keeps today's endpoint"
        );
        for (word, expected) in [
            ("openai", EffortDialect::OpenAi),
            ("deepseek", EffortDialect::DeepSeek),
            ("zai", EffortDialect::Zai),
            ("dashscope", EffortDialect::DashScope),
            ("moonshot", EffortDialect::Moonshot),
        ] {
            let parsed = parse(&format!("effort_dialect = \"{word}\"")).unwrap();
            assert_eq!(parsed.provider["gw"].effort_dialect, Some(expected));
        }
        // Our own message lists the valid words; it does not repeat the given one (the
        // TOML parser's source excerpt is the file's own line, not ours).
        let error = parse("effort_dialect = \"nonsense\"").unwrap_err();
        assert!(error.message().contains(EffortDialect::VALUES), "{error}");
        assert!(!error.message().contains("nonsense"), "{error}");
    }
}
