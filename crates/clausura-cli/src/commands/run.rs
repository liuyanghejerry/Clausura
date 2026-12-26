use clausura_core::config::{Config, LogFormat};
use clausura_core::executor::execute_task;
use clausura_core::logging;
use clausura_core::publish::{publish_review, PublishOptions, ReviewEventPolicy, ReviewPlatform};
use colored::*;
use std::path::PathBuf;

/// Run a Clausura task
#[derive(clap::Args, Debug)]
pub struct RunArgs {
    /// Path to config file
    #[arg(short, long, default_value = ".clausura.yaml")]
    pub config: PathBuf,

    /// Override the model
    #[arg(long)]
    pub model: Option<String>,

    /// Override the vendor
    #[arg(long)]
    pub vendor: Option<String>,

    /// API key
    #[arg(long)]
    pub api_key: Option<String>,

    /// Token budget override
    #[arg(long)]
    pub token_budget: Option<u64>,

    /// Timeout in seconds
    #[arg(long)]
    pub timeout: Option<u64>,

    /// Max agent loop iterations
    #[arg(long)]
    pub max_iterations: Option<u32>,

    /// Per-command timeout for shell_exec in seconds
    #[arg(long)]
    pub shell_timeout: Option<u64>,

    /// Workspace root
    #[arg(long)]
    pub workspace: Option<PathBuf>,

    /// Review merge-base(BASE, HEAD)..HEAD; overrides sharding.base when sharding is enabled
    #[arg(long)]
    pub base: Option<String>,

    /// Output path for SARIF
    #[arg(long)]
    pub output: Option<PathBuf>,

    /// Optional path for the machine-readable run summary JSON
    /// (status, incomplete reason, findings count, token usage)
    #[arg(long)]
    pub summary: Option<PathBuf>,

    /// Optional path for a developer-friendly Markdown review report
    /// (suitable for GitHub Job Summaries or PR comments)
    #[arg(long)]
    pub markdown: Option<PathBuf>,

    /// Optional baseline JSON file; legacy findings matching this baseline are
    /// excluded from gating so only newly introduced findings block CI
    #[arg(long)]
    pub baseline: Option<PathBuf>,

    /// Write the run's findings as a baseline JSON file at this path
    #[arg(long)]
    pub write_baseline: Option<PathBuf>,

    /// Content-addressed shard cache directory (reuses unchanged shard results across commits)
    #[arg(long)]
    pub shard_cache_dir: Option<PathBuf>,

    /// Publish inline PR/MR review threads and update the overview comment after running
    #[arg(long)]
    pub publish_review: bool,

    /// Platform for --publish-review: auto, github, or gitlab
    #[arg(long, default_value = "auto")]
    pub review_platform: String,

    /// GitHub PR review event policy: comment (default), auto, request-changes, or approve
    #[arg(long)]
    pub review_event: Option<String>,

    /// Auth token for --publish-review (defaults to GITHUB_TOKEN or GITLAB_TOKEN)
    #[arg(long)]
    pub github_token: Option<String>,

    /// Resume from last checkpoint
    #[arg(long)]
    pub resume: bool,

    /// Log format (json or pretty)
    #[arg(long, default_value = "json")]
    pub log_format: String,

    /// Only validate config, don't run
    #[arg(long)]
    pub dry_run: bool,

    /// Validate config and exit
    #[arg(long)]
    pub validate_config: bool,
}

fn step(current: usize, total: usize, message: &str) {
    let progress = format!("[{}/{}]", current, total).bold();
    eprintln!("{} {}", progress, message);
}

pub async fn execute(args: RunArgs) -> i32 {
    let log_fmt = match args.log_format.as_str() {
        "pretty" => LogFormat::Pretty,
        _ => LogFormat::Json,
    };
    logging::init(&log_fmt);

    let total_steps: usize = if args.validate_config || args.dry_run {
        2
    } else {
        4
    };

    step(1, total_steps, "Loading configuration...");

    let workspace = args
        .workspace
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let output = args
        .output
        .clone()
        .unwrap_or_else(|| workspace.join("clausura-output.sarif"));

    let mut config = match Config::load(
        Some(args.config.as_path()),
        args.model.as_deref(),
        args.vendor.as_deref(),
        args.api_key.as_deref(),
        args.token_budget,
        args.timeout,
        args.max_iterations,
        args.shell_timeout,
        workspace,
        output,
        args.resume,
        log_fmt,
    ) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("{} Config error: {}", "Error:".red().bold(), e);
            eprintln!(
                "{} Check your config file and try again.",
                "Hint:".yellow().bold()
            );
            return 3;
        }
    };
    config.summary = args.summary;
    config.markdown = args.markdown;
    config.baseline = args.baseline;
    config.write_baseline = args.write_baseline;
    if let Some(dir) = args.shard_cache_dir {
        config.shard_cache_dir = Some(dir.clone());
        if let Some(sh) = &mut config.task.sharding {
            sh.cache_dir = Some(dir);
        }
    }

    let review_platform = match ReviewPlatform::parse(&args.review_platform) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{} {e}", "Error:".red().bold());
            return 3;
        }
    };
    let raw_review_event = args
        .review_event
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("CLAUSURA_REVIEW_EVENT")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_else(|| "comment".to_string());
    let review_event = match ReviewEventPolicy::parse(&raw_review_event) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{} {e}", "Error:".red().bold());
            return 3;
        }
    };

    if args.validate_config {
        step(2, total_steps, "Validating configuration...");
        eprintln!("{} Configuration is valid", "OK:".green().bold());
        return 0;
    }

    if let Some(base) = &args.base {
        match clausura_core::executor::resolve_review_range(&config.workspace, base).await {
            Ok(range) => {
                eprintln!("  Review range: {}..{}", range.0, range.1);
                if let Some(sharding) = &mut config.task.sharding {
                    sharding.base = range.0.clone();
                }
                config.review_range = Some(range);
            }
            Err(e) => {
                eprintln!("Error: Cannot resolve review base {base}: {e}. Fetch the base ref and full history before running.");
                return 2;
            }
        }
    }

    if args.dry_run {
        step(2, total_steps, "Planning execution...");
        eprintln!();
        eprintln!("{}", "Task Plan:".bold().underline());
        eprintln!("  {} {}", "Name:".bold(), config.task.name);
        eprintln!("  {} {}", "ID:".bold(), config.task.id);
        eprintln!("  {} {}", "Model:".bold(), config.task.model);
        eprintln!(
            "  {} {:?} ({})",
            "Vendor:".bold(),
            config.task.vendor.vendor_type,
            config.task.vendor.effective_base_url()
        );
        eprintln!("  {} {}", "Token budget:".bold(), config.task.token_budget);
        if let Some(max_output) = config.task.max_output_tokens {
            eprintln!(
                "  {} {}",
                "Max output tokens per response:".bold(),
                max_output
            );
        }
        if let Some(cap) = config.task.max_cost_usd {
            eprintln!("  Run budget: ${cap}");
        }
        if let Some(sharding) = config
            .task
            .sharding
            .as_ref()
            .filter(|s| s.mode != clausura_core::types::ShardingMode::Off)
        {
            if let Some(cap) = sharding.max_total_cost_usd {
                eprintln!("  Sharded run budget: ${cap}");
            }
            if let Some(cap) = sharding.per_shard.max_cost_usd {
                eprintln!("  Per-shard budget: ${cap}");
            }
        }
        // The configuration loader has already validated each active price.
        match clausura_core::pricing::describe(&config.task) {
            Ok(lines) => {
                for line in lines {
                    eprintln!("  {line}");
                }
            }
            Err(err) => {
                eprintln!("Error: {err}");
                return 3;
            }
        }
        if let Some(max_total) = config.task.max_total_tokens {
            eprintln!("  {} {}", "Max total tokens:".bold(), max_total);
        }
        eprintln!("  {} {}s", "Timeout:".bold(), config.task.timeout_secs);
        eprintln!(
            "  {} {}",
            "Max iterations:".bold(),
            config.task.max_iterations
        );
        eprintln!(
            "  {} {}",
            "Gating rules:".bold(),
            config.task.gating_rules.len()
        );
        if let Some(sharding) = &config.task.sharding {
            eprintln!("  {} enabled (base: {})", "Sharding:".bold(), sharding.base);
            match clausura_core::executor::plan_sharding_preview(&config.workspace, sharding).await
            {
                Ok((files, bytes, shards)) => {
                    eprintln!(
                        "    {} {} file(s), {} diff bytes, {} shard(s)",
                        "Plan:".bold(),
                        files,
                        bytes,
                        shards
                    );
                }
                Err(e) => {
                    eprintln!("    {} plan unavailable: {}", "Error:".red().bold(), e);
                    return 2;
                }
            }
        } else {
            // Oversized single-task budgets are how audits die quietly: the
            // agent reads everything, exhausts the budget, and produces no
            // findings. Nudge toward sharding.
            if config.task.token_budget >= 1_000_000 {
                eprintln!(
                    "  {} token_budget >= 1M without sharding — consider `sharding:` so each \
                     shard runs in a bounded context",
                    "Warning:".yellow().bold()
                );
            }
            if config.task.max_iterations >= 40 {
                eprintln!(
                    "  {} max_iterations >= 40 without sharding — the agent can loop for a long \
                     time before failing; prefer smaller shard budgets",
                    "Warning:".yellow().bold()
                );
            }
        }
        return 0;
    }

    step(2, total_steps, "Initializing agent...");
    step(3, total_steps, "Executing task...");
    eprintln!("  {}", config.task.name);

    let report = execute_task(&config).await;

    step(4, total_steps, "Processing results...");

    if report.status == clausura_core::types::RunStatus::Incomplete {
        eprintln!("{} Review incomplete", "Warning:".yellow().bold());
    } else if report.exit_code == 0 {
        eprintln!("{} Task completed successfully", "Success:".green().bold());
    } else {
        eprintln!("{} Task failed", "Error:".red().bold());
    }

    eprintln!(
        "  {} {} | {} {} | {} {} | {} {}ms",
        "Findings:".bold(),
        report.findings.len(),
        "Exit:".bold(),
        report.exit_code,
        "Tokens:".bold(),
        report.token_usage.total_tokens,
        "Duration:".bold(),
        report.duration_ms,
    );

    if let Some(cost) = report.cost_usd {
        eprintln!("  Estimated cost (reported usage): ${cost:.8}");
    }
    if report.status != clausura_core::types::RunStatus::Complete {
        eprintln!(
            "  {} {}{}",
            "Status:".bold(),
            match report.status {
                clausura_core::types::RunStatus::Incomplete => "incomplete",
                clausura_core::types::RunStatus::Error => "error",
                clausura_core::types::RunStatus::Complete => "complete",
                _ => "unknown",
            },
            report
                .incomplete_reason
                .map(|r| format!(" (incomplete_reason={})", r.as_str()))
                .unwrap_or_default()
        );
    }

    if !report.errors.is_empty() {
        for err in &report.errors {
            eprintln!("  {} {}", "Error:".red(), err);
        }
    }

    if args.publish_review {
        let pub_opts = PublishOptions {
            platform: review_platform,
            token: args.github_token,
            base_ref: args
                .base
                .clone()
                .or_else(|| config.review_range.as_ref().map(|(b, _)| b.clone())),
            commit_sha: config.review_range.as_ref().map(|(_, h)| h.clone()),
            workspace: config.workspace.clone(),
            task_name: config.task.name.clone(),
            event_policy: review_event,
            ..Default::default()
        };
        match publish_review(&report, &pub_opts).await {
            Ok(outcome) => {
                eprintln!(
                    "  {} {} new inline, {} existing skipped, {} resolved ({})",
                    "Published:".green().bold(),
                    outcome.posted_inline,
                    outcome.skipped_existing,
                    outcome.resolved_stale,
                    if outcome.updated_overview {
                        "overview updated"
                    } else if outcome.created_overview {
                        "overview created"
                    } else {
                        "dry-run"
                    }
                );
            }
            Err(err) => {
                eprintln!(
                    "  {} Failed to publish PR/MR review: {}",
                    "Warning:".yellow().bold(),
                    err
                );
            }
        }
    }

    report.exit_code as i32
}
