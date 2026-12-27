use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Core type definitions for Clausura
// ---------------------------------------------------------------------------

/// Chat message role
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// A chat message
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Message {
    pub role: Role,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    /// Opaque provider-specific reasoning blocks (e.g. OpenRouter `reasoning_details`
    /// or Anthropic `thinking` / `redacted_thinking` blocks) echoed back verbatim
    /// across multi-turn tool loops.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_details: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
}

impl Message {
    pub fn new(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            reasoning_content: None,
            reasoning_details: None,
            tool_call_id: None,
            tool_calls: None,
        }
    }

    pub fn with_tool_call(role: Role, content: impl Into<String>, tool_call_id: String) -> Self {
        Self {
            role,
            content: content.into(),
            reasoning_content: None,
            reasoning_details: None,
            tool_call_id: Some(tool_call_id),
            tool_calls: None,
        }
    }
}

/// Provider-agnostic finish reason
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum FinishReason {
    Stop,
    Length,
    ToolCalls,
    ContentFilter,
    Other(String),
}

/// A tool call from the LLM
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
    /// Optional provider-specific metadata on a tool call (e.g. Google Gemini
    /// OpenAI-compatible `extra_content.google.thought_signature`) echoed back
    /// verbatim on subsequent turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_content: Option<serde_json::Value>,
}

impl ToolCall {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: serde_json::Value,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            arguments,
            extra_content: None,
        }
    }
}

/// Result of executing a tool
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ToolResult {
    pub call_id: String,
    pub output: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Tool definition for LLM tool calling
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

/// Chat response from a provider
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ChatResponse {
    pub message: Message,
    pub usage: Usage,
    pub finish_reason: FinishReason,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
}

/// Token usage
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
}

impl Usage {
    pub(crate) fn accumulate(&mut self, usage: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(usage.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(usage.output_tokens);
        self.total_tokens = self.total_tokens.saturating_add(usage.total_tokens);
    }
}

/// Finding severity
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, PartialOrd)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Severity {
    Hint,
    Info,
    Warning,
    Error,
}

/// Code location
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Location {
    pub file: String,
    pub line_start: u32,
    pub line_end: u32,
    #[serde(default = "default_location_column")]
    pub column_start: u32,
    #[serde(default = "default_location_column")]
    pub column_end: u32,
}

fn default_location_column() -> u32 {
    1
}

/// Structured finding from agent output
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Finding {
    pub id: uuid::Uuid,
    pub rule_id: String,
    pub severity: Severity,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<Location>,
    /// Best-effort supporting evidence; not gate-critical. Several models
    /// omit it, so it defaults to empty instead of failing schema validation.
    #[serde(default)]
    pub evidence: String,
    /// Optional exact replacement lines for `location.line_start..=line_end`
    /// (validated against workspace source lines before SARIF / PR review emission).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
}

/// Gate action for rule violations
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum GateAction {
    Fail,
    Warn,
    Ignore,
}

/// A gating rule for deterministic pass/fail
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct GateRule {
    pub rule_id: String,
    pub description: String,
    pub min_severity: Severity,
    pub max_findings: u32,
    pub action: GateAction,
    /// Optional include path globs (empty = match all files).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    /// Optional exclude path globs (e.g. `tests/**`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_paths: Vec<String>,
}

/// Rule evaluation violation
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct RuleViolation {
    pub rule_id: String,
    pub description: String,
    pub actual_count: u32,
    pub max_allowed: u32,
    pub action: GateAction,
}

/// Result from rule engine evaluation
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct GateResult {
    pub exit_code: u32,
    pub violations: Vec<RuleViolation>,
    /// Distinct `rule_id`s of Warning/Error findings that did not match any
    /// configured gating rule (surfaced as a warning to catch typos).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ungated_high_severity_rules: Vec<String>,
}

/// Ambiguity policy
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AmbiguityPolicy {
    FailClosed,
    ProceedWithCaution,
}

/// Policy for handling incomplete agent runs (context truncated or the
/// iteration limit exhausted without a clean `Stop`).
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum OnIncompletePolicy {
    /// Fail closed: treat the run as an error (exit code 2).
    #[default]
    Fail,
    /// Continue with the partial result (warning + SARIF annotation).
    Pass,
}

/// Machine-readable reason an agent run ended without a clean `Stop`.
/// Each break path in the agent loop maps to exactly one variant, so CI can
/// distinguish "audit infrastructure failure" (retry smaller / investigate)
/// from genuine review results.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum IncompleteReason {
    /// The conversation could not be truncated further under `token_budget`.
    ContextLimit,
    /// `max_iterations` was exhausted without a final answer.
    IterationLimit,
    /// The cumulative `max_total_tokens` cap was reached.
    TokenCap,
    /// Another call could not fit, or a reply exceeded the USD budget.
    CostCap,
    /// A possibly billed request could not be priced reliably.
    CostUnknown,
    /// The model stopped at its own output length limit.
    Length,
    /// The provider's content filter ended the run.
    ContentFilter,
    /// The task wall-clock timeout fired.
    Timeout,
    /// The final answer was not parseable findings JSON.
    MalformedJson,
    /// One or more shards did not complete their review.
    ShardIncomplete,
    /// Any other abnormal finish reason.
    Other,
}

impl IncompleteReason {
    /// Stable machine-readable code (matches the serde snake_case form).
    pub fn as_str(&self) -> &'static str {
        match self {
            IncompleteReason::ContextLimit => "context_limit",
            IncompleteReason::IterationLimit => "iteration_limit",
            IncompleteReason::TokenCap => "token_cap",
            IncompleteReason::CostCap => "cost_cap",
            IncompleteReason::CostUnknown => "cost_unknown",
            IncompleteReason::Length => "length",
            IncompleteReason::ContentFilter => "content_filter",
            IncompleteReason::Timeout => "timeout",
            IncompleteReason::MalformedJson => "malformed_json",
            IncompleteReason::ShardIncomplete => "shard_incomplete",
            IncompleteReason::Other => "other",
        }
    }
}

/// Outcome status of a run, independent of gating results. `Incomplete` means
/// the agent loop ended without a clean stop (see `IncompleteReason`);
/// `Error` means execution itself failed (provider init, timeout, ...).
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RunStatus {
    Complete,
    #[default]
    Incomplete,
    Error,
}

/// Supported LLM vendor API types.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum VendorType {
    /// OpenAI-compatible API (OpenAI, DeepSeek, Groq, Ollama, vLLM, etc.)
    #[serde(alias = "openai_compatible", alias = "openai")]
    #[default]
    OpenAiCompatible,
    /// Anthropic Messages API (Claude)
    #[serde(alias = "anthropic_compatible", alias = "anthropic", alias = "claude")]
    AnthropicCompatible,
    /// User-defined enterprise LLM with custom auth
    Custom,
}

/// Vendor-specific configuration.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct VendorConfig {
    /// Vendor API type
    #[serde(rename = "type", default)]
    pub vendor_type: VendorType,
    /// Base URL override (for Anthropic, defaults to https://api.anthropic.com)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Auth header name (for Custom, defaults to "Authorization")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_header: Option<String>,
    /// Environment variable name for the API key (defaults to CLAUSURA_API_KEY)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
}

impl Default for VendorConfig {
    fn default() -> Self {
        VendorConfig {
            vendor_type: VendorType::OpenAiCompatible,
            base_url: None,
            auth_header: None,
            api_key_env: None,
        }
    }
}

/// Canonical Chat Completions endpoints. Use the same names for the CLI
/// presets and for matching the effective URL against the offline price list.
pub(crate) const OPENAI_ENDPOINTS: &[(&str, &str)] = &[
    ("openai", "https://api.openai.com/v1"),
    ("deepseek", "https://api.deepseek.com/v1"),
    ("groq", "https://api.groq.com/openai/v1"),
    ("openrouter", "https://openrouter.ai/api/v1"),
    ("mistral", "https://api.mistral.ai/v1"),
    ("xai", "https://api.x.ai/v1"),
    ("moonshotai", "https://api.moonshot.ai/v1"),
    ("zai", "https://api.z.ai/api/paas/v4"),
    (
        "google",
        "https://generativelanguage.googleapis.com/v1beta/openai",
    ),
];

impl VendorConfig {
    /// Create a VendorConfig from a vendor name string (e.g., "openai", "anthropic", "ollama").
    /// This is used by the config loader to convert YAML/CLI string values into VendorConfig.
    pub fn from_name(name: &str) -> Self {
        match name.to_lowercase().as_str() {
            "" => VendorConfig::default(),
            "openai" | "openai_compatible" => VendorConfig::openai(),
            "ollama" => VendorConfig::ollama(),
            "anthropic" | "claude" | "anthropic_compatible" => VendorConfig::anthropic(),
            other => {
                let canonical = match other {
                    "gemini" => "google",
                    s => s,
                };
                VendorConfig {
                    vendor_type: VendorType::OpenAiCompatible,
                    base_url: Some(
                        OPENAI_ENDPOINTS
                            .iter()
                            .find(|(id, _)| *id == canonical)
                            .map(|(_, url)| (*url).to_owned())
                            .unwrap_or_else(|| format!("https://api.{}.com/v1", canonical)),
                    ),
                    ..Default::default()
                }
            }
        }
    }

    /// Create an OpenAI-compatible vendor config.
    pub fn openai() -> Self {
        VendorConfig {
            vendor_type: VendorType::OpenAiCompatible,
            base_url: Some("https://api.openai.com/v1".into()),
            ..Default::default()
        }
    }

    /// Create an Anthropic-compatible vendor config.
    pub fn anthropic() -> Self {
        VendorConfig {
            vendor_type: VendorType::AnthropicCompatible,
            base_url: Some("https://api.anthropic.com".into()),
            auth_header: Some("x-api-key".into()),
            ..Default::default()
        }
    }

    /// Create an Ollama vendor config (OpenAI-compatible).
    pub fn ollama() -> Self {
        VendorConfig {
            vendor_type: VendorType::OpenAiCompatible,
            base_url: Some("http://localhost:11434/v1".into()),
            ..Default::default()
        }
    }

    /// Get the effective base URL.
    pub fn effective_base_url(&self) -> &str {
        self.base_url.as_deref().unwrap_or(match self.vendor_type {
            VendorType::OpenAiCompatible => "https://api.openai.com/v1",
            VendorType::AnthropicCompatible => "https://api.anthropic.com",
            VendorType::Custom => "",
        })
    }

    /// Get the effective auth header name.
    pub fn auth_header_name(&self) -> &str {
        self.auth_header
            .as_deref()
            .unwrap_or(match self.vendor_type {
                VendorType::AnthropicCompatible => "x-api-key",
                _ => "Authorization",
            })
    }
}

/// A helper for deserializing VendorConfig from either a string or an object.
/// String form: "openai", "ollama", "anthropic" → maps to the corresponding VendorConfig preset.
/// Object form: { type: "openai_compatible", base_url: "...", auth_header: "..." }
impl<'de> Deserialize<'de> for VendorConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de;

        struct VendorConfigVisitor;

        impl<'de> de::Visitor<'de> for VendorConfigVisitor {
            type Value = VendorConfig;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a vendor name string or a vendor config object")
            }

            // Handle string form: "openai", "ollama", "anthropic" — delegates to from_name
            fn visit_str<E>(self, value: &str) -> Result<VendorConfig, E>
            where
                E: de::Error,
            {
                Ok(VendorConfig::from_name(value))
            }

            // Handle map form: { type: "...", base_url: "...", ... }
            fn visit_map<M>(self, map: M) -> Result<VendorConfig, M::Error>
            where
                M: de::MapAccess<'de>,
            {
                #[derive(Deserialize)]
                struct VendorConfigRaw {
                    #[serde(rename = "type", default)]
                    vendor_type: VendorType,
                    #[serde(default)]
                    base_url: Option<String>,
                    #[serde(default)]
                    auth_header: Option<String>,
                    #[serde(default)]
                    api_key_env: Option<String>,
                }

                let raw = VendorConfigRaw::deserialize(de::value::MapAccessDeserializer::new(map))?;
                Ok(VendorConfig {
                    vendor_type: raw.vendor_type,
                    base_url: raw.base_url,
                    auth_header: raw.auth_header,
                    api_key_env: raw.api_key_env,
                })
            }
        }

        deserializer.deserialize_any(VendorConfigVisitor)
    }
}

/// What to do when a shard's agent run ends incomplete.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ShardIncompletePolicy {
    /// Bisect the shard and retry the halves (bounded by `max_splits`).
    #[default]
    Bisect,
    /// Fail the whole run immediately (strict compliance mode).
    Fail,
    /// Keep the shard's partial findings and continue, marking the run
    /// incomplete in the summary/SARIF.
    Pass,
}

/// Per-shard budget overrides applied on top of the task's own limits.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct ShardBudget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_budget: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_total_tokens: Option<u64>,
    /// USD cap for this shard, including retries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_iterations: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

/// Activation policy for sharded PR review.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ShardingMode {
    /// Always run the sharded path (default when `sharding:` is configured).
    #[default]
    Always,
    /// Run single-task fast inline review when net diff fits under the auto
    /// threshold, and automatically promote to sharded review above it.
    Auto,
    /// Explicitly disable sharding (including implicit `--base` auto-sharding).
    Off,
}

/// Configuration for deterministic 1-hop unchanged-caller blast-radius lookup.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct BlastRadiusConfig {
    /// Enable 1-hop reverse lookup of modified symbols across unchanged files.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Max modified symbols to look up per shard. Default 12.
    #[serde(default = "default_max_symbols_per_shard")]
    pub max_symbols_per_shard: usize,
    /// Max unchanged call-site snippets attached per modified symbol. Default 5.
    #[serde(default = "default_max_callers_per_symbol")]
    pub max_callers_per_symbol: usize,
}

impl Default for BlastRadiusConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_symbols_per_shard: default_max_symbols_per_shard(),
            max_callers_per_symbol: default_max_callers_per_symbol(),
        }
    }
}

/// Configuration for Pass-1 concurrent objective contract-delta extraction
/// across multi-shard PR audits.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ContractSummaryConfig {
    /// Enable Pass-1 objective contract-delta extraction when `shards.len() >= 2`.
    /// Default true; fail-open on provider/parse errors.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional lighter/faster model override for Pass-1 extraction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Per-call timeout in seconds for Pass-1 extraction. Default 60.
    #[serde(default = "default_contract_summary_timeout_secs")]
    pub timeout_secs: u64,
}

impl Default for ContractSummaryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            model: None,
            timeout_secs: default_contract_summary_timeout_secs(),
        }
    }
}

/// Sharding configuration. Presence of this section switches `clausura run`
/// to the sharded audit path (or adaptive auto-sharding when `mode: auto`):
/// per-file diffs are filtered, grouped by directory/affinity into bounded
/// shards, enriched with PR intent, topology tree, 1-hop blast radius, and
/// optional Pass-1 contract deltas, then reviewed and aggregated through the
/// deterministic gating rules.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ShardingConfig {
    /// Activation mode: `always` (default when configured), `auto`, or `off`.
    #[serde(default)]
    pub mode: ShardingMode,
    /// Base ref to diff against; resolved via `git merge-base`.
    pub base: String,
    /// Optional path filters (as passed to `git diff -- <path>...`).
    #[serde(default)]
    pub paths: Vec<String>,
    /// Byte threshold above which `mode: auto` promotes to sharded review. Default 40 KiB.
    #[serde(default = "default_auto_threshold_bytes")]
    pub auto_threshold_bytes: usize,
    /// File-count threshold above which `mode: auto` promotes to sharded review. Default 6.
    #[serde(default = "default_auto_threshold_files")]
    pub auto_threshold_files: usize,
    /// Byte budget per shard's combined diffs. Default 128 KiB.
    #[serde(default = "default_max_diff_bytes")]
    pub max_diff_bytes: usize,
    /// File-count cap per shard. Default 8.
    #[serde(default = "default_max_files_per_shard")]
    pub max_files_per_shard: usize,
    /// Bisect depth per shard on incomplete retries. Default 3.
    #[serde(default = "default_max_splits")]
    pub max_splits: u32,
    /// Context lines per hunk in per-file diffs (`--unified`). Default 20.
    #[serde(default = "default_shard_context_lines")]
    pub context_lines: u32,
    /// Budget overrides applied to each shard's agent run.
    #[serde(default)]
    pub per_shard: ShardBudget,
    /// Additional run-wide ceiling for sharded reviews.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_total_cost_usd: Option<f64>,
    /// Policy when a shard ends incomplete. Default `bisect`.
    #[serde(default)]
    pub on_shard_incomplete: ShardIncompletePolicy,
    /// Extra risk-scanner patterns: tag → regex (matched on added lines).
    #[serde(default)]
    pub risk_patterns: std::collections::BTreeMap<String, String>,
    /// Max shards executed concurrently. Default 1 (serial).
    #[serde(default = "default_shard_concurrency")]
    pub concurrency: usize,
    /// Skip common lockfiles, minified bundles, snapshots, and binary diffs. Default true.
    #[serde(default = "default_true")]
    pub ignore_lockfiles: bool,
    /// Additional workspace-relative path globs excluded from shard planning.
    #[serde(default)]
    pub exclude_paths: Vec<String>,
    /// Include PR title/body/commits + annotated directory tree in shard briefing. Default true.
    #[serde(default = "default_true")]
    pub pr_context: bool,
    /// Deterministic 1-hop unchanged-caller impact lookup.
    #[serde(default)]
    pub blast_radius: BlastRadiusConfig,
    /// Pass-1 concurrent objective contract-delta extraction across multi-shard PRs.
    #[serde(default)]
    pub contract_summary: ContractSummaryConfig,
    /// Optional content-addressed shard cache directory for incremental re-reviews.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_dir: Option<std::path::PathBuf>,
}

impl Default for ShardingConfig {
    fn default() -> Self {
        Self {
            mode: ShardingMode::Always,
            base: String::new(),
            paths: Vec::new(),
            auto_threshold_bytes: default_auto_threshold_bytes(),
            auto_threshold_files: default_auto_threshold_files(),
            max_diff_bytes: default_max_diff_bytes(),
            max_files_per_shard: default_max_files_per_shard(),
            max_splits: default_max_splits(),
            context_lines: default_shard_context_lines(),
            per_shard: ShardBudget::default(),
            max_total_cost_usd: None,
            on_shard_incomplete: ShardIncompletePolicy::Bisect,
            risk_patterns: std::collections::BTreeMap::new(),
            concurrency: default_shard_concurrency(),
            ignore_lockfiles: true,
            exclude_paths: Vec::new(),
            pr_context: true,
            blast_radius: BlastRadiusConfig::default(),
            contract_summary: ContractSummaryConfig::default(),
            cache_dir: None,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_auto_threshold_bytes() -> usize {
    40 * 1024
}

fn default_auto_threshold_files() -> usize {
    6
}

fn default_max_symbols_per_shard() -> usize {
    12
}

fn default_max_callers_per_symbol() -> usize {
    5
}

fn default_contract_summary_timeout_secs() -> u64 {
    60
}

fn default_shard_concurrency() -> usize {
    1
}

fn default_max_diff_bytes() -> usize {
    128 * 1024
}

fn default_max_files_per_shard() -> usize {
    8
}

fn default_max_splits() -> u32 {
    3
}

fn default_shard_context_lines() -> u32 {
    20
}

/// Backend used for optional pre-gating findings verification.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum VerifyProvider {
    /// TypeSafe Jev System One decision model (default, backward compatible).
    #[default]
    Jev,
    /// LLM-as-a-Judge verifier that inspects surrounding source code lines.
    Llm,
}

/// Findings verification via a System One decision model (e.g. TypeSafe Jev)
/// or an LLM-as-a-Judge verifier inspecting surrounding source code.
///
/// When enabled, every finding is scored and findings whose probability of
/// being genuine falls below `threshold` are excluded from gating.
/// Verification is fail-open: call failures keep the finding, and a missing
/// API key disables verification with a warning instead of failing the run.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct VerifyConfig {
    /// Master switch. Default false.
    #[serde(default)]
    pub enabled: bool,
    /// Verification backend (`jev` or `llm`). Default `jev`.
    #[serde(default)]
    pub provider: VerifyProvider,
    /// Keep-threshold on P(finding is genuine), in [0, 1]. Default 0.5.
    #[serde(default = "default_verify_threshold")]
    pub threshold: f64,
    /// Decision or judge model id. Default `jev-latest` (for `provider: llm`,
    /// omit or leave default to reuse the main task's provider/model).
    #[serde(default = "default_verify_model")]
    pub model: String,
    /// Optional vendor override when `provider: llm` uses a separate judge model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<VendorConfig>,
    /// API base URL for `jev`; `/v1/systemone` is appended to it.
    #[serde(default = "default_verify_base_url")]
    pub base_url: String,
    /// Env var holding the verifier API key. Default `TYPESAFE_API_KEY` for `jev`.
    #[serde(default = "default_verify_api_key_env")]
    pub api_key_env: String,
    /// Per-request timeout in seconds. Default 30.
    #[serde(default = "default_verify_timeout_secs")]
    pub timeout_secs: u64,
    /// Max findings verified per run (cost guard); the rest pass through
    /// unverified. Default 100.
    #[serde(default = "default_verify_max_findings")]
    pub max_findings: usize,
    /// Lines of source code context before and after `finding.location` passed
    /// to `provider: llm`. Default 15.
    #[serde(default = "default_verify_context_lines")]
    pub context_lines: usize,
}

impl Default for VerifyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: VerifyProvider::default(),
            threshold: default_verify_threshold(),
            model: default_verify_model(),
            vendor: None,
            base_url: default_verify_base_url(),
            api_key_env: default_verify_api_key_env(),
            timeout_secs: default_verify_timeout_secs(),
            max_findings: default_verify_max_findings(),
            context_lines: default_verify_context_lines(),
        }
    }
}

fn default_verify_context_lines() -> usize {
    15
}

fn default_verify_threshold() -> f64 {
    0.5
}

fn default_verify_model() -> String {
    "jev-latest".into()
}

fn default_verify_base_url() -> String {
    "https://api.typesafe.ai".into()
}

fn default_verify_api_key_env() -> String {
    "TYPESAFE_API_KEY".into()
}

fn default_verify_timeout_secs() -> u64 {
    30
}

fn default_verify_max_findings() -> usize {
    100
}

/// A finding excluded from gating by verification (audit trail).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct FilteredFinding {
    pub finding_id: uuid::Uuid,
    pub rule_id: String,
    pub probability: f64,
    pub message: String,
}

/// Outcome of findings verification. `None` on the report when verification
/// was disabled or skipped (e.g. missing decision-model API key).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct VerificationSummary {
    pub model: String,
    pub threshold: f64,
    /// Findings that scored >= threshold and were gated.
    pub verified: usize,
    /// Findings below threshold — excluded from gating.
    pub filtered: usize,
    /// Findings kept because their verification call failed (fail-open).
    pub failed: usize,
    /// Findings kept unverified (over the `max_findings` cap).
    pub skipped: usize,
    /// Audit trail for the filtered findings.
    pub filtered_findings: Vec<FilteredFinding>,
}

/// Flat USD prices per million tokens, keyed by the exact configured model ID.
/// Use upper bounds for deployments with tiered pricing or cache write premiums.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ModelPrice {
    pub input_per_million: f64,
    pub output_per_million: f64,
}

/// Task contract — defines what a task does, how it runs, and gating rules
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TaskContract {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub model: String,
    #[serde(default)]
    pub vendor: VendorConfig,
    pub prompt_template: String,
    #[serde(default)]
    pub tool_allowlist: Vec<String>,
    /// Context-window budget: drives truncation of the conversation.
    pub token_budget: u64,
    /// One USD budget shared by the entire invocation, even if auto-sharded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_usd: Option<f64>,
    /// Exact model IDs mapped to the rates for this deployment.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub pricing: std::collections::BTreeMap<String, ModelPrice>,
    /// Optional cap on cumulative tokens billed across all LLM calls in one
    /// run. When reached, the agent loop stops and the run is marked
    /// incomplete. `None` means no cap.
    #[serde(default)]
    pub max_total_tokens: Option<u64>,
    /// Optional per-response output token limit forwarded to the provider.
    /// For Anthropic, overrides the default 16384 `max_tokens`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    /// Optional sampling temperature (0.0..=2.0). Unset uses the provider
    /// default. Set to `0.0` for more deterministic CI runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// Enable Anthropic prompt caching (`cache_control: {"type": "ephemeral"}`)
    /// on system prompt and tool definitions. Default true.
    #[serde(default = "default_prompt_caching")]
    pub prompt_caching: bool,
    /// When true, the agent loop summarizes messages dropped by context
    /// truncation with an LLM call and injects the summary at the truncation
    /// boundary instead of a bare "context trimmed" hint. Default false.
    #[serde(default)]
    pub auto_compact: bool,
    /// Per-run cap on auto-compaction LLM calls. Guards against compaction
    /// loops on long-running tasks. Default 3; 0 disables compaction even
    /// when `auto_compact` is true.
    #[serde(default = "default_max_compactions")]
    pub max_compactions: u32,
    /// When true, findings the agent emits during the run are appended to a
    /// JSON-lines ledger on disk (`{workspace}/.clausura/archives/`). Before
    /// returning, the final findings are merged with the ledger so findings
    /// from earlier iterations survive context truncation/compaction. Default
    /// true; costs no LLM calls and is deterministic.
    #[serde(default = "default_findings_ledger")]
    pub findings_ledger: bool,
    /// Resolved review skills for progressive disclosure. Only a catalog
    /// (name + description) is inlined in the system prompt; full bodies are
    /// served on demand by the `read_skill` tool.
    #[serde(default)]
    pub skills: Vec<crate::skills::Skill>,
    pub timeout_secs: u64,
    #[serde(default = "default_shell_timeout_secs")]
    pub shell_timeout_secs: u64,
    #[serde(default)]
    pub shell_env_passthrough: Vec<String>,
    #[serde(default = "default_ambiguity_policy")]
    pub ambiguity_policy: AmbiguityPolicy,
    #[serde(default)]
    pub gating_rules: Vec<GateRule>,
    #[serde(default = "default_max_iterations")]
    pub max_iterations: u32,
    #[serde(default)]
    pub on_incomplete: OnIncompletePolicy,
    /// External MCP servers whose tools should be available to the agent.
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    /// Preflight checks — MCP tool calls that run before the agent loop.
    /// Their output is parsed into deterministic Findings and merged with
    /// the agent's findings for gating.
    #[serde(default)]
    pub preflight: Vec<PreflightCheck>,
    /// Sharding configuration. `Some` switches `clausura run` to the
    /// sharded audit path (per-file diffs grouped into bounded shards).
    #[serde(default)]
    pub sharding: Option<ShardingConfig>,
    /// Findings verification via a System One decision model. Default
    /// disabled.
    #[serde(default)]
    pub verify: VerifyConfig,
}

fn default_max_iterations() -> u32 {
    10
}

fn default_max_compactions() -> u32 {
    3
}

fn default_findings_ledger() -> bool {
    true
}

fn default_prompt_caching() -> bool {
    true
}

fn default_shell_timeout_secs() -> u64 {
    120
}

fn default_ambiguity_policy() -> AmbiguityPolicy {
    AmbiguityPolicy::FailClosed
}

/// Snapshot metadata for checkpoints
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SnapshotMeta {
    pub thread_id: String,
    pub checkpoint_id: uuid::Uuid,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub version: u32,
    pub truncated: bool,
}

/// A complete snapshot state
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub id: uuid::Uuid,
    pub messages: Vec<Message>,
    pub meta: SnapshotMeta,
}

/// Execution report — final output of a task run
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ExecutionReport {
    pub task_id: String,
    pub exit_code: u32,
    pub findings: Vec<Finding>,
    pub token_usage: Usage,
    /// Sum of priced responses in this invocation. Omitted without a budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<uuid::Uuid>,
    #[serde(default)]
    pub errors: Vec<String>,
    #[serde(default)]
    pub violations: Vec<RuleViolation>,
    /// Outcome status independent of gating: `complete`, `incomplete`
    /// (agent loop ended without a clean stop), or `error`.
    #[serde(default)]
    pub status: RunStatus,
    /// Machine-readable cause when `status` is not `complete`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete_reason: Option<IncompleteReason>,
    /// Findings-verification summary; `None` when verification was disabled
    /// or skipped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<VerificationSummary>,
}

/// Context about the CI environment
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct CiContext {
    pub repo: Option<String>,
    pub pr_number: Option<String>,
    pub commit_sha: Option<String>,
    pub branch: Option<String>,
}

/// Error types for provider operations
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("USD budget cannot accommodate this request")]
    CostCap,
    #[error("cannot establish the cost of the provider response")]
    CostUnknown,
    #[error("Authentication failed: {0}")]
    AuthError(String),
    #[error("Rate limited: {0}")]
    RateLimited(String),
    #[error("Server error: {0}")]
    ServerError(String),
    #[error("Bad request: {0}")]
    BadRequest(String),
    #[error("Timeout: {0}")]
    Timeout(String),
    #[error("Network error: {0}")]
    NetworkError(#[from] reqwest::Error),
    #[error("JSON error: {0}")]
    JsonError(#[from] serde_json::Error),
    #[error("Agent response did not match the expected findings schema: {0}")]
    MalformedFindings(String),
}

/// Error types for tool operations
#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("Tool not found: {0}")]
    NotFound(String),
    #[error("Execution failed: {0}")]
    ExecutionFailed(String),
    #[error("Sandbox violation: {0}")]
    SandboxViolation(String),
    #[error("Timeout")]
    Timeout,
}

/// Error types for config operations
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("File not found: {0}")]
    FileNotFound(String),
    #[error("Parse error: {0}")]
    ParseError(String),
    #[error("Validation error: {0}")]
    ValidationError(String),
}

/// Configuration for a single MCP (Model Context Protocol) server.
///
/// Supports either a local stdio process (`command` + `args` + `env`) or a
/// remote Streamable HTTP / SSE server (`url` + `headers`).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct McpServerConfig {
    /// Unique name for this server (used as tool prefix).
    pub name: String,
    /// Command to spawn a local stdio MCP server process.
    #[serde(default)]
    pub command: String,
    /// Arguments passed to the command.
    #[serde(default)]
    pub args: Vec<String>,
    /// Environment variables injected into the server process.
    #[serde(default)]
    pub env: std::collections::HashMap<String, String>,
    /// Optional remote Streamable HTTP / SSE MCP endpoint URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Optional HTTP headers sent with remote MCP requests (supports `${ENV_VAR}` expansion).
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub headers: std::collections::HashMap<String, String>,
    /// When true, failing to connect or discover tools on this server aborts
    /// the run (exit code 2) instead of logging a warning and continuing.
    #[serde(default)]
    pub required: bool,
}

/// A preflight check — an MCP tool call that runs *before* the agent loop.
///
/// The tool's JSON output is parsed into `Finding` objects and passed
/// through the gating rule engine alongside agent-produced findings.
/// A summary is also injected into the agent's context.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct PreflightCheck {
    /// Name of the MCP server (must match an entry in `mcp_servers`).
    pub mcp_server: String,
    /// Tool name to call on that server.
    pub tool: String,
    /// Arguments to pass to the tool.
    #[serde(default)]
    pub args: serde_json::Value,
    /// Prefix for the auto-generated `rule_id` on each Finding.
    #[serde(default = "default_preflight_rule_prefix")]
    pub rule_id_prefix: String,
    /// JSON field name for severity in each result item.
    #[serde(default = "default_preflight_severity_field")]
    pub severity_field: String,
    /// JSON field name for message text.
    #[serde(default = "default_preflight_message_field")]
    pub message_field: String,
    /// JSON field name for file path.
    #[serde(default = "default_preflight_file_field")]
    pub file_field: String,
    /// JSON field name for line number.
    #[serde(default = "default_preflight_line_field")]
    pub line_field: String,
    /// JSON field name for column number.
    #[serde(default = "default_preflight_column_field")]
    pub column_field: String,
    /// Default severity string when the source item lacks one.
    #[serde(default = "default_preflight_default_severity")]
    pub default_severity: String,
}

fn default_preflight_rule_prefix() -> String {
    "preflight-".into()
}
fn default_preflight_severity_field() -> String {
    "severity".into()
}
fn default_preflight_message_field() -> String {
    "message".into()
}
fn default_preflight_file_field() -> String {
    "file".into()
}
fn default_preflight_line_field() -> String {
    "line".into()
}
fn default_preflight_column_field() -> String {
    "column".into()
}
fn default_preflight_default_severity() -> String {
    "warning".into()
}

impl Default for PreflightCheck {
    fn default() -> Self {
        Self {
            mcp_server: String::new(),
            tool: String::new(),
            args: serde_json::json!({}),
            rule_id_prefix: default_preflight_rule_prefix(),
            severity_field: default_preflight_severity_field(),
            message_field: default_preflight_message_field(),
            file_field: default_preflight_file_field(),
            line_field: default_preflight_line_field(),
            column_field: default_preflight_column_field(),
            default_severity: default_preflight_default_severity(),
        }
    }
}

/// Error types for checkpoint operations
#[derive(Debug, thiserror::Error)]
pub enum CheckpointError {
    #[error("Database error: {0}")]
    DbError(String),
    #[error("Serialization error: {0}")]
    SerializationError(String),
    #[error("Not found: {0}")]
    NotFound(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_message_round_trip() {
        let msg = Message {
            role: Role::User,
            content: "Hello".to_string(),
            reasoning_content: None,
            reasoning_details: None,
            tool_call_id: None,
            tool_calls: None,
        };
        let json = serde_json::to_string(&msg).unwrap();
        let deserialized: Message = serde_json::from_str(&json).unwrap();
        assert_eq!(msg, deserialized);
    }

    #[test]
    fn test_vendor_from_name_gemini_aliases_google_endpoint() {
        let gemini = VendorConfig::from_name("gemini");
        let google = VendorConfig::from_name("google");
        assert_eq!(gemini, google);
        assert_eq!(
            gemini.effective_base_url(),
            "https://generativelanguage.googleapis.com/v1beta/openai"
        );
    }

    #[test]
    fn test_message_new_sets_tool_call_id_none() {
        let msg = Message::new(Role::System, "prompt");
        assert_eq!(msg.role, Role::System);
        assert_eq!(msg.content, "prompt");
        assert!(msg.tool_call_id.is_none());
    }

    #[test]
    fn test_message_with_tool_call_sets_id() {
        let msg = Message::with_tool_call(Role::Tool, "result", "call_123".into());
        assert_eq!(msg.role, Role::Tool);
        assert_eq!(msg.content, "result");
        assert_eq!(msg.tool_call_id.as_deref(), Some("call_123"));
    }

    #[test]
    fn test_tool_message_serializes_tool_call_id() {
        let msg = Message::with_tool_call(Role::Tool, "tool output", "call_abc".into());
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("tool_call_id"));
        assert!(json.contains("call_abc"));
    }

    #[test]
    fn test_non_tool_message_omits_tool_call_id() {
        let msg = Message::new(Role::User, "hello");
        let json = serde_json::to_string(&msg).unwrap();
        assert!(!json.contains("tool_call_id"));
    }

    #[test]
    fn test_deserialize_tool_message_with_tool_call_id() {
        let json = r#"{"role":"tool","content":"result","tool_call_id":"call_xyz"}"#;
        let msg: Message = serde_json::from_str(json).unwrap();
        assert_eq!(msg.role, Role::Tool);
        assert_eq!(msg.content, "result");
        assert_eq!(msg.tool_call_id.as_deref(), Some("call_xyz"));
    }

    #[test]
    fn test_deserialize_message_without_tool_call_id() {
        let json = r#"{"role":"user","content":"hello"}"#;
        let msg: Message = serde_json::from_str(json).unwrap();
        assert_eq!(msg.role, Role::User);
        assert_eq!(msg.content, "hello");
        assert!(msg.tool_call_id.is_none());
    }

    #[test]
    fn test_finding_round_trip_with_location() {
        let finding = Finding {
            id: uuid::Uuid::new_v4(),
            rule_id: "TEST".into(),
            severity: Severity::Error,
            message: "Test finding".into(),
            location: Some(Location {
                file: "src/main.rs".into(),
                line_start: 10,
                line_end: 12,
                column_start: 1,
                column_end: 5,
            }),
            evidence: "evidence text".into(),
            suggestion: None,
        };
        let json = serde_json::to_string_pretty(&finding).unwrap();
        let deserialized: Finding = serde_json::from_str(&json).unwrap();
        assert_eq!(finding, deserialized);
    }

    #[test]
    fn test_finding_round_trip_with_suggestion() {
        let finding = Finding {
            id: uuid::Uuid::new_v4(),
            rule_id: "sql-injection".into(),
            severity: Severity::Error,
            message: "Use parameterized query".into(),
            location: Some(Location {
                file: "src/db.rs".into(),
                line_start: 10,
                line_end: 10,
                column_start: 1,
                column_end: 40,
            }),
            evidence: "format!(\"SELECT {}\", id)".into(),
            suggestion: Some("    conn.query(\"SELECT $1\", &[&id])?;".into()),
        };
        let json = serde_json::to_string_pretty(&finding).unwrap();
        assert!(json.contains("\"suggestion\""));
        let deserialized: Finding = serde_json::from_str(&json).unwrap();
        assert_eq!(finding, deserialized);
    }

    #[test]
    fn test_finding_round_trip_without_location() {
        let finding = Finding {
            id: uuid::Uuid::new_v4(),
            rule_id: "TEST".into(),
            severity: Severity::Warning,
            message: "No location".into(),
            location: None,
            evidence: "".into(),
            suggestion: None,
        };
        let json = serde_json::to_string(&finding).unwrap();
        let deserialized: Finding = serde_json::from_str(&json).unwrap();
        assert_eq!(finding, deserialized);
        assert!(deserialized.location.is_none());
    }

    #[test]
    fn test_task_contract_defaults() {
        let contract = TaskContract {
            id: "test".into(),
            name: "Test".into(),
            description: "".into(),
            model: "gpt-4o".into(),
            vendor: VendorConfig::openai(),
            prompt_template: "Review: {{diff}}".into(),
            tool_allowlist: vec![],
            token_budget: 32000,
            max_cost_usd: None,
            pricing: Default::default(),
            max_total_tokens: None,
            max_output_tokens: None,
            temperature: None,
            prompt_caching: true,
            auto_compact: false,
            max_compactions: 3,
            findings_ledger: true,
            skills: vec![],
            timeout_secs: 300,
            shell_timeout_secs: 120,
            shell_env_passthrough: vec![],
            ambiguity_policy: AmbiguityPolicy::FailClosed,
            gating_rules: vec![],
            max_iterations: 10,
            on_incomplete: OnIncompletePolicy::Fail,
            mcp_servers: vec![],
            preflight: vec![],
            sharding: None,
            verify: VerifyConfig::default(),
        };
        assert_eq!(contract.ambiguity_policy, AmbiguityPolicy::FailClosed);
        assert!(contract.gating_rules.is_empty());
        assert_eq!(contract.on_incomplete, OnIncompletePolicy::Fail);
        assert!(!contract.auto_compact);
        assert_eq!(contract.max_compactions, 3);
        assert!(contract.findings_ledger);
        assert!(!contract.verify.enabled);
    }

    #[test]
    fn test_execution_report_round_trip() {
        let report = ExecutionReport {
            task_id: "task-1".into(),
            exit_code: 0,
            findings: vec![],
            cost_usd: None,
            token_usage: Usage {
                input_tokens: 100,
                output_tokens: 50,
                total_tokens: 150,
            },
            duration_ms: 5000,
            snapshot_id: None,
            errors: vec![],
            violations: vec![],
            status: RunStatus::Complete,
            incomplete_reason: None,
            verification: None,
        };
        let json = serde_json::to_string(&report).unwrap();
        let deserialized: ExecutionReport = serde_json::from_str(&json).unwrap();
        assert_eq!(report, deserialized);
    }

    #[test]
    fn test_execution_report_status_defaults_and_serialization() {
        // Old serialized reports (without status fields) still deserialize.
        let legacy = r#"{
            "task_id": "task-1", "exit_code": 2, "findings": [],
            "token_usage": {"input_tokens": 0, "output_tokens": 0, "total_tokens": 0},
            "duration_ms": 0
        }"#;
        let report: ExecutionReport = serde_json::from_str(legacy).unwrap();
        assert_eq!(report.status, RunStatus::Incomplete);
        assert_eq!(report.incomplete_reason, None);

        let report = ExecutionReport {
            task_id: "task-2".into(),
            exit_code: 2,
            findings: vec![],
            cost_usd: None,
            token_usage: Usage::default(),
            duration_ms: 0,
            snapshot_id: None,
            errors: vec![],
            violations: vec![],
            status: RunStatus::Incomplete,
            incomplete_reason: Some(IncompleteReason::ContextLimit),
            verification: None,
        };
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("\"incomplete_reason\":\"context_limit\""));
        assert!(json.contains("\"status\":\"incomplete\""));
    }

    #[test]
    fn test_incomplete_reason_codes() {
        assert_eq!(IncompleteReason::ContextLimit.as_str(), "context_limit");
        assert_eq!(IncompleteReason::IterationLimit.as_str(), "iteration_limit");
        assert_eq!(IncompleteReason::TokenCap.as_str(), "token_cap");
        assert_eq!(IncompleteReason::Length.as_str(), "length");
        assert_eq!(IncompleteReason::ContentFilter.as_str(), "content_filter");
        assert_eq!(IncompleteReason::Timeout.as_str(), "timeout");
        assert_eq!(IncompleteReason::MalformedJson.as_str(), "malformed_json");
        assert_eq!(IncompleteReason::Other.as_str(), "other");
    }

    #[test]
    fn test_usage_default() {
        let usage = Usage::default();
        assert_eq!(usage.input_tokens, 0);
        assert_eq!(usage.output_tokens, 0);
        assert_eq!(usage.total_tokens, 0);
    }

    #[test]
    fn test_severity_ordering() {
        assert!(Severity::Error > Severity::Warning);
        assert!(Severity::Warning > Severity::Info);
        assert!(Severity::Info > Severity::Hint);
    }

    #[test]
    fn test_vendor_config_openai() {
        let cfg = VendorConfig::openai();
        assert_eq!(cfg.vendor_type, VendorType::OpenAiCompatible);
        assert_eq!(cfg.effective_base_url(), "https://api.openai.com/v1");
        assert_eq!(cfg.auth_header_name(), "Authorization");
    }

    #[test]
    fn test_vendor_config_anthropic() {
        let cfg = VendorConfig::anthropic();
        assert_eq!(cfg.vendor_type, VendorType::AnthropicCompatible);
        assert_eq!(cfg.effective_base_url(), "https://api.anthropic.com");
        assert_eq!(cfg.auth_header_name(), "x-api-key");
    }

    #[test]
    fn test_vendor_config_ollama() {
        let cfg = VendorConfig::ollama();
        assert_eq!(cfg.vendor_type, VendorType::OpenAiCompatible);
        assert_eq!(cfg.effective_base_url(), "http://localhost:11434/v1");
    }

    #[test]
    fn test_vendor_config_openrouter() {
        let cfg = VendorConfig::from_name("openrouter");
        assert_eq!(cfg.vendor_type, VendorType::OpenAiCompatible);
        assert_eq!(cfg.effective_base_url(), "https://openrouter.ai/api/v1");
        assert_eq!(cfg.auth_header_name(), "Authorization");
    }

    #[test]
    fn test_vendor_config_deser_from_string() {
        let cfg: VendorConfig = serde_json::from_str(r#""openai""#).unwrap();
        assert_eq!(cfg.vendor_type, VendorType::OpenAiCompatible);

        let cfg: VendorConfig = serde_json::from_str(r#""anthropic""#).unwrap();
        assert_eq!(cfg.vendor_type, VendorType::AnthropicCompatible);

        let cfg: VendorConfig = serde_json::from_str(r#""ollama""#).unwrap();
        assert_eq!(cfg.vendor_type, VendorType::OpenAiCompatible);
    }

    #[test]
    fn test_vendor_config_deser_from_object() {
        let cfg: VendorConfig = serde_json::from_str(
            r#"{"type": "custom", "base_url": "https://llm.internal/v1", "auth_header": "X-API-Key"}"#
        ).unwrap();
        assert_eq!(cfg.vendor_type, VendorType::Custom);
        assert_eq!(cfg.base_url.as_deref(), Some("https://llm.internal/v1"));
        assert_eq!(cfg.auth_header.as_deref(), Some("X-API-Key"));
    }
}
