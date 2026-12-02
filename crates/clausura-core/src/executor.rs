use crate::agent::{run_agent_loop, AgentConfig};
use crate::checkpoint::CheckpointStore;
use crate::config::Config;
use crate::eventlog::{EventLog, RunEvent};
use crate::provider::{create_provider_with_options, ProviderOptions};
use crate::rules::RuleEngine;
use crate::sarif::SarifFormatter;
use crate::snapshot::SnapshotManager;
use crate::tools::default_tools;
use crate::types::{
    ExecutionReport, Finding, IncompleteReason, Message, OnIncompletePolicy, PreflightCheck,
    ProviderError, Role, RunStatus, Severity, ShardIncompletePolicy, ShardingConfig, Usage,
};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

#[derive(Debug, Clone, Copy, Default)]
pub struct ExecutionOptions {
    /// Keep context archives, spill files and event logs after a successful run.
    pub preserve_archives: bool,
}

/// Execute a full task lifecycle.
///
/// Orchestrates: config → provider → agent → rule engine → SARIF → checkpoint.
/// Exit codes: 0 = pass, 1 = rule violation, 2 = error, 3 = config error.
pub async fn execute_task(config: &Config) -> ExecutionReport {
    execute_task_with_options(config, ExecutionOptions::default()).await
}

pub async fn execute_task_with_options(
    config: &Config,
    options: ExecutionOptions,
) -> ExecutionReport {
    let start = Instant::now();
    let report = match tokio::time::timeout(
        std::time::Duration::from_secs(config.task.timeout_secs),
        execute_task_inner(config, options),
    )
    .await
    {
        Ok(report) => report,
        Err(_) => execution_error(
            config,
            start,
            "Task timeout exceeded".into(),
            Some(IncompleteReason::Timeout),
        ),
    };
    if report.status == RunStatus::Error {
        write_error_outputs(config, &report);
    }
    if let Some(md_path) = &config.markdown {
        if let Err(e) =
            crate::markdown::MarkdownFormatter::write_to_file(&report, &config.task.name, md_path)
        {
            eprintln!(
                "Warning: Failed to write Markdown report {}: {e}",
                md_path.display()
            );
        }
    }
    report
}

fn write_error_outputs(config: &Config, report: &ExecutionReport) {
    // Replace preceding successful reports even when an inner deadline wins
    // the race with the overall timeout, or setup fails before the agent runs.
    let reason = report.incomplete_reason;
    if let Err(e) = SarifFormatter::write_to_file_with_status(
        &report.findings,
        &config.output,
        true,
        Some(reason.map_or("execution_error", |r| r.as_str())),
    ) {
        eprintln!("Warning: Failed to write SARIF: {e}");
    }
    if let Some(path) = &config.summary {
        write_run_summary(
            path,
            &report.task_id,
            report.status,
            reason,
            &report.findings,
            report.exit_code,
            &report.token_usage,
            report.duration_ms,
            report.verification.as_ref(),
        );
    }
}

fn execution_error(
    config: &Config,
    start: Instant,
    error: String,
    reason: Option<IncompleteReason>,
) -> ExecutionReport {
    ExecutionReport {
        task_id: config.task.id.clone(),
        exit_code: 2,
        findings: vec![],
        token_usage: Usage::default(),
        duration_ms: start.elapsed().as_millis() as u64,
        snapshot_id: None,
        errors: vec![error],
        violations: vec![],
        status: RunStatus::Error,
        incomplete_reason: reason,
        verification: None,
    }
}

async fn execute_task_inner(config: &Config, options: ExecutionOptions) -> ExecutionReport {
    if let Some(sharding) = &config.task.sharding {
        // Shard runs do not support MCP preflight. Never silently skip a
        // configured required check when selecting this execution path.
        if !config.task.preflight.is_empty() {
            return execution_error(
                config,
                Instant::now(),
                "Preflight checks are not supported in sharded runs; run them as a separate task"
                    .into(),
                None,
            );
        }
        return execute_sharded_task(config, sharding, options).await;
    }
    execute_single_task(config, options).await
}

/// Guidance prepended to the user prompt for every shard review. Keeps the
/// agent's context bounded: the manifest and diffs are already inline, so
/// extra repository reads are only for validating a potential finding.
const SHARD_GUIDANCE: &str = "\
You are reviewing ONE SHARD of a larger pull request.
Read only the provided shard manifest and diff.
Inspect surrounding source only for changed hunks and only when needed
to validate a potential finding. Do not read the complete repository
or unrelated files.";

fn shard_prompt(user_prompt: &str) -> String {
    format!("{SHARD_GUIDANCE}\n\n{user_prompt}")
}

/// How many times a rate-limited shard is re-queued (with backoff) before it
/// is declared failed. Independent of the bisect budget: rate limiting is
/// transient provider capacity, while bisecting addresses oversized shards.
const MAX_SHARD_RATE_RETRIES: u32 = 3;

/// Exponential backoff between shard re-runs after rate limiting:
/// 30s, 60s, 120s.
fn rate_limit_backoff(retries: u32) -> std::time::Duration {
    std::time::Duration::from_secs(30u64 << retries.min(4))
}

/// Status of one shard's execution, recorded for the run summary and resume checkpoints.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone)]
struct ShardRecord {
    shard: usize,
    files: Vec<String>,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    findings: usize,
    tokens: u64,
    attempts: u32,
}

/// Persisted checkpoint record for a completed shard, enabling `--resume`
/// across sharded runs without re-billing finished shards.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone)]
struct ShardCheckpointEntry {
    shard_key: String,
    record: ShardRecord,
    findings: Vec<Finding>,
    usage: Usage,
}

fn shard_key(shard: &crate::shard::Shard) -> String {
    format!("{}#{}", shard.paths().join(","), shard.total_bytes())
}

fn shard_checkpoint_path(workspace: &Path, task_id: &str) -> std::path::PathBuf {
    workspace
        .join(".clausura")
        .join("archives")
        .join(format!("shard-checkpoint-{task_id}.jsonl"))
}

fn load_shard_checkpoints(
    workspace: &Path,
    task_id: &str,
) -> std::collections::HashMap<String, ShardCheckpointEntry> {
    let path = shard_checkpoint_path(workspace, task_id);
    let Ok(content) = std::fs::read_to_string(&path) else {
        return std::collections::HashMap::new();
    };
    let mut map = std::collections::HashMap::new();
    for line in content.lines() {
        if let Ok(entry) = serde_json::from_str::<ShardCheckpointEntry>(line) {
            map.insert(entry.shard_key.clone(), entry);
        }
    }
    map
}

fn append_shard_checkpoint(workspace: &Path, task_id: &str, entry: &ShardCheckpointEntry) {
    let path = shard_checkpoint_path(workspace, task_id);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(line) = serde_json::to_string(entry) {
        use std::io::Write;
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = writeln!(file, "{line}");
        }
    }
}

fn clear_shard_checkpoint(workspace: &Path, task_id: &str) {
    let _ = std::fs::remove_file(shard_checkpoint_path(workspace, task_id));
}

/// Run `git <args...>` in the workspace and return stdout.
async fn run_git_output(workspace: &Path, args: &[&str]) -> Result<String, String> {
    let out = tokio::process::Command::new("git")
        .current_dir(workspace)
        .args(args)
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// Resolve the PR's committed range before making any model requests.
/// Missing refs/history are errors, never an empty successful review.
pub async fn resolve_review_range(
    workspace: &Path,
    base: &str,
) -> Result<(String, String), String> {
    let base_sha = run_git_output(
        workspace,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{base}^{{commit}}"),
        ],
    )
    .await?;
    let head = run_git_output(workspace, &["rev-parse", "--verify", "HEAD^{commit}"]).await?;
    let merge_base =
        run_git_output(workspace, &["merge-base", base_sha.trim(), head.trim()]).await?;
    Ok((merge_base.trim().to_string(), head.trim().to_string()))
}

/// Collect per-file diffs between `sharding.base` (via merge-base) and HEAD,
/// run the deterministic risk scan, and plan shards.
async fn collect_shard_plan(
    workspace: &Path,
    sharding: &ShardingConfig,
) -> Result<
    (
        Vec<crate::shard::FileDiff>,
        Vec<crate::risk::RiskHit>,
        Vec<crate::shard::Shard>,
    ),
    String,
> {
    let merge_base = run_git_output(workspace, &["merge-base", &sharding.base, "HEAD"])
        .await?
        .trim()
        .to_string();
    if merge_base.is_empty() {
        return Err(format!(
            "git merge-base {} HEAD returned nothing — is the base ref valid?",
            sharding.base
        ));
    }

    let unified = format!("--unified={}", sharding.context_lines);
    let mut diff_args: Vec<String> = vec![
        "diff".into(),
        "--no-ext-diff".into(),
        unified,
        merge_base,
        "HEAD".into(),
    ];
    if !sharding.paths.is_empty() {
        diff_args.push("--".into());
        diff_args.extend(sharding.paths.iter().cloned());
    }
    let diff_refs: Vec<&str> = diff_args.iter().map(|s| s.as_str()).collect();
    let full_diff = run_git_output(workspace, &diff_refs).await?;
    let file_diffs = crate::shard::split_unified_diff_by_file(&full_diff);

    let extra_patterns: Vec<(String, String)> =
        sharding.risk_patterns.clone().into_iter().collect();
    let scan_refs: Vec<(&str, &str)> = file_diffs
        .iter()
        .map(|fd| (fd.path.as_str(), fd.diff.as_str()))
        .collect();
    let risk_hits = crate::risk::scan_files(&scan_refs, &extra_patterns);

    let shards = crate::shard::plan_shards(
        file_diffs.clone(),
        sharding.max_diff_bytes,
        sharding.max_files_per_shard,
    );
    Ok((file_diffs, risk_hits, shards))
}

/// Plan shards without running any agent (for `--dry-run` output).
pub async fn plan_sharding_preview(
    workspace: &Path,
    sharding: &ShardingConfig,
) -> Result<(usize, usize, usize), String> {
    let (file_diffs, _hits, shards) = collect_shard_plan(workspace, sharding).await?;
    let total_bytes: usize = file_diffs.iter().map(|f| f.diff_bytes).sum();
    Ok((file_diffs.len(), total_bytes, shards.len()))
}

/// Apply inline `clausura-ignore:` suppressions, optional `--write-baseline`
/// export, and optional `--baseline` legacy filtering before gating.
fn apply_suppression_and_baseline(
    config: &Config,
    findings: Vec<Finding>,
) -> Result<Vec<Finding>, String> {
    let (findings, suppressed) =
        crate::suppression::apply_inline_suppressions(&config.workspace, findings);
    if !suppressed.is_empty() {
        eprintln!(
            "Suppressed {} finding(s) via inline clausura-ignore directives",
            suppressed.len()
        );
    }

    if let Some(write_path) = &config.write_baseline {
        if let Err(e) = crate::suppression::write_baseline(write_path, &findings) {
            eprintln!(
                "Warning: Failed to write baseline {}: {e}",
                write_path.display()
            );
        }
    }

    if let Some(baseline_path) = &config.baseline {
        let baseline = crate::suppression::load_baseline(baseline_path)?;
        let (remaining, baselined) = crate::suppression::filter_baseline(findings, &baseline);
        if baselined > 0 {
            eprintln!(
                "Filtered {} legacy finding(s) matching baseline {}",
                baselined,
                baseline_path.display()
            );
        }
        return Ok(remaining);
    }

    Ok(findings)
}

fn warn_ungated_high_severity(gate_result: &crate::types::GateResult) {
    if !gate_result.ungated_high_severity_rules.is_empty() {
        eprintln!(
            "Warning: high-severity finding(s) with rule_id(s) [{}] did not match any configured gating rule",
            gate_result.ungated_high_severity_rules.join(", ")
        );
    }
}

/// Deduplicate findings across shards (overlap/adjacent-line aware).
fn dedup_findings(findings: Vec<Finding>) -> Vec<Finding> {
    crate::agent::dedup_findings(findings)
}

/// The sharded audit path: per-file diffs grouped into bounded shards, one
/// agent run per shard, bisect-and-retry on incomplete shards, findings
/// aggregated through the gating rules.
///
/// A gate violation exits 1 without hiding incomplete status. Otherwise an
/// unfinished shard exits 2 with `reason: shard_incomplete`; strict fail
/// policy always exits 2, even when partial findings violate a gate.
async fn execute_sharded_task(
    config: &Config,
    sharding: &ShardingConfig,
    options: ExecutionOptions,
) -> ExecutionReport {
    let start = Instant::now();
    let task_id = config.task.id.clone();
    let workspace = config.workspace.clone();

    let (file_diffs, risk_hits, shards) = match collect_shard_plan(&workspace, sharding).await {
        Ok(plan) => plan,
        Err(e) => {
            return ExecutionReport {
                task_id,
                exit_code: 2,
                findings: vec![],
                token_usage: Usage::default(),
                duration_ms: start.elapsed().as_millis() as u64,
                snapshot_id: None,
                errors: vec![format!("Sharding setup error: {}", e)],
                violations: vec![],
                status: RunStatus::Error,
                incomplete_reason: None,
                verification: None,
            };
        }
    };

    if file_diffs.is_empty() {
        tracing::info!("no changed files in range — nothing to audit");
    }

    let provider_opts = ProviderOptions {
        max_output_tokens: config.task.max_output_tokens,
        temperature: config.task.temperature,
        prompt_caching: config.task.prompt_caching,
    };
    let provider: Arc<dyn crate::provider::Provider> = Arc::from(
        match create_provider_with_options(
            &config.task.vendor,
            &config.task.model,
            &config.api_key.clone().unwrap_or_default(),
            config.task.timeout_secs,
            &provider_opts,
        ) {
            Ok(p) => p,
            Err(e) => {
                return ExecutionReport {
                    task_id,
                    exit_code: 2,
                    findings: vec![],
                    token_usage: Usage::default(),
                    duration_ms: start.elapsed().as_millis() as u64,
                    snapshot_id: None,
                    errors: vec![format!("Provider init error: {}", e)],
                    violations: vec![],
                    status: RunStatus::Error,
                    incomplete_reason: None,
                    verification: None,
                };
            }
        },
    );

    let mcp_manager = match crate::mcp::McpClientManager::start_checked(
        &config.task.mcp_servers,
        config.task.shell_timeout_secs,
        Some(&workspace),
    )
    .await
    {
        Ok(mgr) => Arc::new(mgr),
        Err(e) => return execution_error(config, start, e, None),
    };

    let all_pr_files: Arc<Vec<String>> =
        Arc::new(file_diffs.iter().map(|fd| fd.path.clone()).collect());
    let risk_hits = Arc::new(risk_hits);

    // Shard-level resume checkpoints: fresh runs clear any stale checkpoint;
    // `--resume` skips already-completed shards and reuses their findings.
    let completed_checkpoints = if config.resume {
        load_shard_checkpoints(&workspace, &task_id)
    } else {
        clear_shard_checkpoint(&workspace, &task_id);
        std::collections::HashMap::new()
    };

    let mut queue: VecDeque<(crate::shard::Shard, u32, usize, u32)> = VecDeque::new();
    for (i, shard) in shards.into_iter().enumerate() {
        queue.push_back((shard, 0, i + 1, 0));
    }

    let mut all_findings: Vec<Finding> = Vec::new();
    let mut total_usage = Usage::default();
    let mut shard_records: Vec<ShardRecord> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut incomplete_shards = 0usize;
    let mut strict_incomplete = false;

    let max_concurrency = sharding.concurrency.max(1);
    let rate_limit_until: Arc<tokio::sync::Mutex<Option<Instant>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    let mut dispatch_seq: usize = 0;

    type ShardTaskOutput = (
        crate::shard::Shard,
        u32,
        usize,
        u32,
        String,
        Result<crate::agent::AgentResult, ProviderError>,
    );
    let mut in_flight: tokio::task::JoinSet<ShardTaskOutput> = tokio::task::JoinSet::new();

    while !queue.is_empty() || !in_flight.is_empty() {
        while !strict_incomplete && in_flight.len() < max_concurrency {
            let Some((shard, splits_used, shard_no, rate_retries)) = queue.pop_front() else {
                break;
            };

            let key = shard_key(&shard);
            if let Some(cp) = completed_checkpoints.get(&key) {
                tracing::info!(
                    shard = shard_no,
                    files = ?cp.record.files,
                    "resuming sharded run: reusing completed shard from checkpoint"
                );
                total_usage.input_tokens += cp.usage.input_tokens;
                total_usage.output_tokens += cp.usage.output_tokens;
                total_usage.total_tokens += cp.usage.total_tokens;
                all_findings.extend(cp.findings.clone());
                let mut rec = cp.record.clone();
                rec.shard = shard_no;
                shard_records.push(rec);
                continue;
            }

            dispatch_seq += 1;
            let shard_task_id = format!("{}-shard-{}-{}", task_id, shard_no, dispatch_seq);
            let mut contract = config.task.clone();
            contract.id = shard_task_id.clone();
            contract.name = format!("{} (shard {})", config.task.name, shard_no);
            if let Some(tb) = sharding.per_shard.token_budget {
                contract.token_budget = tb;
            }
            if let Some(mt) = sharding.per_shard.max_total_tokens {
                contract.max_total_tokens = Some(mt);
            }
            if let Some(mi) = sharding.per_shard.max_iterations {
                contract.max_iterations = mi;
            }
            if let Some(ts) = sharding.per_shard.timeout_secs {
                contract.timeout_secs = ts;
            }
            contract.prompt_template = shard_prompt(&config.task.prompt_template);

            if let Err(e) = crate::agent::archive_previous_ledger(&workspace, &shard_task_id) {
                return execution_error(
                    config,
                    start,
                    format!("Ledger initialization failed: {e}"),
                    None,
                );
            }

            let provider = provider.clone();
            let mcp_manager = mcp_manager.clone();
            let workspace = workspace.clone();
            let risk_hits = risk_hits.clone();
            let all_pr_files = all_pr_files.clone();
            let rate_limit_until = rate_limit_until.clone();

            in_flight.spawn(async move {
                // Honor any shared rate-limit backoff window before starting.
                let wait = {
                    let guard = rate_limit_until.lock().await;
                    guard.and_then(|until| until.checked_duration_since(Instant::now()))
                };
                if let Some(dur) = wait {
                    tokio::time::sleep(dur).await;
                }

                let manifest =
                    crate::shard::build_manifest_with_overview(&shard, &risk_hits, &all_pr_files);
                let diffs = shard
                    .files
                    .iter()
                    .map(|f| f.diff.clone())
                    .collect::<Vec<_>>()
                    .join("\n");
                let initial_messages = vec![Message::new(
                    Role::User,
                    format!("{manifest}\n\n=== DIFFS ===\n{diffs}"),
                )];

                let event_log = Arc::new(EventLog::new(&workspace, &shard_task_id));
                let spill_store = Arc::new(
                    crate::tools::SpillStore::new(workspace.clone(), &shard_task_id)
                        .with_token_budget(contract.token_budget)
                        .with_event_log(event_log.clone()),
                );
                let mut tools = default_tools(
                    workspace.clone(),
                    &contract.tool_allowlist,
                    contract.shell_timeout_secs,
                    &contract.shell_env_passthrough,
                    Some(spill_store.clone()),
                );
                if !contract.skills.is_empty() {
                    tools.register(crate::tools::SkillTool::new(contract.skills.clone()));
                }
                if let Some(ref mgr) = *mcp_manager {
                    mgr.register_all_with_spill(&mut tools, Some(spill_store));
                }
                let configured_rule_ids: Vec<String> = contract
                    .gating_rules
                    .iter()
                    .map(|r| r.rule_id.clone())
                    .collect();
                tools.register_report_finding(
                    workspace.clone(),
                    shard_task_id.clone(),
                    configured_rule_ids,
                    contract.findings_ledger,
                );

                let agent_config = AgentConfig {
                    contract: &contract,
                    provider: provider.as_ref(),
                    tools: &tools,
                    initial_messages,
                    workspace_root: workspace,
                    snapshot_mgr: None,
                    event_log: Some(&event_log),
                };

                let res = run_agent_loop(agent_config).await;
                (
                    shard,
                    splits_used,
                    shard_no,
                    rate_retries,
                    shard_task_id,
                    res,
                )
            });
        }

        let Some(joined) = in_flight.join_next().await else {
            break;
        };

        let (shard, splits_used, shard_no, rate_retries, shard_task_id, agent_result) = match joined
        {
            Ok(tuple) => tuple,
            Err(join_err) => {
                errors.push(format!("shard worker panicked: {join_err}"));
                incomplete_shards += 1;
                continue;
            }
        };

        let attempt = splits_used + 1;
        // Normalize a provider timeout into an incomplete result so the
        // bisect policy applies to it too (smaller shards finish faster).
        let agent_result = match agent_result {
            Ok(r) => r,
            Err(ProviderError::Timeout(msg)) => {
                tracing::warn!(shard = shard_no, %msg, "shard timed out");
                crate::agent::AgentResult {
                    messages: vec![],
                    findings: vec![],
                    usage: Usage::default(),
                    duration_ms: 0,
                    truncated: true,
                    incomplete_reason: Some(IncompleteReason::Timeout),
                }
            }
            // Rate limiting is transient capacity, not a broken shard: update
            // shared backoff window and re-queue the SAME shard.
            Err(ProviderError::RateLimited(msg)) if rate_retries < MAX_SHARD_RATE_RETRIES => {
                let backoff = rate_limit_backoff(rate_retries);
                tracing::warn!(
                    shard = shard_no,
                    retry = rate_retries + 1,
                    backoff_secs = backoff.as_secs(),
                    %msg,
                    "rate limited; backing off and re-queuing shard"
                );
                eprintln!(
                    "Warning: shard {shard_no} rate limited; retrying in {}s (retry {}/{})",
                    backoff.as_secs(),
                    rate_retries + 1,
                    MAX_SHARD_RATE_RETRIES
                );
                {
                    let mut guard = rate_limit_until.lock().await;
                    let target = Instant::now() + backoff;
                    if guard.is_none_or(|cur| target > cur) {
                        *guard = Some(target);
                    }
                }
                queue.push_back((shard, splits_used, shard_no, rate_retries + 1));
                continue;
            }
            Err(ProviderError::RateLimited(msg)) => {
                errors.push(format!(
                    "shard {shard_no}: rate limited after {MAX_SHARD_RATE_RETRIES} retries: {msg}"
                ));
                shard_records.push(ShardRecord {
                    shard: shard_no,
                    files: shard.paths().into_iter().map(str::to_string).collect(),
                    status: "failed".to_string(),
                    reason: Some("rate_limited".to_string()),
                    findings: 0,
                    tokens: 0,
                    attempts: attempt + rate_retries,
                });
                incomplete_shards += 1;
                continue;
            }
            Err(e) => {
                errors.push(format!("shard {shard_no}: agent error: {e}"));
                shard_records.push(ShardRecord {
                    shard: shard_no,
                    files: shard.paths().into_iter().map(str::to_string).collect(),
                    status: "failed".to_string(),
                    reason: Some("agent_error".to_string()),
                    findings: 0,
                    tokens: 0,
                    attempts: attempt,
                });
                incomplete_shards += 1;
                continue;
            }
        };

        total_usage.input_tokens += agent_result.usage.input_tokens;
        total_usage.output_tokens += agent_result.usage.output_tokens;
        total_usage.total_tokens += agent_result.usage.total_tokens;
        let shard_findings_list = agent_result.findings;
        let shard_findings = shard_findings_list.len();
        all_findings.extend(shard_findings_list.clone());

        match agent_result.incomplete_reason {
            None => {
                let record = ShardRecord {
                    shard: shard_no,
                    files: shard.paths().into_iter().map(str::to_string).collect(),
                    status: "complete".to_string(),
                    reason: None,
                    findings: shard_findings,
                    tokens: agent_result.usage.total_tokens,
                    attempts: attempt,
                };
                append_shard_checkpoint(
                    &workspace,
                    &task_id,
                    &ShardCheckpointEntry {
                        shard_key: shard_key(&shard),
                        record: record.clone(),
                        findings: shard_findings_list,
                        usage: agent_result.usage.clone(),
                    },
                );
                shard_records.push(record);
                if !options.preserve_archives {
                    cleanup_archives(&workspace, &shard_task_id);
                }
            }
            Some(reason) => {
                let bisectable = matches!(
                    reason,
                    IncompleteReason::ContextLimit
                        | IncompleteReason::IterationLimit
                        | IncompleteReason::TokenCap
                        | IncompleteReason::Length
                        | IncompleteReason::Timeout
                );
                let can_bisect = bisectable
                    && sharding.on_shard_incomplete == ShardIncompletePolicy::Bisect
                    && splits_used < sharding.max_splits
                    && crate::shard::bisect_shard(&shard).is_some();

                if can_bisect {
                    tracing::warn!(
                        shard = shard_no,
                        reason = reason.as_str(),
                        split = splits_used + 1,
                        "shard incomplete; bisecting and retrying"
                    );
                    let (left, right) = crate::shard::bisect_shard(&shard).expect("checked above");
                    queue.push_back((left, splits_used + 1, shard_no, rate_retries));
                    queue.push_back((right, splits_used + 1, shard_no, rate_retries));
                    continue;
                }

                if sharding.on_shard_incomplete == ShardIncompletePolicy::Fail {
                    errors.push(format!(
                        "shard {shard_no} incomplete (incomplete_reason={}); \
                         failing closed (on_shard_incomplete=fail)",
                        reason.as_str()
                    ));
                    strict_incomplete = true;
                    incomplete_shards += 1;
                    shard_records.push(ShardRecord {
                        shard: shard_no,
                        files: shard.paths().into_iter().map(str::to_string).collect(),
                        status: "incomplete".to_string(),
                        reason: Some(reason.as_str().to_string()),
                        findings: shard_findings,
                        tokens: agent_result.usage.total_tokens,
                        attempts: attempt,
                    });
                    in_flight.abort_all();
                    queue.clear();
                    break;
                }

                errors.push(format!(
                    "shard {shard_no} ({}) incomplete after {} attempt(s): incomplete_reason={}",
                    shard.paths().join(", "),
                    attempt,
                    reason.as_str()
                ));
                incomplete_shards += 1;
                shard_records.push(ShardRecord {
                    shard: shard_no,
                    files: shard.paths().into_iter().map(str::to_string).collect(),
                    status: "incomplete".to_string(),
                    reason: Some(reason.as_str().to_string()),
                    findings: shard_findings,
                    tokens: agent_result.usage.total_tokens,
                    attempts: attempt,
                });
            }
        }
    }

    shard_records.sort_by_key(|r| r.shard);

    let all_findings = dedup_findings(all_findings);
    let all_findings = match apply_suppression_and_baseline(config, all_findings) {
        Ok(f) => f,
        Err(e) => return execution_error(config, start, e, None),
    };
    let (all_findings, verification) = crate::jev::verify_findings_with_context(
        &config.task.verify,
        all_findings,
        Some(&workspace),
        Some(provider),
    )
    .await;
    let gate_result = RuleEngine::evaluate(&all_findings, &config.task.gating_rules);
    warn_ungated_high_severity(&gate_result);

    // A gate violation may determine the exit code for bisect/pass policies,
    // but it must never make an incomplete audit look complete. Strict
    // `on_shard_incomplete=fail` always returns the infrastructure error.
    let status = if incomplete_shards > 0 {
        RunStatus::Incomplete
    } else {
        RunStatus::Complete
    };
    let reason_code = (incomplete_shards > 0).then_some("shard_incomplete");
    let exit_code = if strict_incomplete {
        2
    } else if gate_result.exit_code != 0 {
        gate_result.exit_code
    } else if incomplete_shards > 0 {
        2
    } else {
        0
    };

    if exit_code == 0 && !options.preserve_archives {
        clear_shard_checkpoint(&workspace, &task_id);
    }

    if let Err(e) = SarifFormatter::write_to_file_with_status(
        &all_findings,
        &config.output,
        status == RunStatus::Incomplete,
        reason_code,
    ) {
        eprintln!("Warning: Failed to write SARIF: {}", e);
    }

    // The sharded run always writes a summary — it is the aggregation
    // contract CI consumes (per-shard statuses + overall status).
    let summary_path = config.summary.clone().unwrap_or_else(|| {
        config.output.with_file_name(
            config
                .output
                .file_name()
                .map(|n| n.to_string_lossy().to_string() + ".summary.json")
                .unwrap_or_else(|| "clausura-summary.json".into()),
        )
    });
    write_sharded_summary(
        &summary_path,
        &task_id,
        status,
        reason_code,
        &all_findings,
        exit_code,
        &total_usage,
        start.elapsed().as_millis() as u64,
        &shard_records,
        verification.as_ref(),
    );

    for v in &gate_result.violations {
        if v.action == crate::types::GateAction::Warn {
            eprintln!(
                "Warning: rule '{}' violated — {} findings (max {}): {}",
                v.rule_id, v.actual_count, v.max_allowed, v.description
            );
        }
    }

    ExecutionReport {
        task_id,
        exit_code,
        findings: all_findings,
        token_usage: total_usage,
        duration_ms: start.elapsed().as_millis() as u64,
        snapshot_id: None,
        errors,
        violations: gate_result.violations,
        status,
        incomplete_reason: None,
        verification,
    }
}

/// Write the sharded run summary JSON (always written for sharded runs).
#[allow(clippy::too_many_arguments)]
fn write_sharded_summary(
    path: &Path,
    task_id: &str,
    status: RunStatus,
    reason: Option<&str>,
    findings: &[Finding],
    exit_code: u32,
    usage: &Usage,
    duration_ms: u64,
    shard_records: &[ShardRecord],
    verification: Option<&crate::types::VerificationSummary>,
) {
    let summary = serde_json::json!({
        "task_id": task_id,
        "status": status,
        "reason": reason,
        "findings_count": findings.len(),
        "exit_code": exit_code,
        "token_usage": usage,
        "duration_ms": duration_ms,
        "shards": shard_records,
        "verification": verification,
    });
    match serde_json::to_string_pretty(&summary)
        .map_err(|e| e.to_string())
        .and_then(|content| std::fs::write(path, content).map_err(|e| e.to_string()))
    {
        Ok(()) => {}
        Err(e) => eprintln!("Warning: Failed to write summary {}: {}", path.display(), e),
    }
}

fn checkpoint_thread_id(task_id: &str, workspace: &Path) -> String {
    let root = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    format!("{task_id}@{}", root.display())
}

async fn execute_single_task(config: &Config, options: ExecutionOptions) -> ExecutionReport {
    let start = Instant::now();
    let task_id = config.task.id.clone();

    if !config.resume {
        if let Err(e) = crate::agent::archive_previous_ledger(&config.workspace, &task_id) {
            return execution_error(
                config,
                start,
                format!("Ledger initialization failed: {e}"),
                None,
            );
        }
    }

    let provider_opts = ProviderOptions {
        max_output_tokens: config.task.max_output_tokens,
        temperature: config.task.temperature,
        prompt_caching: config.task.prompt_caching,
    };
    let provider: Arc<dyn crate::provider::Provider> = Arc::from(
        match create_provider_with_options(
            &config.task.vendor,
            &config.task.model,
            &config.api_key.clone().unwrap_or_default(),
            config.task.timeout_secs,
            &provider_opts,
        ) {
            Ok(p) => p,
            Err(e) => {
                return ExecutionReport {
                    task_id,
                    exit_code: 2,
                    findings: vec![],
                    token_usage: Usage::default(),
                    duration_ms: start.elapsed().as_millis() as u64,
                    snapshot_id: None,
                    errors: vec![format!("Provider init error: {}", e)],
                    violations: vec![],
                    status: RunStatus::Error,
                    incomplete_reason: None,
                    verification: None,
                };
            }
        },
    );

    // Append-only run event log: audit trail + checkpoint fallback for
    // resume in ephemeral CI environments where ~/.clausura does not survive.
    // Created before the tools so the spill store can record ToolSpill events.
    let event_log = Arc::new(EventLog::new(&config.workspace, &task_id));

    let spill_store = Arc::new(
        crate::tools::SpillStore::new(config.workspace.clone(), &task_id)
            .with_token_budget(config.task.token_budget)
            .with_event_log(event_log.clone()),
    );

    let mut tools = default_tools(
        config.workspace.clone(),
        &config.task.tool_allowlist,
        config.task.shell_timeout_secs,
        &config.task.shell_env_passthrough,
        Some(spill_store.clone()),
    );

    if let Some(range) = &config.review_range {
        tools.register(
            crate::tools::GitDiffTool::new(config.workspace.clone())
                .with_review_range(range.clone())
                .with_spill_maybe(Some(spill_store.clone())),
        );
    }

    // Progressive skill disclosure: bodies served by read_skill on demand.
    if !config.task.skills.is_empty() {
        tools.register(crate::tools::SkillTool::new(config.task.skills.clone()));
    }
    let configured_rule_ids: Vec<String> = config
        .task
        .gating_rules
        .iter()
        .map(|r| r.rule_id.clone())
        .collect();
    tools.register_report_finding(
        config.workspace.clone(),
        task_id.clone(),
        configured_rule_ids,
        config.task.findings_ledger,
    );

    // Start MCP servers and register their tools.
    // Kept alive in `_mcp_manager` for the duration of this task;
    // dropped processes are killed via kill_on_drop(true).
    let _mcp_manager = match crate::mcp::McpClientManager::start_checked(
        &config.task.mcp_servers,
        config.task.shell_timeout_secs,
        Some(&config.workspace),
    )
    .await
    {
        Ok(mgr) => mgr,
        Err(e) => return execution_error(config, start, e, None),
    };
    if let Some(ref mgr) = _mcp_manager {
        mgr.register_all_with_spill(&mut tools, Some(spill_store));
    }

    // ── LSP tool hint injection ────────────────────────────────────────────
    // When the agent has access to LSP-like MCP tools, generate a guidance
    // note that will be injected into initial_messages.
    let lsp_hint = detect_lsp_tools(&tools);

    // ── Preflight checks ──────────────────────────────────────────────────
    // Run configured MCP tool calls *before* the agent loop. Their output is
    // parsed into deterministic Findings and merged with agent findings.
    let preflight_findings =
        match run_preflight(_mcp_manager.as_ref(), &config.task.preflight).await {
            Ok(findings) => findings,
            Err(e) => return execution_error(config, start, e, None),
        };
    let preflight_summary =
        (!preflight_findings.is_empty()).then(|| format_preflight_summary(&preflight_findings));

    let checkpoint_store = match CheckpointStore::new() {
        Ok(cs) => cs,
        Err(e) => {
            return ExecutionReport {
                task_id,
                exit_code: 2,
                findings: vec![],
                token_usage: Usage::default(),
                duration_ms: start.elapsed().as_millis() as u64,
                snapshot_id: None,
                errors: vec![format!("Checkpoint init error: {}", e)],
                violations: vec![],
                status: RunStatus::Error,
                incomplete_reason: None,
                verification: None,
            };
        }
    };
    let snapshot_mgr = SnapshotManager::new(checkpoint_store)
        .with_execution_thread_id(checkpoint_thread_id(&task_id, &config.workspace));

    let default_initial_user_msg = || {
        let mut text =
            String::from("Begin the review following the system instructions and output contract.");
        if !config.task.description.trim().is_empty() {
            text.push_str("\nTask description: ");
            text.push_str(config.task.description.trim());
        }
        Message::new(Role::User, text)
    };

    let mut initial_messages = if config.resume {
        match snapshot_mgr.restore_snapshot(&task_id, true) {
            Ok(Some(snapshot)) => snapshot.messages,
            _ => {
                // SQLite store empty or unavailable — fall back to the last
                // checkpoint event recorded in the workspace event log.
                let from_event_log = event_log.last_checkpoint().map(|mut messages| {
                    messages.push(Message::new(
                        Role::User,
                        "You were interrupted. Continue from where you left off.".to_string(),
                    ));
                    messages
                });
                from_event_log.unwrap_or_else(|| vec![default_initial_user_msg()])
            }
        }
    } else if config.review_range.is_some() {
        // The review_range prompt appended below serves as the initial User
        // turn, avoiding duplicate instructions alongside the system prompt.
        Vec::new()
    } else {
        vec![default_initial_user_msg()]
    };

    if config.resume {
        initial_messages.retain(|message| message.role != Role::System);
    }

    if let Some((base, head)) = &config.review_range {
        initial_messages.push(Message::new(
            Role::User,
            format!(
                "Review committed changes from {base} to {head}. Start with git_diff; \
                     it is pinned to this range even in a clean checkout. Read surrounding \
                     files only as needed to validate findings."
            ),
        ));
    }

    // Inject preflight summary into agent context (if any findings).
    if let Some(summary) = preflight_summary {
        initial_messages.insert(0, Message::new(Role::User, summary));
    }

    // Inject LSP tool guidance into agent context (if LSP tools detected).
    if let Some(hint) = &lsp_hint {
        initial_messages.push(Message::new(Role::User, hint.clone()));
    }

    let agent_config = AgentConfig {
        contract: &config.task,
        provider: provider.as_ref(),
        tools: &tools,
        initial_messages,
        workspace_root: config.workspace.clone(),
        snapshot_mgr: Some(&snapshot_mgr),
        event_log: Some(&event_log),
    };

    let agent_result = match run_agent_loop(agent_config).await {
        Ok(result) => result,
        Err(ProviderError::Timeout(msg)) => {
            return ExecutionReport {
                task_id,
                exit_code: 2,
                findings: vec![],
                token_usage: Usage::default(),
                duration_ms: start.elapsed().as_millis() as u64,
                snapshot_id: None,
                errors: vec![format!("Timeout: {}", msg)],
                violations: vec![],
                status: RunStatus::Error,
                incomplete_reason: Some(IncompleteReason::Timeout),
                verification: None,
            };
        }
        Err(e) => {
            return ExecutionReport {
                task_id,
                exit_code: 2,
                findings: vec![],
                token_usage: Usage::default(),
                duration_ms: start.elapsed().as_millis() as u64,
                snapshot_id: None,
                errors: vec![format!("Agent error: {}", e)],
                violations: vec![],
                status: RunStatus::Error,
                incomplete_reason: None,
                verification: None,
            };
        }
    };

    let snapshot_id = snapshot_mgr
        .save_snapshot(&task_id, &agent_result.messages, agent_result.truncated)
        .ok();

    // Record the final state as a checkpoint event in the run log, so
    // `--resume` can restore from the workspace even without the SQLite store.
    if let Some(id) = snapshot_id {
        event_log.append(&RunEvent::Checkpoint {
            checkpoint_id: id.to_string(),
            messages: agent_result.messages.clone(),
            truncated: agent_result.truncated,
        });
    }

    // Merge preflight findings (deterministic) with verified agent findings.
    // Deterministic preflight diagnostics (e.g. LSP compile errors) must never
    // be filtered out by the probabilistic verifier.
    let (verified_agent_findings, verification) = crate::jev::verify_findings_with_context(
        &config.task.verify,
        agent_result.findings,
        Some(&config.workspace),
        Some(provider),
    )
    .await;
    let all_findings = [preflight_findings, verified_agent_findings].concat();
    let all_findings = match apply_suppression_and_baseline(config, all_findings) {
        Ok(f) => f,
        Err(e) => return execution_error(config, start, e, None),
    };

    let gate_result = RuleEngine::evaluate(&all_findings, &config.task.gating_rules);
    warn_ungated_high_severity(&gate_result);

    // Fail closed on incomplete runs (context truncated, iteration limit,
    // token cap, or malformed final answer): a partial sweep with zero
    // findings must not pass gates like `max_findings: 0`.
    let mut errors = Vec::new();
    let exit_code = apply_incomplete_policy(
        gate_result.exit_code,
        agent_result.incomplete_reason,
        config.task.on_incomplete,
        &mut errors,
    );

    let status = if agent_result.incomplete_reason.is_some() {
        RunStatus::Incomplete
    } else {
        RunStatus::Complete
    };

    if let Some(reason) = agent_result.incomplete_reason {
        if config.task.on_incomplete == OnIncompletePolicy::Pass {
            eprintln!(
                "Warning: agent run incomplete (incomplete_reason={}); \
                 continuing with partial results (on_incomplete=pass)",
                reason.as_str()
            );
        }
    }

    let reason_code = agent_result.incomplete_reason.map(|r| r.as_str());
    if let Err(e) = SarifFormatter::write_to_file_with_status(
        &all_findings,
        &config.output,
        agent_result.incomplete_reason.is_some(),
        reason_code,
    ) {
        eprintln!("Warning: Failed to write SARIF: {}", e);
    }

    // Machine-readable run summary for CI: distinguishes "security findings"
    // (gating) from "audit infrastructure failure" (status/reason) without
    // parsing SARIF.
    if let Some(summary_path) = &config.summary {
        write_run_summary(
            summary_path,
            &task_id,
            status,
            agent_result.incomplete_reason,
            &all_findings,
            exit_code,
            &agent_result.usage,
            agent_result.duration_ms,
            verification.as_ref(),
        );
    }

    if exit_code == 0 && !options.preserve_archives {
        cleanup_archives(&config.workspace, &task_id);
    }

    for v in &gate_result.violations {
        if v.action == crate::types::GateAction::Warn {
            eprintln!(
                "Warning: rule '{}' violated — {} findings (max {}): {}",
                v.rule_id, v.actual_count, v.max_allowed, v.description
            );
        }
    }

    ExecutionReport {
        task_id,
        exit_code,
        findings: all_findings,
        token_usage: agent_result.usage,
        duration_ms: agent_result.duration_ms,
        snapshot_id,
        errors,
        violations: gate_result.violations,
        status,
        incomplete_reason: agent_result.incomplete_reason,
        verification,
    }
}

/// Write the machine-readable run summary JSON (`--summary <PATH>`).
/// Best-effort: failures log a warning and never fail the run.
#[allow(clippy::too_many_arguments)]
fn write_run_summary(
    path: &Path,
    task_id: &str,
    status: RunStatus,
    incomplete_reason: Option<IncompleteReason>,
    findings: &[Finding],
    exit_code: u32,
    usage: &Usage,
    duration_ms: u64,
    verification: Option<&crate::types::VerificationSummary>,
) {
    let summary = serde_json::json!({
        "task_id": task_id,
        "status": status,
        "reason": incomplete_reason,
        "findings_count": findings.len(),
        "exit_code": exit_code,
        "token_usage": usage,
        "duration_ms": duration_ms,
        "verification": verification,
    });
    match serde_json::to_string_pretty(&summary)
        .map_err(|e| e.to_string())
        .and_then(|content| std::fs::write(path, content).map_err(|e| e.to_string()))
    {
        Ok(()) => {}
        Err(e) => eprintln!("Warning: Failed to write summary {}: {}", path.display(), e),
    }
}

/// Decide the final exit code when the agent run may be incomplete.
///
/// A complete run is returned unchanged. For an incomplete run (context
/// truncated, iteration/token cap, model length limit, content filter, or an
/// unparseable final answer — see `IncompleteReason`):
/// - `OnIncompletePolicy::Fail` fails closed: returns 2 (error) and pushes a
///   diagnostic (with the machine-readable reason code) to `errors`,
///   regardless of the gate result — an incomplete sweep must not pass gates,
///   and a runtime error outranks a rule violation.
/// - `OnIncompletePolicy::Pass` keeps the gate result unchanged; the caller
///   warns and annotates the SARIF output instead.
fn apply_incomplete_policy(
    gate_exit_code: u32,
    incomplete_reason: Option<IncompleteReason>,
    policy: OnIncompletePolicy,
    errors: &mut Vec<String>,
) -> u32 {
    let Some(reason) = incomplete_reason else {
        return gate_exit_code;
    };
    match policy {
        OnIncompletePolicy::Fail => {
            errors.push(format!(
                "Agent run incomplete (incomplete_reason={}); failing closed (on_incomplete=fail)",
                reason.as_str()
            ));
            2
        }
        OnIncompletePolicy::Pass => gate_exit_code,
    }
}

/// Delete archive and ledger files for the given task_id after successful
/// execution. Silently ignores errors — this is best-effort cleanup.
pub fn cleanup_archives(workspace: &Path, task_id: &str) {
    let archives_dir = workspace.join(".clausura").join("archives");
    if !archives_dir.exists() {
        return;
    }
    let dump_prefix = format!("context-dump-{}-{}", task_id, "");
    let ledger_name = format!("findings-ledger-{}.jsonl", task_id);
    let spill_prefix = format!("tool-output-{}", task_id);
    let event_prefix = format!("run-{}", task_id);
    if let Ok(entries) = std::fs::read_dir(&archives_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            let is_dump = name_str.starts_with(&dump_prefix) && name_str.ends_with(".log");
            let is_ledger = name_str == ledger_name;
            let is_spill = name_str.starts_with(&spill_prefix) && name_str.ends_with(".txt");
            let is_event =
                name_str.starts_with(&event_prefix) && name_str.ends_with(".events.jsonl");
            if is_dump || is_ledger || is_spill || is_event {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

// ── Preflight helpers ─────────────────────────────────────────────────────

/// Execute every configured check before the agent. An unavailable server,
/// failed tool call or malformed diagnostic is an execution error.
async fn run_preflight(
    manager: Option<&crate::mcp::McpClientManager>,
    checks: &[PreflightCheck],
) -> Result<Vec<Finding>, String> {
    let mut findings = Vec::new();
    for check in checks {
        let label = format!("Preflight '{}' on '{}'", check.tool, check.mcp_server);
        let manager = manager.ok_or_else(|| format!("{label}: MCP server unavailable"))?;
        let output = manager
            .call_tool(&check.mcp_server, &check.tool, check.args.clone())
            .await
            .map_err(|e| format!("{label} failed: {e}"))?;
        findings.extend(
            parse_preflight_result(&output, check)
                .map_err(|e| format!("{label}: invalid diagnostics: {e}"))?,
        );
    }
    Ok(findings)
}

/// Empty diagnostics are valid; failed or malformed diagnostics are errors.
fn parse_preflight_result(output: &str, check: &PreflightCheck) -> Result<Vec<Finding>, String> {
    let value: serde_json::Value = serde_json::from_str(output).map_err(|e| e.to_string())?;
    let items = value
        .as_array()
        .ok_or("expected a JSON diagnostics array")?;
    let mut findings = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let msg = item
            .get(&check.message_field)
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                format!(
                    "diagnostic {index}: missing nonempty '{}'",
                    check.message_field
                )
            })?;
        let severity_text = match item.get(&check.severity_field) {
            None => check.default_severity.clone(),
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(serde_json::Value::Number(n)) => n.to_string(),
            Some(_) => return Err(format!("diagnostic {index}: invalid severity")),
        };
        if !matches!(
            severity_text.to_lowercase().as_str(),
            "error" | "1" | "warning" | "2" | "warn" | "info" | "3" | "information" | "hint" | "4"
        ) {
            return Err(format!(
                "diagnostic {index}: unknown severity '{severity_text}'"
            ));
        }
        let severity = parse_severity_str(&severity_text);
        let severity_name = match severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Info => "info",
            Severity::Hint => "hint",
        };
        let file = item
            .get(&check.file_field)
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let line = item
            .get(&check.line_field)
            .and_then(|v| v.as_u64())
            .unwrap_or(1) as u32;
        let column = item
            .get(&check.column_field)
            .and_then(|v| v.as_u64())
            .unwrap_or(1) as u32;
        let location = (!file.is_empty()).then(|| crate::types::Location {
            file: file.to_string(),
            line_start: line,
            line_end: line,
            column_start: column,
            column_end: column,
        });
        findings.push(Finding {
            id: uuid::Uuid::new_v4(),
            rule_id: format!("{}{}", check.rule_id_prefix, severity_name),
            severity,
            message: msg.to_string(),
            location,
            evidence: item.to_string().chars().take(200).collect(),
        });
    }
    Ok(findings)
}

/// Convert a string like "error", "warning", "info" into `Severity`.
/// Also accepts integer-string severities (e.g. "1" → error per LSP convention).
fn parse_severity_str(s: &str) -> Severity {
    match s.to_lowercase().as_str() {
        "error" | "1" => Severity::Error,
        "warning" | "2" | "warn" => Severity::Warning,
        "info" | "3" | "information" => Severity::Info,
        "hint" | "4" => Severity::Hint,
        _ => Severity::Warning,
    }
}

/// Format a human-readable summary of preflight findings.
fn format_preflight_summary(findings: &[Finding]) -> String {
    use std::fmt::Write;
    let mut buf = String::from("Preflight diagnostics found:\n");
    for f in findings {
        let loc = f
            .location
            .as_ref()
            .map(|l| format!("{}:{}", l.file, l.line_start))
            .unwrap_or_default();
        let _ = writeln!(
            buf,
            "  [{:?}][{}] {} — {}",
            f.severity, f.rule_id, f.message, loc
        );
    }
    buf.push_str("\nConsider these findings in your review.");
    buf
}

/// Detect if any registered tools provide LSP-like capabilities and return
/// a guidance hint for the agent.
///
/// Scans tool names for common LSP-related keywords. When found, injects
/// a short usage guide so the agent prioritizes semantic tools over text
/// grep for code understanding.
fn detect_lsp_tools(registry: &crate::tools::ToolRegistry) -> Option<String> {
    let defs = registry.list_definitions();
    let lsp_keywords = [
        "diagnostics",
        "hover",
        "references",
        "definition",
        "symbol",
        "lsp",
    ];
    let has_lsp_tool = defs.iter().any(|t| {
        let name = t.name.to_lowercase();
        lsp_keywords.iter().any(|kw| name.contains(kw))
    });

    if !has_lsp_tool {
        return None;
    }

    // Collect tool names for the user message.
    let mut tool_lines: Vec<String> = Vec::new();
    for t in &defs {
        let name_lower = t.name.to_lowercase();
        if lsp_keywords.iter().any(|kw| name_lower.contains(kw)) {
            tool_lines.push(format!("  - `{}` — {}", t.name, t.description));
        }
    }

    let tools_section = tool_lines.join("\n");
    Some(format!(
        r#"📐 LSP Code Intelligence Tools Available

The following language-server tools are at your disposal. Prefer them over
plain `grep`/`read_file` when you need semantic understanding of the code:

{tools_section}

When to use each tool:
- **diagnostics** — check for compile errors, type mismatches, lints
- **hover** — get type information and documentation for a symbol
- **definition** — jump to a symbol's definition
- **references** — find all usages of a symbol across the codebase
- **symbols** — list all symbols in a file or workspace

Use these tools to answer questions about code structure and correctness
before reaching for text-based searches."#,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Finding, GateAction, GateRule, Severity};
    use tempfile::TempDir;

    // For testing, we need to make the executor work with a mock provider.
    // Since the executor creates the provider internally, integration tests
    // would need a different approach (e.g., feature gate).
    // For now, test the rule + SARIF pipeline with mocked agent results.

    #[test]
    fn test_rule_violation_exit_1() {
        let findings = vec![Finding {
            id: uuid::Uuid::new_v4(),
            rule_id: "critical".into(),
            severity: Severity::Error,
            message: "Found critical issue".into(),
            location: None,
            evidence: "test".into(),
        }];
        let rules = vec![GateRule {
            rule_id: "critical".into(),
            description: "No critical".into(),
            min_severity: Severity::Error,
            max_findings: 0,
            action: GateAction::Fail,
            paths: vec![],
            exclude_paths: vec![],
        }];
        let result = RuleEngine::evaluate(&findings, &rules);
        assert_eq!(result.exit_code, 1);
    }

    #[test]
    fn test_clean_exit_0() {
        let result = RuleEngine::evaluate(&[], &[]);
        assert_eq!(result.exit_code, 0);
    }

    #[test]
    fn test_sarif_written() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("test.sarif");
        let findings = vec![Finding {
            id: uuid::Uuid::new_v4(),
            rule_id: "test".into(),
            severity: Severity::Warning,
            message: "Test warning".into(),
            location: None,
            evidence: "".into(),
        }];
        SarifFormatter::write_to_file(&findings, &path).unwrap();
        assert!(path.exists());
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("warning"));
    }

    #[test]
    fn test_archives_cleaned_on_exit_zero() {
        let tmp = TempDir::new().unwrap();
        let archives_dir = tmp.path().join(".clausura").join("archives");
        std::fs::create_dir_all(&archives_dir).unwrap();

        std::fs::write(archives_dir.join("context-dump-test-task-1.log"), "data1").unwrap();
        std::fs::write(archives_dir.join("context-dump-test-task-2.log"), "data2").unwrap();
        std::fs::write(archives_dir.join("run-test-task.events.jsonl"), "{}").unwrap();
        std::fs::write(archives_dir.join("some-other-file.txt"), "other").unwrap();

        cleanup_archives(tmp.path(), "test-task");

        assert!(!archives_dir.join("context-dump-test-task-1.log").exists());
        assert!(!archives_dir.join("context-dump-test-task-2.log").exists());
        assert!(!archives_dir.join("run-test-task.events.jsonl").exists());
        assert!(archives_dir.join("some-other-file.txt").exists());
        assert!(archives_dir.exists());
    }

    #[test]
    fn test_archives_preserved_on_exit_one() {
        let tmp = TempDir::new().unwrap();
        let archives_dir = tmp.path().join(".clausura").join("archives");
        std::fs::create_dir_all(&archives_dir).unwrap();

        std::fs::write(archives_dir.join("context-dump-other-task-1.log"), "data").unwrap();

        cleanup_archives(tmp.path(), "different-task-id");

        assert!(archives_dir.join("context-dump-other-task-1.log").exists());
    }

    #[test]
    fn test_incomplete_fail_policy_returns_exit_2_with_error() {
        let mut errors = Vec::new();
        let code = apply_incomplete_policy(
            0,
            Some(IncompleteReason::IterationLimit),
            OnIncompletePolicy::Fail,
            &mut errors,
        );
        assert_eq!(code, 2);
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0].contains("Agent run incomplete"),
            "got: {}",
            errors[0]
        );
        assert!(
            errors[0].contains("on_incomplete=fail"),
            "got: {}",
            errors[0]
        );
        assert!(
            errors[0].contains("incomplete_reason=iteration_limit"),
            "got: {}",
            errors[0]
        );
    }

    #[test]
    fn test_incomplete_pass_policy_keeps_gate_result() {
        let mut errors = Vec::new();
        assert_eq!(
            apply_incomplete_policy(
                0,
                Some(IncompleteReason::ContextLimit),
                OnIncompletePolicy::Pass,
                &mut errors
            ),
            0
        );
        assert_eq!(
            apply_incomplete_policy(
                1,
                Some(IncompleteReason::MalformedJson),
                OnIncompletePolicy::Pass,
                &mut errors
            ),
            1
        );
        assert!(errors.is_empty());
    }

    #[test]
    fn test_incomplete_fail_policy_error_outranks_violation() {
        // gate=1 + incomplete + Fail → 2: the run itself is untrustworthy,
        // so the runtime error takes precedence over the rule violation.
        let mut errors = Vec::new();
        let code = apply_incomplete_policy(
            1,
            Some(IncompleteReason::TokenCap),
            OnIncompletePolicy::Fail,
            &mut errors,
        );
        assert_eq!(code, 2);
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn test_complete_run_unchanged_by_policy() {
        let mut errors = Vec::new();
        assert_eq!(
            apply_incomplete_policy(0, None, OnIncompletePolicy::Fail, &mut errors),
            0
        );
        assert_eq!(
            apply_incomplete_policy(1, None, OnIncompletePolicy::Fail, &mut errors),
            1
        );
        assert_eq!(
            apply_incomplete_policy(0, None, OnIncompletePolicy::Pass, &mut errors),
            0
        );
        assert!(errors.is_empty());
    }

    #[test]
    fn test_write_run_summary_contents() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("summary.json");
        let findings = vec![Finding {
            id: uuid::Uuid::new_v4(),
            rule_id: "xss".into(),
            severity: Severity::Error,
            message: "reflected input".into(),
            location: None,
            evidence: "".into(),
        }];
        write_run_summary(
            &path,
            "task-1",
            RunStatus::Incomplete,
            Some(IncompleteReason::ContextLimit),
            &findings,
            2,
            &Usage {
                input_tokens: 10,
                output_tokens: 5,
                total_tokens: 15,
            },
            1234,
            None,
        );
        let content = std::fs::read_to_string(&path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(parsed["status"], "incomplete");
        assert_eq!(parsed["reason"], "context_limit");
        assert_eq!(parsed["findings_count"], 1);
        assert_eq!(parsed["exit_code"], 2);
        assert_eq!(parsed["token_usage"]["total_tokens"], 15);
        assert_eq!(parsed["duration_ms"], 1234);

        // Complete run: reason serializes to null, not a string.
        write_run_summary(
            &path,
            "task-1",
            RunStatus::Complete,
            None,
            &[],
            0,
            &Usage::default(),
            0,
            None,
        );
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed["status"], "complete");
        assert_eq!(parsed["reason"], serde_json::Value::Null);
    }

    // ── parse_preflight_result tests ────────────────────────────────────────

    #[test]
    fn test_parse_preflight_result_basic() {
        let check = PreflightCheck::default();
        let output = r#"[
            {"severity": "error", "message": "type mismatch", "file": "src/main.rs", "line": 42},
            {"severity": "warning", "message": "unused variable", "file": "src/lib.rs", "line": 10}
        ]"#;
        let findings = parse_preflight_result(output, &check).unwrap();
        assert_eq!(findings.len(), 2);

        assert_eq!(findings[0].severity, Severity::Error);
        assert!(findings[0].message.contains("type mismatch"));
        assert_eq!(findings[0].location.as_ref().unwrap().file, "src/main.rs");
        assert_eq!(findings[0].location.as_ref().unwrap().line_start, 42);
        assert!(findings[0].rule_id.starts_with("preflight-"));

        assert_eq!(findings[1].severity, Severity::Warning);
        assert!(findings[1].message.contains("unused variable"));
    }

    #[test]
    fn test_parse_preflight_result_empty() {
        let check = PreflightCheck::default();
        let findings = parse_preflight_result(r#"[]"#, &check).unwrap();
        assert!(findings.is_empty());
    }

    #[test]
    fn test_parse_preflight_result_non_json() {
        let check = PreflightCheck::default();
        assert!(parse_preflight_result("not json at all", &check).is_err());
    }

    #[test]
    fn test_parse_preflight_result_custom_fields() {
        let check = PreflightCheck {
            rule_id_prefix: "diag-".into(),
            severity_field: "s".into(),
            message_field: "m".into(),
            file_field: "path".into(),
            line_field: "ln".into(),
            ..Default::default()
        };
        let output = r#"[
            {"s": "error", "m": "E001: something wrong", "path": "a.rs", "ln": 1}
        ]"#;
        let findings = parse_preflight_result(output, &check).unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].severity, Severity::Error);
        assert!(findings[0].rule_id.starts_with("diag-"));
    }

    #[test]
    fn test_parse_severity_str() {
        assert_eq!(parse_severity_str("error"), Severity::Error);
        assert_eq!(parse_severity_str("ERROR"), Severity::Error);
        assert_eq!(parse_severity_str("1"), Severity::Error); // LSP convention
        assert_eq!(parse_severity_str("warning"), Severity::Warning);
        assert_eq!(parse_severity_str("2"), Severity::Warning);
        assert_eq!(parse_severity_str("warn"), Severity::Warning);
        assert_eq!(parse_severity_str("info"), Severity::Info);
        assert_eq!(parse_severity_str("3"), Severity::Info);
        assert_eq!(parse_severity_str("hint"), Severity::Hint);
        assert_eq!(parse_severity_str("4"), Severity::Hint);
        assert_eq!(parse_severity_str("unknown"), Severity::Warning); // fallback
    }

    #[test]
    fn test_format_preflight_summary() {
        let findings = vec![Finding {
            id: uuid::Uuid::new_v4(),
            rule_id: "test-err".into(),
            severity: Severity::Error,
            message: "Something failed".into(),
            location: Some(crate::types::Location {
                file: "src/main.rs".into(),
                line_start: 42,
                line_end: 42,
                column_start: 1,
                column_end: 1,
            }),
            evidence: "".into(),
        }];
        let summary = format_preflight_summary(&findings);
        assert!(summary.contains("Preflight diagnostics"));
        assert!(summary.contains("src/main.rs:42"));
        assert!(summary.contains("Something failed"));
    }

    #[test]
    fn test_detect_lsp_tools_no_lsp_tools_returns_none() {
        // Only built-in tools (read_file, git_diff, etc.) — no LSP hint.
        let tmp = TempDir::new().unwrap();
        let registry = default_tools(tmp.path().to_path_buf(), &[], 120, &[], None);
        let hint = detect_lsp_tools(&registry);
        assert!(hint.is_none(), "no LSP tools configured → no hint");
    }

    // ── sharded audit helpers ─────────────────────────────────────────────

    async fn git_cmd(root: &Path, args: &[&str]) {
        tokio::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_AUTHOR_DATE", "2024-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2024-01-01T00:00:00Z")
            .output()
            .await
            .unwrap();
    }

    /// A git repo with a base commit and a HEAD commit touching two files,
    /// one of which contains a route registration.
    async fn setup_repo_with_pr() -> (TempDir, std::path::PathBuf) {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        git_cmd(&root, &["init"]).await;
        git_cmd(&root, &["config", "user.email", "t@t.com"]).await;
        git_cmd(&root, &["config", "user.name", "T"]).await;
        std::fs::write(root.join("base.txt"), "base\n").unwrap();
        git_cmd(&root, &["add", "."]).await;
        git_cmd(&root, &["commit", "-m", "base"]).await;

        std::fs::write(
            root.join("router.ts"),
            "export const r = () => app.get(\"/users\", handler);\n",
        )
        .unwrap();
        std::fs::write(root.join("plain.txt"), "hello world\n").unwrap();
        git_cmd(&root, &["add", "."]).await;
        git_cmd(&root, &["commit", "-m", "change"]).await;
        (tmp, root)
    }

    fn sharding_cfg(base: &str) -> crate::types::ShardingConfig {
        crate::types::ShardingConfig {
            base: base.to_string(),
            paths: vec![],
            max_diff_bytes: 128 * 1024,
            max_files_per_shard: 8,
            max_splits: 3,
            context_lines: 20,
            per_shard: crate::types::ShardBudget::default(),
            on_shard_incomplete: crate::types::ShardIncompletePolicy::Bisect,
            risk_patterns: Default::default(),
            concurrency: 1,
        }
    }

    #[tokio::test]
    async fn test_collect_shard_plan_from_git() {
        let (_tmp, root) = setup_repo_with_pr().await;
        let (file_diffs, risk_hits, shards) = collect_shard_plan(&root, &sharding_cfg("HEAD~1"))
            .await
            .unwrap();

        let mut paths: Vec<&str> = file_diffs.iter().map(|f| f.path.as_str()).collect();
        paths.sort_unstable();
        assert_eq!(paths, vec!["plain.txt", "router.ts"]);
        assert!(file_diffs
            .iter()
            .all(|f| f.diff.contains("@@") && f.diff_bytes > 0));
        assert!(
            risk_hits
                .iter()
                .any(|h| h.file == "router.ts" && h.tag == "route"),
            "route registration must be flagged, got: {risk_hits:?}"
        );
        assert_eq!(shards.len(), 1, "small PR packs into one shard");
    }

    #[tokio::test]
    async fn test_collect_shard_plan_respects_path_filter() {
        let (_tmp, root) = setup_repo_with_pr().await;
        let mut cfg = sharding_cfg("HEAD~1");
        cfg.paths = vec!["router.ts".to_string()];
        let (file_diffs, _hits, _shards) = collect_shard_plan(&root, &cfg).await.unwrap();
        assert_eq!(file_diffs.len(), 1);
        assert_eq!(file_diffs[0].path, "router.ts");
    }

    #[tokio::test]
    async fn test_collect_shard_plan_invalid_base_is_error() {
        let (_tmp, root) = setup_repo_with_pr().await;
        assert!(collect_shard_plan(&root, &sharding_cfg("no-such-ref"))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_plan_sharding_preview_counts() {
        let (_tmp, root) = setup_repo_with_pr().await;
        let (files, _bytes, shards) = plan_sharding_preview(&root, &sharding_cfg("HEAD~1"))
            .await
            .unwrap();
        assert_eq!(files, 2);
        assert_eq!(shards, 1);
    }

    #[test]
    fn test_rate_limit_backoff_schedule() {
        use std::time::Duration;
        assert_eq!(rate_limit_backoff(0), Duration::from_secs(30));
        assert_eq!(rate_limit_backoff(1), Duration::from_secs(60));
        assert_eq!(rate_limit_backoff(2), Duration::from_secs(120));
        // Clamped so a miscounted retry counter cannot overflow the shift.
        assert_eq!(rate_limit_backoff(9), Duration::from_secs(30 << 4));
    }

    #[test]
    fn test_dedup_findings_across_shards() {
        let mk = |msg: &str, line: u32, evidence: &str| Finding {
            id: uuid::Uuid::new_v4(),
            rule_id: "xss".into(),
            severity: Severity::Error,
            message: msg.into(),
            location: Some(crate::types::Location {
                file: "a.ts".into(),
                line_start: line,
                line_end: line,
                column_start: 1,
                column_end: 1,
            }),
            evidence: evidence.into(),
        };
        // Exact duplicate and adjacent-line rephrasing collapse into one;
        // missing evidence is backfilled from the duplicate; distant line stays separate.
        let deduped = dedup_findings(vec![
            mk("innerHTML XSS", 10, ""),
            mk("DOM XSS via innerHTML", 11, "el.innerHTML = userInput"),
            mk("another XSS", 50, "doc.write(x)"),
        ]);
        assert_eq!(deduped.len(), 2);
        assert_eq!(deduped[0].evidence, "el.innerHTML = userInput");
        assert_eq!(deduped[1].location.as_ref().unwrap().line_start, 50);
    }

    #[test]
    fn test_shard_checkpoint_roundtrip() {
        let tmp = TempDir::new().unwrap();
        let entry = ShardCheckpointEntry {
            shard_key: "src/a.ts#120".into(),
            record: ShardRecord {
                shard: 1,
                files: vec!["src/a.ts".into()],
                status: "complete".into(),
                reason: None,
                findings: 1,
                tokens: 500,
                attempts: 1,
            },
            findings: vec![Finding {
                id: uuid::Uuid::new_v4(),
                rule_id: "sql-injection".into(),
                severity: Severity::Error,
                message: "SQLi".into(),
                location: None,
                evidence: "SELECT ...".into(),
            }],
            usage: Usage {
                input_tokens: 400,
                output_tokens: 100,
                total_tokens: 500,
            },
        };
        append_shard_checkpoint(tmp.path(), "task-1", &entry);
        let loaded = load_shard_checkpoints(tmp.path(), "task-1");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded["src/a.ts#120"].findings.len(), 1);
        clear_shard_checkpoint(tmp.path(), "task-1");
        assert!(load_shard_checkpoints(tmp.path(), "task-1").is_empty());
    }

    #[test]
    fn test_write_sharded_summary_contents() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("summary.json");
        let records = vec![ShardRecord {
            shard: 1,
            files: vec!["a.ts".into(), "b.ts".into()],
            status: "complete".into(),
            reason: None,
            findings: 2,
            tokens: 1000,
            attempts: 1,
        }];
        write_sharded_summary(
            &path,
            "task-x",
            RunStatus::Incomplete,
            Some("shard_incomplete"),
            &[],
            2,
            &Usage::default(),
            42,
            &records,
            None,
        );
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed["status"], "incomplete");
        assert_eq!(parsed["reason"], "shard_incomplete");
        assert_eq!(parsed["shards"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["shards"][0]["status"], "complete");
        assert_eq!(parsed["shards"][0]["findings"], 2);
        assert_eq!(parsed["shards"][0]["attempts"], 1);
    }
}
