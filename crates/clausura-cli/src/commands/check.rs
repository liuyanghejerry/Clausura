use clausura_core::config::{Config, LogFormat};
use clausura_core::executor::{execute_task_with_options, ExecutionOptions};
use clausura_core::logging;
use clausura_core::markdown::MarkdownFormatter;
use clausura_core::suppression::read_source_lines_with_mode;
use clausura_core::types::{ExecutionReport, Finding, GateAction, RunStatus, Severity, Usage};
use colored::*;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Interactive local review for working-tree, staged, or branch changes
#[derive(clap::Args, Debug)]
pub struct CheckArgs {
    /// Path to config file
    #[arg(short, long, default_value = ".clausura.yaml")]
    pub config: PathBuf,

    /// Review staged changes only (`git diff --cached`)
    #[arg(long, conflicts_with = "base")]
    pub staged: bool,

    /// Review committed changes in merge-base(BASE, HEAD)..HEAD
    #[arg(long)]
    pub base: Option<String>,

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

    /// Workspace root
    #[arg(long)]
    pub workspace: Option<PathBuf>,

    /// Optional baseline JSON file to filter legacy findings
    #[arg(long)]
    pub baseline: Option<PathBuf>,

    /// Optional SARIF output file (omitted by default so worktree stays clean)
    #[arg(long)]
    pub output: Option<PathBuf>,

    /// Output format: text (default), markdown, or json
    #[arg(long, default_value = "text")]
    pub format: String,

    /// Show detailed agent loop progress logs
    #[arg(short, long)]
    pub verbose: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputFormat {
    Text,
    Markdown,
    Json,
}

impl OutputFormat {
    fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "text" | "pretty" | "tty" => Ok(Self::Text),
            "markdown" | "md" => Ok(Self::Markdown),
            "json" => Ok(Self::Json),
            other => Err(format!(
                "Invalid --format '{other}' (expected: text, markdown, json)"
            )),
        }
    }
}

pub async fn execute(args: CheckArgs) -> i32 {
    let out_fmt = match OutputFormat::parse(&args.format) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("{} {e}", "Error:".red().bold());
            return 3;
        }
    };

    let default_log_level = if args.verbose { "info" } else { "warn" };
    logging::init_with_default_level(&LogFormat::Pretty, default_log_level);

    let workspace = args
        .workspace
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());

    let skip_sarif = args.output.is_none();
    let sarif_path = args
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
        None,
        workspace.clone(),
        sarif_path,
        false,
        LogFormat::Pretty,
    ) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("{} Config error: {e}", "Error:".red().bold());
            return 3;
        }
    };
    config.baseline = args.baseline;

    // Working-tree and `--staged` checks inspect uncommitted local edits, so
    // committed-range sharding configured in `.clausura.yaml` must stay disabled
    // unless `--base <REF>` was explicitly passed.
    if args.base.is_none() {
        config.task.sharding = None;
    }

    // Fast pre-check for `--staged`: when the git index has zero staged changes,
    // finish cleanly without burning model tokens (ideal for git pre-commit hooks)
    // while still emitting valid output in the requested `--format`.
    if args.staged && staged_diff_is_empty(&workspace) {
        eprintln!(
            "{} No staged changes in index (`git diff --cached` is empty).",
            "✓ Passed".green().bold()
        );
        let clean_report = ExecutionReport {
            task_id: config.task.id.clone(),
            exit_code: 0,
            findings: Vec::new(),
            cost_usd: Some(0.0),
            token_usage: Usage::default(),
            duration_ms: 0,
            snapshot_id: None,
            errors: Vec::new(),
            violations: Vec::new(),
            status: RunStatus::Complete,
            incomplete_reason: None,
            verification: None,
        };
        emit_check_output(out_fmt, &clean_report, &config.task.name, &workspace, true);
        return 0;
    }

    let scope_desc = if args.staged {
        "staged changes (`git diff --cached`)".to_string()
    } else if let Some(ref base) = args.base {
        match clausura_core::executor::resolve_review_range(&config.workspace, base).await {
            Ok(range) => {
                let desc = format!(
                    "{base} ({}..{})",
                    &range.0[..range.0.len().min(7)],
                    &range.1[..range.1.len().min(7)]
                );
                if let Some(sharding) = &mut config.task.sharding {
                    sharding.base = range.0.clone();
                }
                config.review_range = Some(range);
                desc
            }
            Err(e) => {
                eprintln!(
                    "{} Cannot resolve review base {base}: {e}",
                    "Error:".red().bold()
                );
                return 2;
            }
        }
    } else {
        "working tree".to_string()
    };

    eprintln!(
        "{} Checking {} with {} ({})...",
        "→".cyan().bold(),
        scope_desc.bold(),
        config.task.name.bold(),
        config.task.model.dimmed()
    );

    let report = execute_task_with_options(
        &config,
        ExecutionOptions {
            preserve_archives: false,
            skip_sarif_output: skip_sarif,
            staged_only: args.staged,
            ..Default::default()
        },
    )
    .await;

    emit_check_output(out_fmt, &report, &config.task.name, &workspace, args.staged);

    report.exit_code as i32
}

fn emit_check_output(
    out_fmt: OutputFormat,
    report: &ExecutionReport,
    task_name: &str,
    workspace: &Path,
    staged_only: bool,
) {
    match out_fmt {
        OutputFormat::Text => {
            let rendered = render_terminal_report(report, task_name, workspace, staged_only);
            let _ = write!(io::stdout(), "{rendered}");
        }
        OutputFormat::Markdown => {
            let md = MarkdownFormatter::render(report, task_name);
            let _ = write!(io::stdout(), "{md}");
        }
        OutputFormat::Json => {
            let payload = serde_json::json!({
                "task_id": report.task_id,
                "status": report.status,
                "incomplete_reason": report.incomplete_reason,
                "exit_code": report.exit_code,
                "findings_count": report.findings.len(),
                "findings": report.findings,
                "violations": report.violations,
                "token_usage": report.token_usage,
                "cost_usd": report.cost_usd,
                "duration_ms": report.duration_ms,
                "errors": report.errors,
            });
            if let Ok(s) = serde_json::to_string_pretty(&payload) {
                let _ = writeln!(io::stdout(), "{s}");
            }
        }
    }
}

fn staged_diff_is_empty(workspace: &Path) -> bool {
    let Ok(out) = Command::new("git")
        .current_dir(workspace)
        .args(["diff", "--cached", "--no-ext-diff"])
        .output()
    else {
        return false;
    };
    out.status.success() && out.stdout.iter().all(|b| b.is_ascii_whitespace())
}

pub fn render_terminal_report(
    report: &ExecutionReport,
    task_name: &str,
    workspace: &Path,
    staged_only: bool,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out);

    let headline = match report.status {
        RunStatus::Complete if report.exit_code == 0 => {
            format!(
                "{} {}",
                "✓ Passed".green().bold(),
                format!("({task_name})").dimmed()
            )
        }
        RunStatus::Complete if report.exit_code == 1 => {
            format!(
                "{} {}",
                "✗ Gate violated".red().bold(),
                format!("({task_name})").dimmed()
            )
        }
        RunStatus::Incomplete => {
            let why = report
                .incomplete_reason
                .map(|r| format!(": {}", r.as_str()))
                .unwrap_or_default();
            format!(
                "{} {}",
                format!("⚠ Review incomplete{why}").yellow().bold(),
                format!("({task_name})").dimmed()
            )
        }
        _ => format!(
            "{} {}",
            "✗ Execution error".red().bold(),
            format!("({task_name})").dimmed()
        ),
    };
    let _ = writeln!(out, "{headline}");

    let cost_segment = report
        .cost_usd
        .map(|c| format!(" · ${c:.4}"))
        .unwrap_or_default();
    let _ = writeln!(
        out,
        "  {} finding(s) · {} violation(s) · {} tokens{} · {:.1}s",
        report.findings.len(),
        report.violations.len(),
        report.token_usage.total_tokens,
        cost_segment,
        report.duration_ms as f64 / 1000.0
    );

    if !report.violations.is_empty() {
        let _ = writeln!(out);
        for v in &report.violations {
            let badge = match v.action {
                GateAction::Fail => "FAIL".red().bold(),
                GateAction::Warn => "WARN".yellow().bold(),
                GateAction::Ignore => "SKIP".dimmed(),
                _ => "INFO".dimmed(),
            };
            let _ = writeln!(
                out,
                "  [{badge}] rule `{}`: {} found (max {}) — {}",
                v.rule_id.bold(),
                v.actual_count,
                v.max_allowed,
                v.description
            );
        }
    }

    if !report.findings.is_empty() {
        let mut file_cache: HashMap<String, Option<Vec<String>>> = HashMap::new();
        let canonical_root = workspace
            .canonicalize()
            .unwrap_or_else(|_| workspace.to_path_buf());

        let mut sorted: Vec<&Finding> = report.findings.iter().collect();
        sorted.sort_by_key(|a| std::cmp::Reverse(severity_rank(&a.severity)));

        let _ = writeln!(out);
        for f in sorted {
            let sev_badge = match f.severity {
                Severity::Error => "ERROR".red().bold(),
                Severity::Warning => "WARN ".yellow().bold(),
                Severity::Info => "INFO ".cyan().bold(),
                Severity::Hint => "HINT ".dimmed(),
                _ => "NOTE ".dimmed(),
            };
            let loc_str = f
                .location
                .as_ref()
                .map(|l| {
                    if l.line_start > 0 && l.line_end > l.line_start {
                        format!("{}:{}-{}", l.file, l.line_start, l.line_end)
                    } else if l.line_start > 0 {
                        format!("{}:{}", l.file, l.line_start)
                    } else {
                        l.file.clone()
                    }
                })
                .unwrap_or_else(|| "(repository)".into());

            let _ = writeln!(
                out,
                "  {} {}  {}",
                sev_badge,
                f.rule_id.bold(),
                loc_str.underline()
            );
            for line in f.message.trim().lines() {
                let _ = writeln!(out, "        {line}");
            }

            if let (Some(loc), Some(suggestion)) = (&f.location, &f.suggestion) {
                if loc.line_start >= 1 && !suggestion.trim().is_empty() {
                    let rel = loc.file.trim().trim_start_matches("./").replace('\\', "/");
                    let lines_opt = file_cache.entry(rel).or_insert_with(|| {
                        read_source_lines_with_mode(
                            workspace,
                            &canonical_root,
                            &loc.file,
                            staged_only,
                        )
                    });

                    let _ = writeln!(out, "        {}", "Suggested fix:".dimmed());
                    if let Some(lines) = lines_opt {
                        let start = (loc.line_start as usize).saturating_sub(1);
                        let end = (loc.line_end.max(loc.line_start) as usize).min(lines.len());
                        for (offset, orig_line) in lines[start..end].iter().enumerate() {
                            let ln = loc.line_start as usize + offset;
                            let removed = format!("- {ln:>4} │ {orig_line}");
                            let _ = writeln!(out, "        {}", removed.red());
                        }
                    }
                    for repl_line in suggestion.lines() {
                        let added = format!("+      │ {repl_line}");
                        let _ = writeln!(out, "        {}", added.green());
                    }
                }
            } else if !f.evidence.trim().is_empty() {
                let preview: String = f.evidence.trim().chars().take(180).collect();
                let _ = writeln!(
                    out,
                    "        {}",
                    format!("│ {}", preview.replace('\n', " ")).dimmed()
                );
            }
            let _ = writeln!(out);
        }
    }

    if !report.errors.is_empty() {
        let _ = writeln!(out);
        for err in &report.errors {
            let _ = writeln!(out, "  {} {err}", "Error:".red().bold());
        }
    }

    out
}

fn severity_rank(s: &Severity) -> u8 {
    match s {
        Severity::Hint => 0,
        Severity::Info => 1,
        Severity::Warning => 2,
        Severity::Error => 3,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clausura_core::types::{Location, RuleViolation};
    use std::fs;
    use uuid::Uuid;

    #[test]
    fn test_render_terminal_report_shows_diff_suggestion_and_violations() {
        colored::control::set_override(false);
        let tmp = tempfile::TempDir::new().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("db.rs"),
            "fn f(id: &str) {\n    let q = format!(\"SELECT {}\", id);\n}\n",
        )
        .unwrap();

        let report = ExecutionReport {
            task_id: "sec".into(),
            exit_code: 1,
            findings: vec![Finding {
                id: Uuid::new_v4(),
                rule_id: "sql-injection".into(),
                severity: Severity::Error,
                message: "Use bound parameter instead of format!".into(),
                location: Some(Location {
                    file: "src/db.rs".into(),
                    line_start: 2,
                    line_end: 2,
                    column_start: 1,
                    column_end: 1,
                }),
                evidence: "format!(\"SELECT {}\", id)".into(),
                suggestion: Some("    let q = query(\"SELECT $1\", &[&id]);".into()),
            }],
            cost_usd: Some(0.0042),
            token_usage: Usage {
                input_tokens: 1000,
                output_tokens: 200,
                total_tokens: 1200,
            },
            duration_ms: 2100,
            snapshot_id: None,
            errors: vec![],
            violations: vec![RuleViolation {
                rule_id: "sql-injection".into(),
                description: "No SQLi".into(),
                actual_count: 1,
                max_allowed: 0,
                action: GateAction::Fail,
            }],
            status: RunStatus::Complete,
            incomplete_reason: None,
            verification: None,
        };

        let text = render_terminal_report(&report, "rust-review", tmp.path(), false);
        assert!(text.contains("Gate violated"));
        assert!(text.contains("sql-injection"));
        assert!(text.contains("src/db.rs:2"));
        assert!(text.contains("-    2 │     let q = format!(\"SELECT {}\", id);"));
        assert!(text.contains("+      │     let q = query(\"SELECT $1\", &[&id]);"));
    }
}
