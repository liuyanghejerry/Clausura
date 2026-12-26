use clausura_core::publish::{
    load_artifact_report, publish_review, PublishOptions, ReviewEventPolicy, ReviewPlatform,
};
use colored::*;
use std::io::{self, Write};
use std::path::PathBuf;

/// Publish review findings from SARIF / summary JSON as inline PR/MR comments
#[derive(clap::Args, Debug)]
pub struct PublishArgs {
    /// Path to SARIF v2.1.0 report produced by `clausura run`
    #[arg(long)]
    pub sarif: Option<PathBuf>,

    /// Path to summary JSON produced by `clausura run --summary`
    #[arg(long)]
    pub summary: Option<PathBuf>,

    /// Target platform: auto, github, or gitlab
    #[arg(long, default_value = "auto")]
    pub platform: String,

    /// Repository (`owner/repo` on GitHub; project ID or `group/project` on GitLab)
    #[arg(long)]
    pub repo: Option<String>,

    /// Pull request number (GitHub) or merge request IID (GitLab)
    #[arg(long)]
    pub pr: Option<u64>,

    /// API token (defaults to GITHUB_TOKEN / GH_TOKEN or GITLAB_TOKEN / GL_TOKEN)
    #[arg(long)]
    pub token: Option<String>,

    /// Base API URL override (e.g. GitHub Enterprise or self-hosted GitLab)
    #[arg(long)]
    pub api_url: Option<String>,

    /// Head commit SHA being reviewed
    #[arg(long)]
    pub commit: Option<String>,

    /// Base ref or SHA for local git diff fallback
    #[arg(long)]
    pub base: Option<String>,

    /// Workspace root directory
    #[arg(long)]
    pub workspace: Option<PathBuf>,

    /// Task name displayed in the overview comment header
    #[arg(long)]
    pub task_name: Option<String>,

    /// GitHub PR review event policy: comment (default), auto, request-changes, or approve
    #[arg(long)]
    pub review_event: Option<String>,

    /// Maximum number of new inline diff comments per run (excess stay in overview)
    #[arg(long, default_value_t = 30)]
    pub max_inline_comments: usize,

    /// Preview classification and print the rendered overview Markdown without HTTP calls
    #[arg(long)]
    pub dry_run: bool,
}

pub async fn execute(args: PublishArgs) -> i32 {
    let platform = match ReviewPlatform::parse(&args.platform) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{} {e}", "Error:".red().bold());
            return 3;
        }
    };
    let raw_event = args
        .review_event
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("CLAUSURA_REVIEW_EVENT")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_else(|| "comment".to_string());
    let event_policy = match ReviewEventPolicy::parse(&raw_event) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{} {e}", "Error:".red().bold());
            return 3;
        }
    };

    let workspace = args
        .workspace
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    let loaded = match load_artifact_report(
        args.sarif.as_deref(),
        args.summary.as_deref(),
        Some(&workspace),
    ) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{} {e}", "Error:".red().bold());
            return 3;
        }
    };
    let report = loaded.report;

    let task_name = args.task_name.unwrap_or_else(|| report.task_id.clone());

    let opts = PublishOptions {
        platform,
        repo: args.repo,
        pr_number: args.pr,
        token: args.token,
        api_url: args.api_url,
        commit_sha: args.commit,
        base_ref: args.base,
        workspace,
        task_name,
        event_policy,
        max_inline_comments: args.max_inline_comments,
        dry_run: args.dry_run,
        verdict_known: loaded.verdict_known,
    };

    match publish_review(&report, &opts).await {
        Ok(outcome) => {
            if args.dry_run {
                let _ = writeln!(io::stdout(), "{}", outcome.overview_markdown);
                eprintln!(
                    "{} Dry run: {} inline-eligible, {} fallback in overview",
                    "OK:".green().bold(),
                    outcome.posted_inline,
                    outcome.fallback_in_overview
                );
            } else {
                eprintln!(
                    "{} Published review ({:?}): {} new inline thread(s), {} existing skipped, {} resolved ({})",
                    "OK:".green().bold(),
                    outcome.platform.unwrap_or(clausura_core::publish::ResolvedPlatform::GitHub),
                    outcome.posted_inline,
                    outcome.skipped_existing,
                    outcome.resolved_stale,
                    if outcome.updated_overview {
                        "overview updated"
                    } else {
                        "overview created"
                    }
                );
            }
            0
        }
        Err(e) => {
            eprintln!("{} Failed to publish review: {e}", "Error:".red().bold());
            2
        }
    }
}
