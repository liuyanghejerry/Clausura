//! Native Pull Request / Merge Request inline review publisher.
//!
//! Publishes Clausura review results to **GitHub Pull Requests** (inline Pull
//! Request Review threads with one-click ```` ```suggestion ```` blocks +
//! idempotent top-level overview comment) and **GitLab Merge Requests**
//! (inline Merge Request Discussions with ```` ```suggestion:-N+0 ```` blocks +
//! idempotent overview note).
//!
//! Key guarantees:
//! - **Diff-hunk safety**: inline comments and multi-line suggestions are
//!   anchored strictly when target lines lie inside a single unified diff hunk
//!   on the new (`RIGHT`) side. Findings outside diff hunks (e.g. file-level
//!   issues or 1-hop unchanged callers) are automatically surfaced in the
//!   top-level overview comment so nothing is dropped or triggers HTTP 422.
//! - **Cross-push idempotency**: inline comments carry a hidden fingerprint
//!   marker (`<!-- clausura-finding:<fp> -->`). Re-runs skip already-active
//!   fingerprints instead of spamming duplicate threads, and mark disappeared
//!   fingerprints resolved *only* when the run completed cleanly
//!   (`RunStatus::Complete`).
//! - **Deterministic gate separation**: defaults to `COMMENT` review events so
//!   CI status checks remain the sole merge gate and `GITHUB_TOKEN` self-review
//!   restrictions never block report delivery.

use crate::ci::{self, CiProvider};
use crate::markdown::{fenced_code_block, PR_COMMENT_MARKER};
use crate::sarif::SarifFormatter;
use crate::suppression::{finding_fingerprint, sanitize_finding_suggestions};
use crate::types::{
    ExecutionReport, Finding, GateAction, IncompleteReason, RuleViolation, RunStatus, Severity,
    Usage, VerificationSummary,
};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Marker prefix embedded in inline review comments for cross-push deduplication.
pub const INLINE_FINDING_MARKER_PREFIX: &str = "<!-- clausura-finding:";
/// Marker prefix scoping an inline review thread to a specific Clausura task name
/// so parallel Clausura jobs on the same PR/MR never deduplicate against or
/// auto-resolve each other's threads.
pub const INLINE_TASK_MARKER_PREFIX: &str = "<!-- clausura-task:";
/// Marker prefix scoping a top-level overview comment to a specific Clausura task
/// name so parallel Clausura jobs on the same PR/MR maintain separate summaries.
pub const OVERVIEW_TASK_MARKER_PREFIX: &str = "<!-- clausura-review-task:";
/// Marker embedded when Clausura marks a previously reported inline comment resolved.
pub const INLINE_RESOLVED_MARKER: &str = "<!-- clausura-resolved -->";

/// Normalize a free-form task name into a safe HTML-comment slug (lowercase
/// `[a-z0-9._/]`, single `-` separators, never containing `--` so `-->` cannot
/// appear prematurely inside HTML comment markers).
pub fn normalize_task_slug(task_name: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in task_name.trim().chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '/') {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "default".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Target code-hosting platform for review publishing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewPlatform {
    #[default]
    Auto,
    GitHub,
    GitLab,
}

impl ReviewPlatform {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Self::Auto),
            "github" | "gh" => Ok(Self::GitHub),
            "gitlab" | "gl" => Ok(Self::GitLab),
            other => Err(format!(
                "Unsupported review platform '{other}' (expected: auto, github, gitlab)"
            )),
        }
    }

    pub fn resolve(self) -> Result<ResolvedPlatform, String> {
        match self {
            Self::GitHub => Ok(ResolvedPlatform::GitHub),
            Self::GitLab => Ok(ResolvedPlatform::GitLab),
            Self::Auto => match ci::detect() {
                CiProvider::GitHubActions => Ok(ResolvedPlatform::GitHub),
                CiProvider::GitLabCi => Ok(ResolvedPlatform::GitLab),
                _ => {
                    if std::env::var("GITHUB_REPOSITORY").is_ok()
                        || std::env::var("GITHUB_EVENT_PATH").is_ok()
                    {
                        Ok(ResolvedPlatform::GitHub)
                    } else if std::env::var("CI_MERGE_REQUEST_IID").is_ok()
                        || std::env::var("CI_PROJECT_ID").is_ok()
                    {
                        Ok(ResolvedPlatform::GitLab)
                    } else {
                        Err("Could not auto-detect GitHub or GitLab environment; pass --platform github|gitlab".into())
                    }
                }
            },
        }
    }
}

/// Concrete resolved platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolvedPlatform {
    GitHub,
    GitLab,
}

/// Policy controlling the GitHub Pull Request Review `event` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewEventPolicy {
    /// Always submit `COMMENT` reviews; let the CI status check gate merging.
    #[default]
    Comment,
    /// `REQUEST_CHANGES` on gate failure (exit 1), `APPROVE` on clean pass (exit 0),
    /// `COMMENT` on incomplete/error (exit >= 2), with automatic fallback to `COMMENT`
    /// if the platform rejects self-approval / self-request-changes.
    Auto,
    /// Explicitly submit `REQUEST_CHANGES` when findings/violations exist, else `COMMENT`.
    RequestChanges,
    /// Explicitly submit `APPROVE`.
    Approve,
}

impl ReviewEventPolicy {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "comment" => Ok(Self::Comment),
            "auto" => Ok(Self::Auto),
            "request_changes" | "request-changes" => Ok(Self::RequestChanges),
            "approve" => Ok(Self::Approve),
            other => Err(format!(
                "Invalid review event policy '{other}' (expected: comment, auto, request-changes, approve)"
            )),
        }
    }

    pub fn github_event(self, report: &ExecutionReport) -> &'static str {
        match self {
            Self::Comment => "COMMENT",
            Self::Auto => {
                if report.exit_code == 1 {
                    "REQUEST_CHANGES"
                } else if report.exit_code == 0 && report.status == RunStatus::Complete {
                    "APPROVE"
                } else {
                    "COMMENT"
                }
            }
            Self::RequestChanges => {
                if report.exit_code == 1 || !report.findings.is_empty() {
                    "REQUEST_CHANGES"
                } else {
                    "COMMENT"
                }
            }
            Self::Approve => "APPROVE",
        }
    }
}

/// Configuration for publishing a review to GitHub or GitLab.
#[derive(Debug, Clone)]
pub struct PublishOptions {
    pub platform: ReviewPlatform,
    /// `owner/repo` on GitHub; project ID or `namespace/project` path on GitLab.
    pub repo: Option<String>,
    /// Pull request number (GitHub) or merge request IID (GitLab).
    pub pr_number: Option<u64>,
    /// Auth token (defaults to `GITHUB_TOKEN`/`GH_TOKEN` or `GITLAB_TOKEN`/`GL_TOKEN`).
    pub token: Option<String>,
    /// Base API URL override (defaults to `GITHUB_API_URL` or `CI_API_V4_URL`).
    pub api_url: Option<String>,
    /// Head commit SHA being reviewed.
    pub commit_sha: Option<String>,
    /// Base commit/ref for local git diff fallback.
    pub base_ref: Option<String>,
    /// Local workspace path (used for local `git diff` fallback and suggestion validation).
    pub workspace: PathBuf,
    /// Task display name for the overview header.
    pub task_name: String,
    /// GitHub review event policy.
    pub event_policy: ReviewEventPolicy,
    /// Cap on inline comments posted in a single run (excess findings stay in overview).
    pub max_inline_comments: usize,
    /// Prepare and classify all comments locally without making HTTP calls.
    pub dry_run: bool,
    /// Whether the report carries an authoritative gate verdict (`exit_code`).
    /// False only when publishing a bare external/legacy SARIF without `--summary`
    /// and without `runs[0].properties.clausura.exitCode`.
    pub verdict_known: bool,
}

impl Default for PublishOptions {
    fn default() -> Self {
        Self {
            platform: ReviewPlatform::Auto,
            repo: None,
            pr_number: None,
            token: None,
            api_url: None,
            commit_sha: None,
            base_ref: None,
            workspace: PathBuf::from("."),
            task_name: "code-review".into(),
            event_policy: ReviewEventPolicy::Comment,
            max_inline_comments: 30,
            dry_run: false,
            verdict_known: true,
        }
    }
}

/// Result metrics returned after publishing (or dry-running) a review.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishOutcome {
    pub platform: Option<ResolvedPlatform>,
    pub posted_inline: usize,
    pub skipped_existing: usize,
    pub resolved_stale: usize,
    pub fallback_in_overview: usize,
    pub updated_overview: bool,
    pub created_overview: bool,
    pub overview_markdown: String,
}

// ---------------------------------------------------------------------------
// Unified diff hunk line mapping
// ---------------------------------------------------------------------------

/// Inclusive 1-indexed line range on the new (`RIGHT`) side of a single diff hunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HunkRange {
    pub new_start: u32,
    pub new_end: u32,
}

#[derive(Debug, Clone, Default)]
struct FileDiffInfo {
    old_path: String,
    hunks: Vec<HunkRange>,
    /// Maps 1-indexed `new_line` -> 1-indexed `old_line` for unchanged context
    /// lines (`' '`) inside diff hunks. Added lines (`'+'`) are omitted.
    context_old_lines: HashMap<u32, u32>,
}

/// Maps normalized workspace-relative file paths to commentable new-file hunk
/// ranges, original `old_path` (for renames), and context-line `old_line` coordinates.
#[derive(Debug, Clone, Default)]
pub struct DiffLineMap {
    files: HashMap<String, FileDiffInfo>,
}

/// How an inline finding maps onto the PR/MR diff hunks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InlineAnchor {
    /// Both `start_line` and `end_line` lie inside the same diff hunk.
    /// Full multi-line thread + 1-click `suggestion` block is safe.
    FullSpan { start_line: u32, end_line: u32 },
    /// Only `end_line` lies inside a diff hunk (`start_line` began above the hunk).
    /// Anchor a single-line comment at `end_line`; do NOT emit a 1-click `suggestion`
    /// block because applying it would only replace `end_line` instead of the full span.
    EndLineOnly {
        end_line: u32,
        orig_start: u32,
        orig_end: u32,
    },
}

impl DiffLineMap {
    /// Parse a unified diff (`git diff`) into per-file new-side hunk line ranges,
    /// preserving `old_path` across renames and `(old_line, new_line)` pairs for
    /// unchanged context lines required by GitLab MR Discussions.
    pub fn from_unified_diff(diff: &str) -> Self {
        let mut files: HashMap<String, FileDiffInfo> = HashMap::new();
        let mut current_file: Option<String> = None;
        let mut pending_old_path: Option<String> = None;
        let mut cur_old: u32 = 0;
        let mut cur_new: u32 = 0;
        let mut rem_old: u32 = 0;
        let mut rem_new: u32 = 0;

        for line in diff.lines() {
            if rem_old > 0 || rem_new > 0 {
                if let Some(rest) = line.strip_prefix('\\') {
                    let _ = rest;
                    continue;
                }
                if line.starts_with('+') && rem_new > 0 {
                    cur_new += 1;
                    rem_new -= 1;
                    continue;
                }
                if line.starts_with('-') && rem_old > 0 {
                    cur_old += 1;
                    rem_old -= 1;
                    continue;
                }
                if line.starts_with(' ') && rem_old > 0 && rem_new > 0 {
                    if let Some(ref file) = current_file {
                        if let Some(info) = files.get_mut(file) {
                            info.context_old_lines.insert(cur_new, cur_old);
                        }
                    }
                    cur_old += 1;
                    cur_new += 1;
                    rem_old -= 1;
                    rem_new -= 1;
                    continue;
                }
                // Unexpected termination of hunk body; fall through to header checks.
                rem_old = 0;
                rem_new = 0;
            }

            if let Some(rest) = line.strip_prefix("diff --git ") {
                let (old_opt, new_opt) = parse_diff_git_paths(rest);
                pending_old_path = old_opt;
                current_file = new_opt;
                if let Some(ref new_p) = current_file {
                    let old_p = pending_old_path.clone().unwrap_or_else(|| new_p.clone());
                    files
                        .entry(new_p.clone())
                        .and_modify(|info| info.old_path = old_p.clone())
                        .or_insert_with(|| FileDiffInfo {
                            old_path: old_p,
                            ..Default::default()
                        });
                }
                continue;
            }
            if let Some(minus_path) = line.strip_prefix("--- ") {
                let trimmed = minus_path.trim();
                if trimmed == "/dev/null" {
                    pending_old_path = None;
                } else {
                    let clean = trimmed.strip_prefix("a/").unwrap_or(trimmed);
                    pending_old_path = Some(normalize_repo_path(clean));
                }
                continue;
            }
            if let Some(plus_path) = line.strip_prefix("+++ ") {
                let trimmed = plus_path.trim();
                if trimmed == "/dev/null" {
                    // Deleted file has no RIGHT-side lines.
                    current_file = None;
                } else {
                    let clean = trimmed.strip_prefix("b/").unwrap_or(trimmed);
                    let new_p = normalize_repo_path(clean);
                    let old_p = pending_old_path.clone().unwrap_or_else(|| new_p.clone());
                    files
                        .entry(new_p.clone())
                        .and_modify(|info| info.old_path = old_p.clone())
                        .or_insert_with(|| FileDiffInfo {
                            old_path: old_p,
                            ..Default::default()
                        });
                    current_file = Some(new_p);
                }
                continue;
            }
            if line.starts_with("@@ ") {
                if let (Some(ref file), Some((old_s, old_c, new_s, new_c))) =
                    (&current_file, parse_hunk_coords(line))
                {
                    if new_c > 0 && new_s > 0 {
                        let range = HunkRange {
                            new_start: new_s,
                            new_end: new_s.saturating_add(new_c - 1),
                        };
                        let old_p = pending_old_path.clone().unwrap_or_else(|| file.clone());
                        files
                            .entry(file.clone())
                            .or_insert_with(|| FileDiffInfo {
                                old_path: old_p,
                                ..Default::default()
                            })
                            .hunks
                            .push(range);
                    }
                    cur_old = old_s;
                    cur_new = new_s;
                    rem_old = old_c;
                    rem_new = new_c;
                }
            }
        }

        Self { files }
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Return `(old_path, Option<old_line>)` for a GitLab MR Discussion position
    /// at `new_line` in `file`. `old_line` is `Some` for unchanged context lines
    /// and `None` for newly added (`+`) lines.
    pub fn gitlab_position(&self, file: &str, new_line: u32) -> (String, Option<u32>) {
        let norm = normalize_repo_path(file);
        match self.files.get(&norm) {
            Some(info) => (
                info.old_path.clone(),
                info.context_old_lines.get(&new_line).copied(),
            ),
            None => (norm, None),
        }
    }

    /// Determine whether and how `[line_start..=line_end]` in `file` can be
    /// anchored as an inline diff review comment on the `RIGHT` side.
    pub fn classify(&self, file: &str, line_start: u32, line_end: u32) -> Option<InlineAnchor> {
        if line_start == 0 {
            return None;
        }
        let end = line_end.max(line_start);
        let norm = normalize_repo_path(file);
        let hunks = &self.files.get(&norm)?.hunks;

        // Prefer a hunk containing the full [line_start..=end] span.
        if hunks
            .iter()
            .any(|h| line_start >= h.new_start && end <= h.new_end)
        {
            return Some(InlineAnchor::FullSpan {
                start_line: line_start,
                end_line: end,
            });
        }

        // Fallback: `end` is inside a hunk, though `line_start` started earlier.
        if hunks.iter().any(|h| end >= h.new_start && end <= h.new_end) {
            return Some(InlineAnchor::EndLineOnly {
                end_line: end,
                orig_start: line_start,
                orig_end: end,
            });
        }

        None
    }
}

fn normalize_repo_path(path: &str) -> String {
    path.trim()
        .trim_start_matches("./")
        .trim_start_matches('/')
        .replace('\\', "/")
}

fn parse_diff_git_paths(rest: &str) -> (Option<String>, Option<String>) {
    // Format: `a/foo/bar.rs b/foo/bar.rs`
    let Some((a_part, b_part)) = rest.rsplit_once(" b/") else {
        return (None, None);
    };
    let a_trimmed = a_part.trim().trim_matches('"');
    let a_clean = a_trimmed.strip_prefix("a/").unwrap_or(a_trimmed);
    let old_p = (!a_clean.is_empty()).then(|| normalize_repo_path(a_clean));
    let new_p = Some(normalize_repo_path(b_part.trim().trim_matches('"')));
    (old_p, new_p)
}

fn parse_hunk_coords(header: &str) -> Option<(u32, u32, u32, u32)> {
    // Format: `@@ -old_start[,old_count] +new_start[,new_count] @@ ...`
    let after_at = header.strip_prefix("@@ ")?;
    let (coords, _) = after_at.split_once(" @@")?;
    let minus_part = coords.split_whitespace().find(|t| t.starts_with('-'))?;
    let plus_part = coords.split_whitespace().find(|t| t.starts_with('+'))?;

    let parse_pair = |spec: &str| -> Option<(u32, u32)> {
        let (s, c) = match spec.split_once(',') {
            Some((s, c)) => (s, c),
            None => (spec, "1"),
        };
        Some((s.parse().ok()?, c.parse().ok()?))
    };

    let (old_s, old_c) = parse_pair(&minus_part[1..])?;
    let (new_s, new_c) = parse_pair(&plus_part[1..])?;
    Some((old_s, old_c, new_s, new_c))
}

// ---------------------------------------------------------------------------
// Artifact reconstruction (`summary.json` + `output.sarif`)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct SavedBatchStatus {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    exit_code: Option<u32>,
    #[serde(default)]
    returncode: Option<i32>,
}

#[derive(Debug, Deserialize)]
struct SavedSummaryJson {
    #[serde(default)]
    task_id: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    exit_code: Option<u32>,
    #[serde(default)]
    findings: Option<Vec<Finding>>,
    #[serde(default)]
    violations: Vec<RuleViolation>,
    #[serde(default)]
    token_usage: Usage,
    #[serde(default)]
    cost_usd: Option<f64>,
    #[serde(default)]
    duration_ms: u64,
    #[serde(default)]
    verification: Option<VerificationSummary>,
    #[serde(default)]
    batches: Vec<SavedBatchStatus>,
}

impl SavedSummaryJson {
    fn resolve_status(&self, sarif_incomplete: bool) -> Result<Option<RunStatus>, String> {
        let Some(raw) = self
            .status
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(None);
        };
        match raw {
            "complete" => Ok(Some(RunStatus::Complete)),
            "incomplete" => Ok(Some(RunStatus::Incomplete)),
            "error" => Ok(Some(RunStatus::Error)),
            // Support multi-batch aggregator summaries (e.g. `status: "failed"`):
            // inspect per-batch statuses when available so incomplete/crashed batches
            // never auto-resolve existing PR review threads.
            "failed" => {
                if !self.batches.is_empty() {
                    if sarif_incomplete
                        || self
                            .batches
                            .iter()
                            .any(|b| b.status.as_deref() == Some("incomplete"))
                    {
                        Ok(Some(RunStatus::Incomplete))
                    } else if self.batches.iter().any(|b| {
                        b.status.as_deref() != Some("complete")
                            || b.returncode.is_some_and(|rc| rc >= 2)
                            || b.exit_code.is_some_and(|code| code >= 2)
                    }) {
                        Ok(Some(RunStatus::Error))
                    } else {
                        Ok(Some(RunStatus::Complete))
                    }
                } else if sarif_incomplete {
                    Ok(Some(RunStatus::Incomplete))
                } else if self.exit_code == Some(1) {
                    Ok(Some(RunStatus::Complete))
                } else {
                    Ok(Some(RunStatus::Error))
                }
            }
            other => Err(format!("unknown summary status '{other}'")),
        }
    }
}

/// Reconstructed report from saved `--sarif` / `--summary` artifacts, along
/// with whether an authoritative gate verdict (`exit_code`) was recorded.
#[derive(Debug, Clone)]
pub struct LoadedArtifactReport {
    pub report: ExecutionReport,
    pub verdict_known: bool,
}

/// Reconstruct an [`ExecutionReport`] from `--summary` JSON and/or `--sarif`
/// output files on disk so `clausura publish` can run as a decoupled step.
pub fn load_report_from_artifacts(
    sarif_path: Option<&Path>,
    summary_path: Option<&Path>,
    workspace: Option<&Path>,
) -> Result<ExecutionReport, String> {
    load_artifact_report(sarif_path, summary_path, workspace).map(|loaded| loaded.report)
}

/// Reconstruct an [`ExecutionReport`] plus authoritative verdict provenance
/// from `--summary` JSON and/or `--sarif` files.
pub fn load_artifact_report(
    sarif_path: Option<&Path>,
    summary_path: Option<&Path>,
    workspace: Option<&Path>,
) -> Result<LoadedArtifactReport, String> {
    if sarif_path.is_none() && summary_path.is_none() {
        return Err("At least one of --sarif or --summary must be provided".into());
    }

    let saved_summary: Option<SavedSummaryJson> = match summary_path {
        Some(p) => {
            let raw = std::fs::read_to_string(p)
                .map_err(|e| format!("Failed to read summary JSON {}: {e}", p.display()))?;
            Some(
                serde_json::from_str(&raw)
                    .map_err(|e| format!("Failed to parse summary JSON {}: {e}", p.display()))?,
            )
        }
        None => None,
    };

    let sarif_parsed = match sarif_path {
        Some(p) => {
            let raw = std::fs::read_to_string(p)
                .map_err(|e| format!("Failed to read SARIF file {}: {e}", p.display()))?;
            Some(SarifFormatter::parse_full_report(&raw)?)
        }
        None => None,
    };

    if let Some(ref s) = saved_summary {
        if s.findings.is_none() && sarif_parsed.is_none() {
            return Err(
                "Summary JSON does not include a `findings` array (legacy summary format); pass `--sarif <PATH>` as well"
                    .into(),
            );
        }
    }

    let mut findings = match (&saved_summary, &sarif_parsed) {
        (Some(s), _) if s.findings.is_some() => s.findings.clone().unwrap_or_default(),
        (_, Some(parsed)) => parsed.findings.clone(),
        _ => Vec::new(),
    };

    if let Some(ws) = workspace {
        sanitize_finding_suggestions(ws, &mut findings);
    }

    let sarif_incomplete = sarif_parsed.as_ref().is_some_and(|p| p.incomplete);
    let status = match saved_summary.as_ref() {
        Some(s) => s
            .resolve_status(sarif_incomplete)
            .map_err(|e| {
                let disp = summary_path
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "<summary>".into());
                format!("Failed to parse summary JSON {disp}: {e}")
            })?
            .unwrap_or(if sarif_incomplete {
                RunStatus::Incomplete
            } else {
                RunStatus::Complete
            }),
        None => {
            if sarif_incomplete {
                RunStatus::Incomplete
            } else {
                RunStatus::Complete
            }
        }
    };

    let reason_str = saved_summary
        .as_ref()
        .and_then(|s| s.reason.clone())
        .or_else(|| {
            sarif_parsed
                .as_ref()
                .and_then(|p| p.incomplete_reason.clone())
        });
    let incomplete_reason = reason_str.as_deref().and_then(parse_incomplete_reason);

    let recorded_exit_code = saved_summary
        .as_ref()
        .and_then(|s| s.exit_code)
        .or_else(|| sarif_parsed.as_ref().and_then(|p| p.exit_code));

    let (exit_code, verdict_known) = match recorded_exit_code {
        Some(code) => (code, true),
        None => match status {
            RunStatus::Incomplete | RunStatus::Error => (2, true),
            // Never guess gate pass/fail from finding severities when neither
            // `--summary` nor SARIF `properties.clausura.exitCode` is present.
            RunStatus::Complete => (0, false),
        },
    };

    let violations = match &saved_summary {
        Some(s) if !s.violations.is_empty() => s.violations.clone(),
        _ => sarif_parsed.map(|p| p.violations).unwrap_or_default(),
    };
    let verification = saved_summary.as_ref().and_then(|s| s.verification.clone());

    let report = ExecutionReport {
        task_id: saved_summary
            .as_ref()
            .filter(|s| !s.task_id.is_empty())
            .map(|s| s.task_id.clone())
            .unwrap_or_else(|| "clausura-review".into()),
        exit_code,
        findings,
        cost_usd: saved_summary.as_ref().and_then(|s| s.cost_usd),
        token_usage: saved_summary
            .as_ref()
            .map(|s| s.token_usage.clone())
            .unwrap_or_default(),
        duration_ms: saved_summary.as_ref().map(|s| s.duration_ms).unwrap_or(0),
        snapshot_id: None,
        errors: Vec::new(),
        violations,
        status,
        incomplete_reason,
        verification,
    };

    Ok(LoadedArtifactReport {
        report,
        verdict_known,
    })
}

fn parse_incomplete_reason(code: &str) -> Option<IncompleteReason> {
    serde_json::from_value(serde_json::Value::String(code.to_string())).ok()
}

// ---------------------------------------------------------------------------
// Comment formatting & fingerprint extraction
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct PreparedInlineComment {
    fingerprint: String,
    path: String,
    anchor: InlineAnchor,
    body: String,
}

fn extract_marker_value(comment_body: &str, prefix: &str) -> Option<String> {
    let start = comment_body.find(prefix)?;
    let after = &comment_body[start + prefix.len()..];
    let end = after.find("-->")?;
    let val = after[..end].trim();
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

/// Extract `0123456789abcdef` from `<!-- clausura-finding:0123456789abcdef -->`.
pub fn extract_finding_fingerprint(comment_body: &str) -> Option<String> {
    extract_marker_value(comment_body, INLINE_FINDING_MARKER_PREFIX)
}

/// Extract task slug from `<!-- clausura-task:<slug> -->` when present.
pub fn extract_inline_task_slug(comment_body: &str) -> Option<String> {
    extract_marker_value(comment_body, INLINE_TASK_MARKER_PREFIX)
}

/// Extract task slug from `<!-- clausura-review-task:<slug> -->` when present.
pub fn extract_overview_task_slug(comment_body: &str) -> Option<String> {
    extract_marker_value(comment_body, OVERVIEW_TASK_MARKER_PREFIX)
}

fn inline_comment_belongs_to_task(comment_body: &str, current_task_slug: &str) -> bool {
    match extract_inline_task_slug(comment_body) {
        Some(slug) => slug == current_task_slug,
        // Legacy v2.1 inline comments without a task marker remain eligible.
        None => true,
    }
}

fn overview_comment_matches_task(
    comment_body: &str,
    task_name: &str,
    current_task_slug: &str,
) -> bool {
    if !comment_body.contains(PR_COMMENT_MARKER) {
        return false;
    }
    if let Some(slug) = extract_overview_task_slug(comment_body) {
        return slug == current_task_slug;
    }
    // Legacy v2.1 overview comment without an explicit task marker: if it carries a
    // `### Clausura Review — <task>` heading for a different task, leave it untouched.
    const HEADER_PREFIX: &str = "### Clausura Review — ";
    if let Some(idx) = comment_body.find(HEADER_PREFIX) {
        let rest = &comment_body[idx + HEADER_PREFIX.len()..];
        let existing_task = rest.lines().next().unwrap_or("").trim();
        return existing_task.is_empty()
            || normalize_task_slug(existing_task) == current_task_slug
            || existing_task == task_name.trim();
    }
    true
}

/// Format an inline PR/MR review comment body for `finding`.
pub fn format_inline_comment(
    finding: &Finding,
    fingerprint: &str,
    anchor: InlineAnchor,
    platform: ResolvedPlatform,
) -> String {
    format_inline_comment_for_task(finding, fingerprint, None, anchor, platform)
}

fn format_inline_comment_for_task(
    finding: &Finding,
    fingerprint: &str,
    task_slug: Option<&str>,
    anchor: InlineAnchor,
    platform: ResolvedPlatform,
) -> String {
    let mut out = String::new();
    match task_slug.filter(|s| !s.trim().is_empty()) {
        Some(slug) => {
            let _ = writeln!(
                out,
                "{INLINE_FINDING_MARKER_PREFIX}{fingerprint} --> {INLINE_TASK_MARKER_PREFIX}{slug} -->"
            );
        }
        None => {
            let _ = writeln!(out, "{INLINE_FINDING_MARKER_PREFIX}{fingerprint} -->");
        }
    }

    let sev_label = match finding.severity {
        Severity::Error => "Error",
        Severity::Warning => "Warning",
        Severity::Info => "Info",
        Severity::Hint => "Hint",
    };
    let _ = writeln!(out, "**{sev_label} · `{}`**\n", finding.rule_id);
    if let InlineAnchor::EndLineOnly {
        orig_start,
        orig_end,
        ..
    } = anchor
    {
        if orig_start < orig_end {
            let _ = writeln!(out, "_Applies to lines {orig_start}–{orig_end}:_\n");
        }
    }
    let _ = writeln!(out, "{}", finding.message.trim());

    let ev = finding.evidence.trim();
    if !ev.is_empty() {
        let snippet: String = ev.chars().take(280).collect();
        let _ = writeln!(out, "\n> `{}`", snippet.replace('\n', " "));
    }

    if let Some(ref suggestion) = finding.suggestion {
        if !suggestion.trim().is_empty() {
            out.push('\n');
            match anchor {
                InlineAnchor::FullSpan {
                    start_line,
                    end_line,
                } => {
                    let info = match platform {
                        ResolvedPlatform::GitHub => "suggestion".to_string(),
                        ResolvedPlatform::GitLab => {
                            let above = end_line.saturating_sub(start_line);
                            format!("suggestion:-{above}+0")
                        }
                    };
                    out.push_str(&fenced_code_block(&info, suggestion));
                    out.push('\n');
                }
                InlineAnchor::EndLineOnly {
                    orig_start,
                    orig_end,
                    ..
                } => {
                    // Never emit a 1-click suggestion block when `orig_start` lies
                    // outside the diff hunk — applying it would replace only `end_line`!
                    let _ = writeln!(
                        out,
                        "_Suggested replacement for lines {orig_start}–{orig_end}:_"
                    );
                    out.push_str(&fenced_code_block("", suggestion));
                    out.push('\n');
                }
            }
        }
    }

    out
}

/// Partition findings into inline-anchorable comments (prioritized by severity
/// and capped at `max_inline`) and fallback findings that must appear directly
/// in the top-level overview comment.
fn partition_findings<'a>(
    findings: &'a [Finding],
    diff_map: &DiffLineMap,
    platform: ResolvedPlatform,
    task_slug: &str,
    existing_active_fps: &HashSet<String>,
    max_inline: usize,
) -> (Vec<PreparedInlineComment>, usize, Vec<&'a Finding>) {
    // Sort indices by severity descending (Error -> Warning -> Info -> Hint) so
    // critical findings always claim the inline comment budget first.
    let mut indices: Vec<usize> = (0..findings.len()).collect();
    indices.sort_by(|&a, &b| findings[b].severity.cmp_severity(&findings[a].severity));

    let mut to_post = Vec::new();
    let mut skipped_existing = 0usize;
    let mut fallback = Vec::new();

    for idx in indices {
        let f = &findings[idx];
        let fp = finding_fingerprint(f);
        let anchor_opt = f.location.as_ref().and_then(|loc| {
            diff_map
                .classify(&loc.file, loc.line_start, loc.line_end)
                .map(|a| (normalize_repo_path(&loc.file), a))
        });

        match anchor_opt {
            Some((path, anchor)) => {
                if existing_active_fps.contains(&fp) {
                    skipped_existing += 1;
                } else if to_post.len() < max_inline {
                    let body =
                        format_inline_comment_for_task(f, &fp, Some(task_slug), anchor, platform);
                    to_post.push(PreparedInlineComment {
                        fingerprint: fp,
                        path,
                        anchor,
                        body,
                    });
                } else {
                    fallback.push(f);
                }
            }
            None => {
                fallback.push(f);
            }
        }
    }

    (to_post, skipped_existing, fallback)
}

trait SeverityCmp {
    fn cmp_severity(&self, other: &Self) -> std::cmp::Ordering;
}

impl SeverityCmp for Severity {
    fn cmp_severity(&self, other: &Self) -> std::cmp::Ordering {
        fn rank(s: &Severity) -> u8 {
            match s {
                Severity::Hint => 0,
                Severity::Info => 1,
                Severity::Warning => 2,
                Severity::Error => 3,
            }
        }
        rank(self).cmp(&rank(other))
    }
}

/// Render the idempotent top-level PR/MR overview comment (`<!-- clausura-review -->`).
#[allow(clippy::too_many_arguments)]
pub fn render_overview_comment(
    report: &ExecutionReport,
    task_name: &str,
    posted_inline: usize,
    skipped_existing: usize,
    resolved_stale: usize,
    fallback_findings: &[&Finding],
) -> String {
    render_overview_comment_with_verdict(
        report,
        task_name,
        posted_inline,
        skipped_existing,
        resolved_stale,
        fallback_findings,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_overview_comment_with_verdict(
    report: &ExecutionReport,
    task_name: &str,
    posted_inline: usize,
    skipped_existing: usize,
    resolved_stale: usize,
    fallback_findings: &[&Finding],
    verdict_known: bool,
) -> String {
    let mut out = String::new();
    let task_slug = normalize_task_slug(task_name);
    let _ = writeln!(
        out,
        "{PR_COMMENT_MARKER}\n{OVERVIEW_TASK_MARKER_PREFIX}{task_slug} -->"
    );

    let _ = writeln!(out, "### Clausura Review — {task_name}\n");
    if !verdict_known && report.status == RunStatus::Complete {
        let _ = writeln!(
            out,
            "**Review completed** (status: `complete`, gate verdict not recorded in artifact).\n"
        );
    } else {
        let (verdict_label, status_text) = match report.status {
            RunStatus::Incomplete => {
                let gate_failed = report.exit_code == 1
                    || report
                        .violations
                        .iter()
                        .any(|v| v.action == GateAction::Fail);
                if gate_failed {
                    ("Review incomplete · Gate violated", "incomplete")
                } else {
                    ("Review incomplete", "incomplete")
                }
            }
            RunStatus::Complete if report.exit_code == 1 => ("Gate violated", "complete"),
            RunStatus::Complete => ("Passed", "complete"),
            RunStatus::Error if report.exit_code == 3 => ("Invalid configuration", "error"),
            RunStatus::Error => ("Runtime error", "error"),
        };
        let _ = writeln!(
            out,
            "**{verdict_label}** (exit code {}, status: `{status_text}`{}).\n",
            report.exit_code,
            report
                .incomplete_reason
                .map(|r| format!(", reason: `{}`", r.as_str()))
                .unwrap_or_default()
        );
    }

    let errors_n = report
        .findings
        .iter()
        .filter(|f| f.severity == Severity::Error)
        .count();
    let warnings_n = report
        .findings
        .iter()
        .filter(|f| f.severity == Severity::Warning)
        .count();
    let infos_n = report
        .findings
        .iter()
        .filter(|f| f.severity == Severity::Info)
        .count();
    let hints_n = report
        .findings
        .iter()
        .filter(|f| f.severity == Severity::Hint)
        .count();

    let inline_summary = format!(
        "{} new, {} existing, {} resolved",
        posted_inline, skipped_existing, resolved_stale
    );

    let _ = writeln!(
        out,
        "| Findings | Violations | Inline Threads | Tokens | Duration |"
    );
    let _ = writeln!(out, "|---:|---:|---|---:|---:|");
    let _ = writeln!(
        out,
        "| {} ({} error, {} warn, {} info, {} hint) | {} | {} | {} | {:.1}s |\n",
        report.findings.len(),
        errors_n,
        warnings_n,
        infos_n,
        hints_n,
        report.violations.len(),
        inline_summary,
        report.token_usage.total_tokens,
        report.duration_ms as f64 / 1000.0,
    );

    if let Some(cost) = report.cost_usd {
        let _ = writeln!(out, "Estimated cost for reported usage is USD {cost:.8}.\n");
    }
    if let Some(ref v) = report.verification {
        let _ = writeln!(
            out,
            "**Verification** (`{}` @ threshold {:.2}): {} verified, {} filtered, {} failed, {} skipped.\n",
            v.model, v.threshold, v.verified, v.filtered, v.failed, v.skipped
        );
    }

    if !report.violations.is_empty() {
        let _ = writeln!(out, "#### Gating Rule Violations\n");
        let _ = writeln!(out, "| Rule | Action | Found | Max Allowed | Description |");
        let _ = writeln!(out, "|---|---|---:|---:|---|");
        for v in &report.violations {
            let action = match v.action {
                GateAction::Fail => "fail",
                GateAction::Warn => "warn",
                GateAction::Ignore => "ignore",
            };
            let _ = writeln!(
                out,
                "| `{}` | `{}` | {} | {} | {} |",
                v.rule_id.replace('|', "\\|").replace('\n', " "),
                action,
                v.actual_count,
                v.max_allowed,
                v.description.replace('|', "\\|").replace('\n', " "),
            );
        }
        out.push('\n');
    }

    if !fallback_findings.is_empty() {
        let heading = if posted_inline + skipped_existing > 0 {
            "#### Findings Outside Diff Hunks"
        } else {
            "#### Findings"
        };
        let _ = writeln!(out, "{heading}\n");
        render_finding_list(&mut out, fallback_findings);
    }

    let inline_total = posted_inline + skipped_existing;
    if inline_total > 0 && !report.findings.is_empty() {
        let all_refs: Vec<&Finding> = report.findings.iter().collect();
        let _ = writeln!(
            out,
            "<details>\n<summary>All Findings ({})</summary>\n",
            report.findings.len()
        );
        render_finding_list(&mut out, &all_refs);
        let _ = writeln!(out, "</details>\n");
    }

    if !report.errors.is_empty() {
        let _ = writeln!(out, "#### Execution Errors\n");
        for err in &report.errors {
            let _ = writeln!(out, "- {err}");
        }
        out.push('\n');
    }

    out
}

fn render_finding_list(out: &mut String, findings: &[&Finding]) {
    for f in findings {
        let loc = f
            .location
            .as_ref()
            .map(|l| {
                if l.line_start > 0 && l.line_end > l.line_start {
                    format!(" (`{}:{}-{}`)", l.file, l.line_start, l.line_end)
                } else if l.line_start > 0 {
                    format!(" (`{}:{}`)", l.file, l.line_start)
                } else {
                    format!(" (`{}`)", l.file)
                }
            })
            .unwrap_or_default();
        let _ = writeln!(out, "- **`{}`**{}: {}", f.rule_id, loc, f.message.trim());
        let ev = f.evidence.trim();
        if !ev.is_empty() {
            let snippet: String = ev.chars().take(240).collect();
            let _ = writeln!(out, "  > `{}`", snippet.replace('\n', " "));
        }
        if let Some(ref suggestion) = f.suggestion {
            if !suggestion.trim().is_empty() {
                for line in fenced_code_block("suggestion", suggestion).lines() {
                    let _ = writeln!(out, "  {line}");
                }
            }
        }
    }
    out.push('\n');
}

// ---------------------------------------------------------------------------
// Local Git helpers
// ---------------------------------------------------------------------------

fn local_git_diff(workspace: &Path, base: Option<&str>, head: Option<&str>) -> Option<String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(workspace)
        .args(["diff", "--no-ext-diff", "--unified=3"]);
    match (base, head) {
        (Some(b), Some(h)) => {
            // Compute merge-base first when possible so range matches PR semantics.
            let mb = Command::new("git")
                .current_dir(workspace)
                .args(["merge-base", b, h])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| b.to_string());
            cmd.arg(mb).arg(h);
        }
        (Some(b), None) => {
            cmd.arg(b);
        }
        _ => {}
    }
    let out = cmd.output().ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        None
    }
}

fn local_git_head_sha(workspace: &Path) -> Option<String> {
    let out = Command::new("git")
        .current_dir(workspace)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    if out.status.success() {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!s.is_empty()).then_some(s)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Top-level entry point
// ---------------------------------------------------------------------------

/// Publish `report` as inline PR/MR review threads plus an idempotent overview
/// comment on GitHub or GitLab.
pub async fn publish_review(
    report: &ExecutionReport,
    opts: &PublishOptions,
) -> Result<PublishOutcome, String> {
    if !opts.verdict_known && opts.event_policy != ReviewEventPolicy::Comment {
        return Err(
            "Gate verdict is absent from this SARIF artifact; pass `--summary <PATH>` (or a Clausura SARIF with gate metadata) to use `--review-event auto|request-changes|approve`"
                .into(),
        );
    }

    let platform = if opts.dry_run && opts.platform == ReviewPlatform::Auto {
        opts.platform.resolve().unwrap_or(ResolvedPlatform::GitHub)
    } else {
        opts.platform.resolve()?
    };

    if opts.dry_run {
        let diff_text = local_git_diff(
            &opts.workspace,
            opts.base_ref.as_deref(),
            opts.commit_sha.as_deref(),
        )
        .unwrap_or_default();
        let diff_map = DiffLineMap::from_unified_diff(&diff_text);
        let empty = HashSet::new();
        let task_slug = normalize_task_slug(&opts.task_name);
        let (to_post, skipped_existing, fallback) = partition_findings(
            &report.findings,
            &diff_map,
            platform,
            &task_slug,
            &empty,
            opts.max_inline_comments,
        );
        let overview = render_overview_comment_with_verdict(
            report,
            &opts.task_name,
            to_post.len(),
            skipped_existing,
            0,
            &fallback,
            opts.verdict_known,
        );
        return Ok(PublishOutcome {
            platform: Some(platform),
            posted_inline: to_post.len(),
            skipped_existing,
            resolved_stale: 0,
            fallback_in_overview: fallback.len(),
            updated_overview: false,
            created_overview: false,
            overview_markdown: overview,
        });
    }

    let client = Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent(format!("clausura/{}", crate::build_info::VERSION))
        .build()
        .map_err(|e| format!("Failed to build HTTP client: {e}"))?;

    match platform {
        ResolvedPlatform::GitHub => publish_github(&client, report, opts).await,
        ResolvedPlatform::GitLab => publish_gitlab(&client, report, opts).await,
    }
}

// ---------------------------------------------------------------------------
// GitHub Pull Request Review publisher
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct GitHubEnv {
    api_url: String,
    repo: String,
    pr_number: u64,
    token: String,
    /// Commit SHA explicitly pinned by `--commit` or CI environment.
    pinned_head_sha: Option<String>,
    head_sha: Option<String>,
    base_sha: Option<String>,
}

fn resolve_github_env(opts: &PublishOptions) -> Result<GitHubEnv, String> {
    let mut event_pr: Option<u64> = None;
    let mut event_head: Option<String> = None;
    let mut event_base: Option<String> = None;

    if let Ok(path) = std::env::var("GITHUB_EVENT_PATH") {
        if let Ok(raw) = std::fs::read_to_string(path.trim()) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(pr) = v.get("pull_request") {
                    event_pr = pr.get("number").and_then(|n| n.as_u64());
                    event_head = pr
                        .get("head")
                        .and_then(|h| h.get("sha"))
                        .and_then(|s| s.as_str())
                        .map(str::to_string);
                    event_base = pr
                        .get("base")
                        .and_then(|b| b.get("sha"))
                        .and_then(|s| s.as_str())
                        .map(str::to_string);
                }
            }
        }
    }

    let ctx = ci::context();
    let repo = opts
        .repo
        .clone()
        .or_else(|| std::env::var("GITHUB_REPOSITORY").ok())
        .or(ctx.repo)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            "Missing GitHub repository (pass --repo owner/name or set GITHUB_REPOSITORY)"
                .to_string()
        })?;

    let pr_number = opts
        .pr_number
        .or(event_pr)
        .or_else(|| ctx.pr_number.and_then(|p| p.parse::<u64>().ok()))
        .ok_or_else(|| {
            "Missing GitHub pull request number (pass --pr <NUMBER> or run in a pull_request workflow)".to_string()
        })?;

    let token = opts
        .token
        .clone()
        .or_else(|| std::env::var("GITHUB_TOKEN").ok())
        .or_else(|| std::env::var("GH_TOKEN").ok())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "Missing GitHub token (pass --token or set GITHUB_TOKEN)".to_string())?;

    let api_url = opts
        .api_url
        .clone()
        .or_else(|| std::env::var("GITHUB_API_URL").ok())
        .unwrap_or_else(|| "https://api.github.com".into())
        .trim_end_matches('/')
        .to_string();

    let pinned_head_sha = opts
        .commit_sha
        .clone()
        .or(event_head)
        .or_else(|| std::env::var("GITHUB_SHA").ok())
        .filter(|s| !s.trim().is_empty());
    let head_sha = pinned_head_sha
        .clone()
        .or_else(|| local_git_head_sha(&opts.workspace));

    let base_sha = opts.base_ref.clone().or(event_base);

    Ok(GitHubEnv {
        api_url,
        repo,
        pr_number,
        token,
        pinned_head_sha,
        head_sha,
        base_sha,
    })
}

#[derive(Debug)]
struct ExistingGhInlineComment {
    id: u64,
    fingerprint: String,
    body: String,
    already_resolved: bool,
}

async fn publish_github(
    client: &Client,
    report: &ExecutionReport,
    opts: &PublishOptions,
) -> Result<PublishOutcome, String> {
    let mut env = resolve_github_env(opts)?;
    let pr_url = format!("{}/repos/{}/pulls/{}", env.api_url, env.repo, env.pr_number);

    // 1. Fetch PR metadata to verify the PR head has not advanced past the reviewed
    //    commit (preventing stale runs from overwriting newer reviews or resolving newer threads)
    //    and fill any missing head/base SHAs.
    if let Ok(resp) = client
        .get(&pr_url)
        .bearer_auth(&env.token)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
    {
        if resp.status().is_success() {
            if let Ok(val) = resp.json::<serde_json::Value>().await {
                if let Some(remote_head) = val
                    .get("head")
                    .and_then(|h| h.get("sha"))
                    .and_then(|s| s.as_str())
                    .filter(|s| !s.is_empty())
                {
                    if let Some(ref expected) = env.pinned_head_sha {
                        if expected != remote_head {
                            return Err(format!(
                                "Pull request #{} head moved from reviewed commit {} to {}; aborting stale review publication",
                                env.pr_number, expected, remote_head
                            ));
                        }
                    }
                    if env.head_sha.is_none() || env.pinned_head_sha.is_none() {
                        env.head_sha = Some(remote_head.to_string());
                    }
                }
                if env.base_sha.is_none() {
                    env.base_sha = val
                        .get("base")
                        .and_then(|b| b.get("sha"))
                        .and_then(|s| s.as_str())
                        .map(str::to_string);
                }
            }
        }
    }

    let remote_diff = match client
        .get(&pr_url)
        .bearer_auth(&env.token)
        .header("Accept", "application/vnd.github.v3.diff")
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => resp.text().await.ok(),
        _ => None,
    };

    let diff_text = remote_diff
        .filter(|d| !d.trim().is_empty())
        .or_else(|| {
            local_git_diff(
                &opts.workspace,
                env.base_sha.as_deref(),
                env.head_sha.as_deref(),
            )
        })
        .unwrap_or_default();
    let diff_map = DiffLineMap::from_unified_diff(&diff_text);

    // 2. Discover existing Clausura inline comments for this task on this PR.
    let task_slug = normalize_task_slug(&opts.task_name);
    let existing_inline = list_github_inline_comments(client, &env, &task_slug).await;
    let active_fps: HashSet<String> = existing_inline
        .iter()
        .filter(|c| !c.already_resolved)
        .map(|c| c.fingerprint.clone())
        .collect();

    let current_fps: HashSet<String> = report.findings.iter().map(finding_fingerprint).collect();

    // 3. Auto-mark stale findings resolved ONLY when the current run completed cleanly.
    let mut resolved_stale = 0usize;
    if report.status == RunStatus::Complete {
        let short_sha = env
            .head_sha
            .as_deref()
            .map(|s| &s[..s.len().min(7)])
            .unwrap_or("HEAD");
        for old in &existing_inline {
            if !old.already_resolved && !current_fps.contains(&old.fingerprint) {
                let updated_body = format!(
                    "{}\n\n---\nResolved in `{short_sha}` {INLINE_RESOLVED_MARKER}",
                    old.body.trim_end()
                );
                let patch_url = format!(
                    "{}/repos/{}/pulls/comments/{}",
                    env.api_url, env.repo, old.id
                );
                if let Ok(resp) = client
                    .patch(&patch_url)
                    .bearer_auth(&env.token)
                    .header("Accept", "application/vnd.github+json")
                    .json(&serde_json::json!({ "body": updated_body }))
                    .send()
                    .await
                {
                    if resp.status().is_success() {
                        resolved_stale += 1;
                    }
                }
            }
        }
    }

    // 4. Partition current findings into new inline review comments vs overview fallback.
    let (to_post, skipped_existing, mut fallback) = partition_findings(
        &report.findings,
        &diff_map,
        ResolvedPlatform::GitHub,
        &task_slug,
        &active_fps,
        opts.max_inline_comments,
    );

    // 5. Submit Pull Request Review when there are new inline comments (or non-COMMENT event requested).
    let desired_event = opts.event_policy.github_event(report);
    let mut posted_inline = 0usize;
    if !to_post.is_empty() || desired_event != "COMMENT" {
        let comments_json: Vec<serde_json::Value> = to_post
            .iter()
            .map(|c| match c.anchor {
                InlineAnchor::FullSpan {
                    start_line,
                    end_line,
                } if start_line < end_line => serde_json::json!({
                    "path": c.path,
                    "side": "RIGHT",
                    "start_line": start_line,
                    "start_side": "RIGHT",
                    "line": end_line,
                    "body": c.body,
                }),
                InlineAnchor::FullSpan { end_line, .. }
                | InlineAnchor::EndLineOnly { end_line, .. } => serde_json::json!({
                    "path": c.path,
                    "side": "RIGHT",
                    "line": end_line,
                    "body": c.body,
                }),
            })
            .collect();

        match submit_github_pr_review(client, &env, desired_event, &comments_json).await {
            Ok(()) => {
                posted_inline = to_post.len();
            }
            Err(err) => {
                // Graceful degradation: if GitHub rejects inline coordinates (e.g. force-push
                // race), fold all findings back into the overview comment so CI reporting still succeeds.
                eprintln!(
                    "Warning: inline PR review submission failed ({err}); falling back to top-level overview comment"
                );
                let posted_fps: HashSet<&str> =
                    to_post.iter().map(|c| c.fingerprint.as_str()).collect();
                for f in &report.findings {
                    if posted_fps.contains(finding_fingerprint(f).as_str()) {
                        fallback.push(f);
                    }
                }
            }
        }
    }

    // 6. Upsert the top-level overview comment (`<!-- clausura-review -->`).
    let overview_md = render_overview_comment_with_verdict(
        report,
        &opts.task_name,
        posted_inline,
        skipped_existing,
        resolved_stale,
        &fallback,
        opts.verdict_known,
    );
    let (updated_overview, created_overview) =
        upsert_github_overview_comment(client, &env, &opts.task_name, &task_slug, &overview_md)
            .await?;

    Ok(PublishOutcome {
        platform: Some(ResolvedPlatform::GitHub),
        posted_inline,
        skipped_existing,
        resolved_stale,
        fallback_in_overview: fallback.len(),
        updated_overview,
        created_overview,
        overview_markdown: overview_md,
    })
}

async fn list_github_inline_comments(
    client: &Client,
    env: &GitHubEnv,
    current_task_slug: &str,
) -> Vec<ExistingGhInlineComment> {
    let mut out = Vec::new();
    for page in 1..=10 {
        let url = format!(
            "{}/repos/{}/pulls/{}/comments?per_page=100&page={page}",
            env.api_url, env.repo, env.pr_number
        );
        let Ok(resp) = client
            .get(&url)
            .bearer_auth(&env.token)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
        else {
            break;
        };
        if !resp.status().is_success() {
            break;
        }
        let Ok(items) = resp.json::<Vec<serde_json::Value>>().await else {
            break;
        };
        let count = items.len();
        for item in items {
            let Some(id) = item.get("id").and_then(|v| v.as_u64()) else {
                continue;
            };
            let Some(body) = item.get("body").and_then(|v| v.as_str()) else {
                continue;
            };
            if !inline_comment_belongs_to_task(body, current_task_slug) {
                continue;
            }
            if let Some(fp) = extract_finding_fingerprint(body) {
                out.push(ExistingGhInlineComment {
                    id,
                    fingerprint: fp,
                    already_resolved: body.contains(INLINE_RESOLVED_MARKER),
                    body: body.to_string(),
                });
            }
        }
        if count < 100 {
            break;
        }
    }
    out
}

async fn submit_github_pr_review(
    client: &Client,
    env: &GitHubEnv,
    event: &str,
    comments: &[serde_json::Value],
) -> Result<(), String> {
    let url = format!(
        "{}/repos/{}/pulls/{}/reviews",
        env.api_url, env.repo, env.pr_number
    );
    let build_payload = |ev: &str| {
        let review_body = match (ev, comments.len()) {
            ("REQUEST_CHANGES", 0) => "Clausura gating rules were violated.".to_string(),
            ("REQUEST_CHANGES", n) => {
                format!("Clausura gating rules were violated ({n} inline finding(s)).")
            }
            ("APPROVE", 0) => "Clausura review passed.".to_string(),
            ("APPROVE", n) => format!("Clausura review passed ({n} inline note(s))."),
            (_, 0) => "Clausura review completed.".to_string(),
            (_, n) => format!("Clausura reported {n} inline finding(s)."),
        };
        let mut payload = serde_json::json!({
            "body": review_body,
            "event": ev,
            "comments": comments,
        });
        if let Some(ref sha) = env.head_sha {
            payload["commit_id"] = serde_json::json!(sha);
        }
        payload
    };

    let resp = client
        .post(&url)
        .bearer_auth(&env.token)
        .header("Accept", "application/vnd.github+json")
        .json(&build_payload(event))
        .send()
        .await
        .map_err(|e| format!("GitHub review request failed: {e}"))?;

    if resp.status().is_success() {
        return Ok(());
    }

    let status = resp.status();
    let err_body = resp.text().await.unwrap_or_default();

    // If `APPROVE` or `REQUEST_CHANGES` failed with 422 (e.g. self-review restriction
    // on `GITHUB_TOKEN`) and we have inline comments to deliver, retry once as `COMMENT`.
    if status.as_u16() == 422 && event != "COMMENT" && !comments.is_empty() {
        let retry = client
            .post(&url)
            .bearer_auth(&env.token)
            .header("Accept", "application/vnd.github+json")
            .json(&build_payload("COMMENT"))
            .send()
            .await
            .map_err(|e| format!("GitHub review fallback request failed: {e}"))?;
        if retry.status().is_success() {
            return Ok(());
        }
    }

    Err(format!("HTTP {status}: {err_body}"))
}

async fn upsert_github_overview_comment(
    client: &Client,
    env: &GitHubEnv,
    task_name: &str,
    current_task_slug: &str,
    body: &str,
) -> Result<(bool, bool), String> {
    let mut existing_id: Option<u64> = None;
    for page in 1..=10 {
        let list_url = format!(
            "{}/repos/{}/issues/{}/comments?per_page=100&page={page}",
            env.api_url, env.repo, env.pr_number
        );
        let resp = client
            .get(&list_url)
            .bearer_auth(&env.token)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .map_err(|e| format!("Failed to list GitHub PR comments: {e}"))?;
        if !resp.status().is_success() {
            break;
        }
        let items: Vec<serde_json::Value> = resp
            .json()
            .await
            .map_err(|e| format!("Failed to parse GitHub PR comments: {e}"))?;
        let count = items.len();
        for item in items {
            if item
                .get("body")
                .and_then(|v| v.as_str())
                .is_some_and(|b| overview_comment_matches_task(b, task_name, current_task_slug))
            {
                existing_id = item.get("id").and_then(|v| v.as_u64());
                break;
            }
        }
        if existing_id.is_some() || count < 100 {
            break;
        }
    }

    if let Some(comment_id) = existing_id {
        let patch_url = format!(
            "{}/repos/{}/issues/comments/{comment_id}",
            env.api_url, env.repo
        );
        let resp = client
            .patch(&patch_url)
            .bearer_auth(&env.token)
            .header("Accept", "application/vnd.github+json")
            .json(&serde_json::json!({ "body": body }))
            .send()
            .await
            .map_err(|e| format!("Failed to update GitHub PR overview comment: {e}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(format!(
                "Failed to PATCH GitHub PR comment {comment_id}: HTTP {status} {text}"
            ));
        }
        Ok((true, false))
    } else {
        let post_url = format!(
            "{}/repos/{}/issues/{}/comments",
            env.api_url, env.repo, env.pr_number
        );
        let resp = client
            .post(&post_url)
            .bearer_auth(&env.token)
            .header("Accept", "application/vnd.github+json")
            .json(&serde_json::json!({ "body": body }))
            .send()
            .await
            .map_err(|e| format!("Failed to create GitHub PR overview comment: {e}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(format!(
                "Failed to POST GitHub PR comment: HTTP {status} {text}"
            ));
        }
        Ok((false, true))
    }
}

// ---------------------------------------------------------------------------
// GitLab Merge Request Discussions publisher
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct GitLabEnv {
    api_url: String,
    project_encoded: String,
    mr_iid: u64,
    token: String,
    /// Commit SHA explicitly pinned by `--commit` or `CI_COMMIT_SHA`.
    pinned_head_sha: Option<String>,
    base_sha: Option<String>,
    start_sha: Option<String>,
    head_sha: Option<String>,
}

fn url_encode_project(project: &str) -> String {
    let mut out = String::with_capacity(project.len() + 8);
    for b in project.trim().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

fn resolve_gitlab_env(opts: &PublishOptions) -> Result<GitLabEnv, String> {
    let project = opts
        .repo
        .clone()
        .or_else(|| std::env::var("CI_PROJECT_ID").ok())
        .or_else(|| std::env::var("CI_PROJECT_PATH").ok())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            "Missing GitLab project (pass --repo <id-or-path> or set CI_PROJECT_ID / CI_PROJECT_PATH)"
                .to_string()
        })?;

    let mr_iid = opts
        .pr_number
        .or_else(|| {
            std::env::var("CI_MERGE_REQUEST_IID")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
        })
        .ok_or_else(|| {
            "Missing GitLab merge request IID (pass --pr <IID> or set CI_MERGE_REQUEST_IID)"
                .to_string()
        })?;

    let token = opts
        .token
        .clone()
        .or_else(|| std::env::var("GITLAB_TOKEN").ok())
        .or_else(|| std::env::var("GL_TOKEN").ok())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            "Missing GitLab API token (pass --token or set GITLAB_TOKEN / GL_TOKEN)".to_string()
        })?;

    let api_url = opts
        .api_url
        .clone()
        .or_else(|| std::env::var("CI_API_V4_URL").ok())
        .unwrap_or_else(|| "https://gitlab.com/api/v4".into())
        .trim_end_matches('/')
        .to_string();

    let pinned_head_sha = opts
        .commit_sha
        .clone()
        .or_else(|| std::env::var("CI_COMMIT_SHA").ok())
        .filter(|s| !s.trim().is_empty());
    let head_sha = pinned_head_sha
        .clone()
        .or_else(|| local_git_head_sha(&opts.workspace));
    let base_sha = opts
        .base_ref
        .clone()
        .or_else(|| std::env::var("CI_MERGE_REQUEST_DIFF_BASE_SHA").ok());
    let start_sha = std::env::var("CI_MERGE_REQUEST_DIFF_START_SHA")
        .ok()
        .or_else(|| base_sha.clone());

    Ok(GitLabEnv {
        api_url,
        project_encoded: url_encode_project(&project),
        mr_iid,
        token,
        pinned_head_sha,
        base_sha,
        start_sha,
        head_sha,
    })
}

#[derive(Debug)]
struct ExistingGlDiscussion {
    discussion_id: String,
    fingerprint: String,
    resolved: bool,
}

async fn publish_gitlab(
    client: &Client,
    report: &ExecutionReport,
    opts: &PublishOptions,
) -> Result<PublishOutcome, String> {
    let mut env = resolve_gitlab_env(opts)?;
    let mr_base_url = format!(
        "{}/projects/{}/merge_requests/{}",
        env.api_url, env.project_encoded, env.mr_iid
    );

    // 1. Fetch MR diff_refs + changes from GitLab so `position` SHAs and hunk lines are exact.
    let mut diff_chunks = String::new();
    if let Ok(resp) = client
        .get(format!("{mr_base_url}/changes"))
        .header("PRIVATE-TOKEN", &env.token)
        .send()
        .await
    {
        if resp.status().is_success() {
            if let Ok(val) = resp.json::<serde_json::Value>().await {
                if let Some(refs) = val.get("diff_refs") {
                    if let Some(remote_head) = refs
                        .get("head_sha")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                    {
                        if let Some(ref expected) = env.pinned_head_sha {
                            if expected != remote_head {
                                return Err(format!(
                                    "Merge request !{} head moved from reviewed commit {} to {}; aborting stale review publication",
                                    env.mr_iid, expected, remote_head
                                ));
                            }
                        }
                        env.head_sha = Some(remote_head.to_string());
                    }
                    if let Some(b) = refs.get("base_sha").and_then(|v| v.as_str()) {
                        env.base_sha = Some(b.to_string());
                    }
                    if let Some(s) = refs.get("start_sha").and_then(|v| v.as_str()) {
                        env.start_sha = Some(s.to_string());
                    }
                }
                if let Some(changes) = val.get("changes").and_then(|c| c.as_array()) {
                    for ch in changes {
                        let new_path = ch
                            .get("new_path")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default();
                        let old_path = ch
                            .get("old_path")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .unwrap_or(new_path);
                        let new_file = ch
                            .get("new_file")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let deleted = ch
                            .get("deleted_file")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let diff = ch.get("diff").and_then(|v| v.as_str()).unwrap_or_default();
                        if !new_path.is_empty() && !diff.is_empty() {
                            let _ = writeln!(diff_chunks, "diff --git a/{old_path} b/{new_path}");
                            if new_file {
                                let _ = writeln!(diff_chunks, "--- /dev/null");
                            } else {
                                let _ = writeln!(diff_chunks, "--- a/{old_path}");
                            }
                            if deleted {
                                let _ = writeln!(diff_chunks, "+++ /dev/null");
                            } else {
                                let _ = writeln!(diff_chunks, "+++ b/{new_path}");
                            }
                            diff_chunks.push_str(diff);
                            if !diff.ends_with('\n') {
                                diff_chunks.push('\n');
                            }
                        }
                    }
                }
            }
        }
    }

    if diff_chunks.trim().is_empty() {
        diff_chunks = local_git_diff(
            &opts.workspace,
            env.base_sha.as_deref(),
            env.head_sha.as_deref(),
        )
        .unwrap_or_default();
    }
    let diff_map = DiffLineMap::from_unified_diff(&diff_chunks);

    // 2. Fetch existing discussions for this task for fingerprint dedup & auto-resolve.
    let task_slug = normalize_task_slug(&opts.task_name);
    let existing = list_gitlab_discussions(client, &mr_base_url, &env.token, &task_slug).await;
    let active_fps: HashSet<String> = existing
        .iter()
        .filter(|d| !d.resolved)
        .map(|d| d.fingerprint.clone())
        .collect();
    let current_fps: HashSet<String> = report.findings.iter().map(finding_fingerprint).collect();

    let mut resolved_stale = 0usize;
    if report.status == RunStatus::Complete {
        for disc in &existing {
            if !disc.resolved && !current_fps.contains(&disc.fingerprint) {
                let resolve_url = format!("{mr_base_url}/discussions/{}", disc.discussion_id);
                if let Ok(resp) = client
                    .put(&resolve_url)
                    .header("PRIVATE-TOKEN", &env.token)
                    .json(&serde_json::json!({ "resolved": true }))
                    .send()
                    .await
                {
                    if resp.status().is_success() {
                        resolved_stale += 1;
                    }
                }
            }
        }
    }

    // 3. Partition and post new inline discussions.
    let (to_post, skipped_existing, mut fallback) = partition_findings(
        &report.findings,
        &diff_map,
        ResolvedPlatform::GitLab,
        &task_slug,
        &active_fps,
        opts.max_inline_comments,
    );

    let mut posted_inline = 0usize;
    if let (Some(base_sha), Some(start_sha), Some(head_sha)) = (
        env.base_sha.as_deref(),
        env.start_sha.as_deref(),
        env.head_sha.as_deref(),
    ) {
        let mut failed_fps = HashSet::new();
        for c in &to_post {
            let new_line = match c.anchor {
                InlineAnchor::FullSpan { end_line, .. }
                | InlineAnchor::EndLineOnly { end_line, .. } => end_line,
            };
            let (old_path, old_line_opt) = diff_map.gitlab_position(&c.path, new_line);
            let mut position = serde_json::json!({
                "position_type": "text",
                "base_sha": base_sha,
                "start_sha": start_sha,
                "head_sha": head_sha,
                "old_path": old_path,
                "new_path": c.path,
                "new_line": new_line,
            });
            if let Some(old_line) = old_line_opt {
                position["old_line"] = serde_json::json!(old_line);
            }
            let payload = serde_json::json!({
                "body": c.body,
                "position": position,
            });
            match client
                .post(format!("{mr_base_url}/discussions"))
                .header("PRIVATE-TOKEN", &env.token)
                .json(&payload)
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => {
                    posted_inline += 1;
                }
                _ => {
                    failed_fps.insert(c.fingerprint.clone());
                }
            }
        }
        if !failed_fps.is_empty() {
            for f in &report.findings {
                if failed_fps.contains(&finding_fingerprint(f)) {
                    fallback.push(f);
                }
            }
        }
    } else if !to_post.is_empty() {
        let posted_fps: HashSet<&str> = to_post.iter().map(|c| c.fingerprint.as_str()).collect();
        for f in &report.findings {
            if posted_fps.contains(finding_fingerprint(f).as_str()) {
                fallback.push(f);
            }
        }
    }

    // 4. Upsert top-level MR overview note (`<!-- clausura-review -->`).
    let overview_md = render_overview_comment_with_verdict(
        report,
        &opts.task_name,
        posted_inline,
        skipped_existing,
        resolved_stale,
        &fallback,
        opts.verdict_known,
    );
    let (updated_overview, created_overview) = upsert_gitlab_overview_note(
        client,
        &mr_base_url,
        &env.token,
        &opts.task_name,
        &task_slug,
        &overview_md,
    )
    .await?;

    Ok(PublishOutcome {
        platform: Some(ResolvedPlatform::GitLab),
        posted_inline,
        skipped_existing,
        resolved_stale,
        fallback_in_overview: fallback.len(),
        updated_overview,
        created_overview,
        overview_markdown: overview_md,
    })
}

async fn list_gitlab_discussions(
    client: &Client,
    mr_base_url: &str,
    token: &str,
    current_task_slug: &str,
) -> Vec<ExistingGlDiscussion> {
    let mut out = Vec::new();
    for page in 1..=10 {
        let url = format!("{mr_base_url}/discussions?per_page=100&page={page}");
        let Ok(resp) = client.get(&url).header("PRIVATE-TOKEN", token).send().await else {
            break;
        };
        if !resp.status().is_success() {
            break;
        }
        let Ok(items) = resp.json::<Vec<serde_json::Value>>().await else {
            break;
        };
        let count = items.len();
        for item in items {
            let Some(disc_id) = item.get("id").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(notes) = item.get("notes").and_then(|n| n.as_array()) else {
                continue;
            };
            let Some(first_note) = notes.first() else {
                continue;
            };
            let Some(body) = first_note.get("body").and_then(|v| v.as_str()) else {
                continue;
            };
            if !inline_comment_belongs_to_task(body, current_task_slug) {
                continue;
            }
            if let Some(fp) = extract_finding_fingerprint(body) {
                let resolved = first_note
                    .get("resolved")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                out.push(ExistingGlDiscussion {
                    discussion_id: disc_id.to_string(),
                    fingerprint: fp,
                    resolved,
                });
            }
        }
        if count < 100 {
            break;
        }
    }
    out
}

async fn upsert_gitlab_overview_note(
    client: &Client,
    mr_base_url: &str,
    token: &str,
    task_name: &str,
    current_task_slug: &str,
    body: &str,
) -> Result<(bool, bool), String> {
    let mut existing_id: Option<u64> = None;
    for page in 1..=10 {
        let url = format!("{mr_base_url}/notes?per_page=100&page={page}");
        let resp = client
            .get(&url)
            .header("PRIVATE-TOKEN", token)
            .send()
            .await
            .map_err(|e| format!("Failed to list GitLab MR notes: {e}"))?;
        if !resp.status().is_success() {
            break;
        }
        let items: Vec<serde_json::Value> = resp
            .json()
            .await
            .map_err(|e| format!("Failed to parse GitLab MR notes: {e}"))?;
        let count = items.len();
        for item in items {
            if item
                .get("body")
                .and_then(|v| v.as_str())
                .is_some_and(|b| overview_comment_matches_task(b, task_name, current_task_slug))
            {
                existing_id = item.get("id").and_then(|v| v.as_u64());
                break;
            }
        }
        if existing_id.is_some() || count < 100 {
            break;
        }
    }

    if let Some(note_id) = existing_id {
        let put_url = format!("{mr_base_url}/notes/{note_id}");
        let resp = client
            .put(&put_url)
            .header("PRIVATE-TOKEN", token)
            .json(&serde_json::json!({ "body": body }))
            .send()
            .await
            .map_err(|e| format!("Failed to update GitLab MR overview note: {e}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(format!(
                "Failed to PUT GitLab MR note {note_id}: HTTP {status} {text}"
            ));
        }
        Ok((true, false))
    } else {
        let post_url = format!("{mr_base_url}/notes");
        let resp = client
            .post(&post_url)
            .header("PRIVATE-TOKEN", token)
            .json(&serde_json::json!({ "body": body }))
            .send()
            .await
            .map_err(|e| format!("Failed to create GitLab MR overview note: {e}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(format!(
                "Failed to POST GitLab MR note: HTTP {status} {text}"
            ));
        }
        Ok((false, true))
    }
}

// ---------------------------------------------------------------------------
// Unit & Wiremock tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Location;
    use uuid::Uuid;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const SAMPLE_DIFF: &str = "\
diff --git a/src/db.rs b/src/db.rs
index 1111111..2222222 100644
--- a/src/db.rs
+++ b/src/db.rs
@@ -8,5 +8,6 @@ fn query(id: &str) {
     let prefix = \"u_\";
-    let q = \"SELECT 1\";
+    let q = format!(\"SELECT * FROM users WHERE id = '{}'\", id);
+    exec(&q);
     println!(\"done\");
 }
";

    fn sample_finding(
        rule_id: &str,
        file: &str,
        start: u32,
        end: u32,
        evidence: &str,
        suggestion: Option<&str>,
    ) -> Finding {
        Finding {
            id: Uuid::new_v4(),
            rule_id: rule_id.into(),
            severity: Severity::Error,
            message: format!("Issue {rule_id}"),
            location: Some(Location {
                file: file.into(),
                line_start: start,
                line_end: end,
                column_start: 1,
                column_end: 1,
            }),
            evidence: evidence.into(),
            suggestion: suggestion.map(str::to_string),
        }
    }

    fn make_report(findings: Vec<Finding>, status: RunStatus, exit_code: u32) -> ExecutionReport {
        ExecutionReport {
            task_id: "test-task".into(),
            exit_code,
            findings,
            cost_usd: Some(0.0025),
            token_usage: Usage {
                input_tokens: 800,
                output_tokens: 200,
                total_tokens: 1000,
            },
            duration_ms: 1500,
            snapshot_id: None,
            errors: vec![],
            violations: vec![],
            status,
            incomplete_reason: (status == RunStatus::Incomplete)
                .then_some(IncompleteReason::IterationLimit),
            verification: None,
        }
    }

    #[test]
    fn test_diff_line_map_classifies_full_span_partial_and_outside() {
        let map = DiffLineMap::from_unified_diff(SAMPLE_DIFF);
        // Hunk covers new lines 8..=13.
        assert_eq!(
            map.classify("src/db.rs", 10, 11),
            Some(InlineAnchor::FullSpan {
                start_line: 10,
                end_line: 11
            })
        );
        // Span starting at line 5 (before hunk start 8) and ending at 10 (inside hunk)
        // must downgrade to EndLineOnly so a 1-click suggestion never corrupts lines 5..9.
        assert_eq!(
            map.classify("./src/db.rs", 5, 10),
            Some(InlineAnchor::EndLineOnly {
                end_line: 10,
                orig_start: 5,
                orig_end: 10,
            })
        );
        // Unchanged blast-radius file is outside diff hunks.
        assert_eq!(map.classify("src/caller.rs", 20, 20), None);
    }

    #[test]
    fn test_end_line_only_never_emits_applyable_suggestion_fence() {
        let f = sample_finding(
            "sql-injection",
            "src/db.rs",
            5,
            10,
            "format!",
            Some("let safe = 1;"),
        );
        let body = format_inline_comment(
            &f,
            "deadbeef00112233",
            InlineAnchor::EndLineOnly {
                end_line: 10,
                orig_start: 5,
                orig_end: 10,
            },
            ResolvedPlatform::GitHub,
        );
        assert!(!body.contains("```suggestion"));
        assert!(body.contains("Suggested replacement for lines 5–10"));

        let gl_full = format_inline_comment(
            &f,
            "deadbeef00112233",
            InlineAnchor::FullSpan {
                start_line: 9,
                end_line: 11,
            },
            ResolvedPlatform::GitLab,
        );
        assert!(gl_full.contains("```suggestion:-2+0\nlet safe = 1;\n```"));
    }

    #[tokio::test]
    async fn test_github_publish_dedups_existing_posts_new_and_resolves_stale() {
        let server = MockServer::start().await;

        let active_kept = sample_finding("xss", "src/db.rs", 9, 9, "kept_ev", None);
        let new_in_hunk = sample_finding(
            "sql-injection",
            "src/db.rs",
            10,
            11,
            "new_ev",
            Some("    let q = \"SELECT * FROM users WHERE id = $1\";\n    exec_param(&q, id);"),
        );
        let outside_diff =
            sample_finding("blast-radius", "src/caller.rs", 44, 44, "caller()", None);
        let stale_fixed = sample_finding("old-bug", "src/db.rs", 12, 12, "old_ev", None);

        let fp_kept = finding_fingerprint(&active_kept);
        let fp_new = finding_fingerprint(&new_in_hunk);
        let fp_stale = finding_fingerprint(&stale_fixed);

        // PR diff endpoint
        Mock::given(method("GET"))
            .and(path("/repos/acme/app/pulls/42"))
            .and(header("Accept", "application/vnd.github.v3.diff"))
            .respond_with(ResponseTemplate::new(200).set_body_string(SAMPLE_DIFF))
            .mount(&server)
            .await;

        // Existing inline comments: `fp_kept` (still present) + `fp_stale` (now fixed)
        Mock::given(method("GET"))
            .and(path("/repos/acme/app/pulls/42/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "id": 101,
                    "body": format!("<!-- clausura-finding:{fp_kept} -->\n**Error · `xss`**")
                },
                {
                    "id": 102,
                    "body": format!("<!-- clausura-finding:{fp_stale} -->\n**Error · `old-bug`**")
                }
            ])))
            .mount(&server)
            .await;

        // Expect stale comment 102 to be PATCHed with resolved marker
        Mock::given(method("PATCH"))
            .and(path("/repos/acme/app/pulls/comments/102"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": 102})))
            .expect(1)
            .mount(&server)
            .await;

        // Expect exactly 1 new PR Review submission containing ONLY `new_in_hunk`
        Mock::given(method("POST"))
            .and(path("/repos/acme/app/pulls/42/reviews"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": 500})))
            .expect(1)
            .mount(&server)
            .await;

        // Existing overview issue comment -> should be PATCHed in place
        Mock::given(method("GET"))
            .and(path("/repos/acme/app/issues/42/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "id": 900,
                    "body": "<!-- clausura-review -->\nOld summary"
                }
            ])))
            .mount(&server)
            .await;

        Mock::given(method("PATCH"))
            .and(path("/repos/acme/app/issues/comments/900"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": 900})))
            .expect(1)
            .mount(&server)
            .await;

        let report = make_report(
            vec![active_kept, new_in_hunk, outside_diff],
            RunStatus::Complete,
            1,
        );
        let opts = PublishOptions {
            platform: ReviewPlatform::GitHub,
            repo: Some("acme/app".into()),
            pr_number: Some(42),
            token: Some("ghs_test".into()),
            api_url: Some(server.uri()),
            commit_sha: Some("abcdef1234567890".into()),
            base_ref: None,
            workspace: PathBuf::from("."),
            task_name: "sec-review".into(),
            event_policy: ReviewEventPolicy::Comment,
            max_inline_comments: 30,
            dry_run: false,
            verdict_known: true,
        };

        let outcome = publish_review(&report, &opts).await.unwrap();
        assert_eq!(outcome.posted_inline, 1);
        assert_eq!(outcome.skipped_existing, 1);
        assert_eq!(outcome.resolved_stale, 1);
        assert_eq!(outcome.fallback_in_overview, 1);
        assert!(outcome.updated_overview);
        assert!(!outcome.created_overview);
        assert!(outcome
            .overview_markdown
            .contains("#### Findings Outside Diff Hunks"));
        assert!(outcome.overview_markdown.contains("`src/caller.rs:44`"));

        // Verify the POST /reviews payload had multi-line coordinates + ```suggestion fence
        let requests = server.received_requests().await.unwrap();
        let review_req = requests
            .iter()
            .find(|r| r.url.path() == "/repos/acme/app/pulls/42/reviews")
            .expect("review POST recorded");
        let payload: serde_json::Value = serde_json::from_slice(&review_req.body).unwrap();
        assert_eq!(payload["event"], "COMMENT");
        assert_eq!(payload["commit_id"], "abcdef1234567890");
        assert!(
            payload["body"]
                .as_str()
                .is_some_and(|b| !b.trim().is_empty()),
            "GitHub create-review payload must always carry a non-empty top-level body"
        );
        let comments = payload["comments"].as_array().unwrap();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0]["path"], "src/db.rs");
        assert_eq!(comments[0]["start_line"], 10);
        assert_eq!(comments[0]["line"], 11);
        let body_str = comments[0]["body"].as_str().unwrap();
        assert!(body_str.contains(&fp_new));
        assert!(body_str.contains("```suggestion\n"));
    }

    #[tokio::test]
    async fn test_incomplete_run_never_marks_existing_threads_resolved() {
        let server = MockServer::start().await;
        let stale = sample_finding("old-bug", "src/db.rs", 12, 12, "old_ev", None);
        let fp_stale = finding_fingerprint(&stale);

        Mock::given(method("GET"))
            .and(path("/repos/acme/app/pulls/7"))
            .respond_with(ResponseTemplate::new(200).set_body_string(SAMPLE_DIFF))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/repos/acme/app/pulls/7/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "id": 202,
                    "body": format!("<!-- clausura-finding:{fp_stale} -->\n**Error · `old-bug`**")
                }
            ])))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/repos/acme/app/issues/7/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/repos/acme/app/issues/7/comments"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 999})))
            .expect(1)
            .mount(&server)
            .await;

        // Incomplete run with 0 findings must NOT resolve comment 202!
        let report = make_report(vec![], RunStatus::Incomplete, 2);
        let opts = PublishOptions {
            platform: ReviewPlatform::GitHub,
            repo: Some("acme/app".into()),
            pr_number: Some(7),
            token: Some("ghs_test".into()),
            api_url: Some(server.uri()),
            commit_sha: Some("1234567".into()),
            ..Default::default()
        };

        let outcome = publish_review(&report, &opts).await.unwrap();
        assert_eq!(outcome.resolved_stale, 0);
        assert!(outcome.created_overview);
    }

    #[tokio::test]
    async fn test_gitlab_publish_posts_inline_discussion_resolves_stale_and_creates_note() {
        let server = MockServer::start().await;

        let new_f = sample_finding(
            "sql-injection",
            "src/db.rs",
            9,
            10,
            "new_ev",
            Some("    exec_safe(id);"),
        );
        let stale_f = sample_finding("old-bug", "src/db.rs", 12, 12, "old_ev", None);
        let fp_stale = finding_fingerprint(&stale_f);

        Mock::given(method("GET"))
            .and(path("/api/v4/projects/acme%2Fapp/merge_requests/15/changes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "diff_refs": {
                    "base_sha": "aaa111",
                    "start_sha": "bbb222",
                    "head_sha": "ccc333"
                },
                "changes": [{
                    "old_path": "src/db.rs",
                    "new_path": "src/db.rs",
                    "deleted_file": false,
                    "diff": "@@ -8,5 +8,6 @@ fn query(id: &str) {\n     let prefix = \"u_\";\n-    let q = \"SELECT 1\";\n+    let q = format!(\"SELECT * FROM users WHERE id = '{}'\", id);\n+    exec(&q);\n     println!(\"done\");\n }\n"
                }]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path(
                "/api/v4/projects/acme%2Fapp/merge_requests/15/discussions",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "id": "disc-old",
                    "notes": [{
                        "id": 1,
                        "resolved": false,
                        "body": format!("<!-- clausura-finding:{fp_stale} -->\nold")
                    }]
                }
            ])))
            .mount(&server)
            .await;

        Mock::given(method("PUT"))
            .and(path(
                "/api/v4/projects/acme%2Fapp/merge_requests/15/discussions/disc-old",
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "disc-old"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path(
                "/api/v4/projects/acme%2Fapp/merge_requests/15/discussions",
            ))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": "disc-new"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/api/v4/projects/acme%2Fapp/merge_requests/15/notes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/api/v4/projects/acme%2Fapp/merge_requests/15/notes"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 77})))
            .expect(1)
            .mount(&server)
            .await;

        let report = make_report(vec![new_f], RunStatus::Complete, 1);
        let opts = PublishOptions {
            platform: ReviewPlatform::GitLab,
            repo: Some("acme/app".into()),
            pr_number: Some(15),
            token: Some("glpat-test".into()),
            api_url: Some(format!("{}/api/v4", server.uri())),
            ..Default::default()
        };

        let outcome = publish_review(&report, &opts).await.unwrap();
        assert_eq!(outcome.posted_inline, 1);
        assert_eq!(outcome.resolved_stale, 1);
        assert!(outcome.created_overview);

        let requests = server.received_requests().await.unwrap();
        let disc_req = requests
            .iter()
            .find(|r| {
                r.method.as_str() == "POST"
                    && r.url.path() == "/api/v4/projects/acme%2Fapp/merge_requests/15/discussions"
            })
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&disc_req.body).unwrap();
        assert_eq!(payload["position"]["new_line"], 10);
        assert!(
            payload["position"].get("old_line").is_none(),
            "added '+' lines must omit old_line"
        );
        assert!(payload["body"]
            .as_str()
            .unwrap()
            .contains("```suggestion:-1+0\n    exec_safe(id);\n```"));
    }

    #[tokio::test]
    async fn test_gitlab_stale_head_aborts_and_renamed_context_lines_preserve_coordinates() {
        let server = MockServer::start().await;

        // Context line `println!("done");` in SAMPLE_DIFF is old_line=11, new_line=12,
        // inside a renamed file `src/legacy_db.rs -> src/db.rs`.
        Mock::given(method("GET"))
            .and(path("/api/v4/projects/acme%2Fapp/merge_requests/99/changes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "diff_refs": {
                    "base_sha": "aaa111",
                    "start_sha": "bbb222",
                    "head_sha": "newer_commit_sha"
                },
                "changes": [{
                    "old_path": "src/legacy_db.rs",
                    "new_path": "src/db.rs",
                    "deleted_file": false,
                    "diff": "@@ -8,5 +8,6 @@ fn query(id: &str) {\n     let prefix = \"u_\";\n-    let q = \"SELECT 1\";\n+    let q = format!(\"SELECT * FROM users WHERE id = '{}'\", id);\n+    exec(&q);\n     println!(\"done\");\n }\n"
                }]
            })))
            .mount(&server)
            .await;

        // 1. Stale commit_sha ("older_reviewed_sha" != "newer_commit_sha") must abort before
        //    resolving discussions or posting stale fixes!
        let ctx_finding = sample_finding("ctx-issue", "src/db.rs", 12, 12, "println", None);
        let report = make_report(vec![ctx_finding], RunStatus::Complete, 1);
        let stale_opts = PublishOptions {
            platform: ReviewPlatform::GitLab,
            repo: Some("acme/app".into()),
            pr_number: Some(99),
            token: Some("glpat-test".into()),
            api_url: Some(format!("{}/api/v4", server.uri())),
            commit_sha: Some("older_reviewed_sha".into()),
            ..Default::default()
        };
        let err = publish_review(&report, &stale_opts).await.unwrap_err();
        assert!(err.contains("moved from reviewed commit older_reviewed_sha to newer_commit_sha"));

        // 2. Matching commit_sha ("newer_commit_sha") posts with old_path="src/legacy_db.rs"
        //    and BOTH old_line=11 and new_line=12 for the unchanged context line!
        Mock::given(method("GET"))
            .and(path(
                "/api/v4/projects/acme%2Fapp/merge_requests/99/discussions",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(
                "/api/v4/projects/acme%2Fapp/merge_requests/99/discussions",
            ))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": "disc-ctx"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v4/projects/acme%2Fapp/merge_requests/99/notes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v4/projects/acme%2Fapp/merge_requests/99/notes"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 88})))
            .expect(1)
            .mount(&server)
            .await;

        let match_opts = PublishOptions {
            commit_sha: Some("newer_commit_sha".into()),
            ..stale_opts
        };
        let outcome = publish_review(&report, &match_opts).await.unwrap();
        assert_eq!(outcome.posted_inline, 1);

        let requests = server.received_requests().await.unwrap();
        let disc_req = requests
            .iter()
            .find(|r| {
                r.method.as_str() == "POST"
                    && r.url.path() == "/api/v4/projects/acme%2Fapp/merge_requests/99/discussions"
            })
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&disc_req.body).unwrap();
        assert_eq!(payload["position"]["old_path"], "src/legacy_db.rs");
        assert_eq!(payload["position"]["new_path"], "src/db.rs");
        assert_eq!(payload["position"]["old_line"], 11);
        assert_eq!(payload["position"]["new_line"], 12);
    }

    #[tokio::test]
    async fn test_artifact_loading_rejects_legacy_summary_and_preserves_sarif_verdict() {
        let tmp = tempfile::TempDir::new().unwrap();

        // 1. Legacy summary without `findings` array must be rejected when `--sarif` is omitted.
        let legacy_summary = tmp.path().join("legacy-summary.json");
        std::fs::write(
            &legacy_summary,
            r#"{"task_id":"t","status":"complete","findings_count":3,"exit_code":1}"#,
        )
        .unwrap();
        let err = load_artifact_report(None, Some(&legacy_summary), None).unwrap_err();
        assert!(err.contains("does not include a `findings` array"));

        // 2. Clausura SARIF with recorded gate verdict (`exit_code = 1` on a Warning-only gate!)
        //    preserves `exit_code = 1` and `verdict_known = true` even without `--summary`.
        let warn_finding = Finding {
            id: Uuid::new_v4(),
            rule_id: "warn-gate".into(),
            severity: Severity::Warning,
            message: "gated warning".into(),
            location: None,
            evidence: "x".into(),
            suggestion: None,
        };
        let violations = vec![RuleViolation {
            rule_id: "warn-gate".into(),
            description: "Zero warnings allowed".into(),
            actual_count: 1,
            max_allowed: 0,
            action: GateAction::Fail,
        }];
        let sarif_with_verdict = tmp.path().join("clausura.sarif");
        SarifFormatter::write_to_file_with_verdict(
            &[warn_finding],
            &sarif_with_verdict,
            false,
            None,
            Some(1),
            &violations,
        )
        .unwrap();

        let loaded = load_artifact_report(Some(&sarif_with_verdict), None, None).unwrap();
        assert!(loaded.verdict_known);
        assert_eq!(loaded.report.exit_code, 1);
        assert_eq!(loaded.report.violations.len(), 1);
        assert_eq!(
            ReviewEventPolicy::Auto.github_event(&loaded.report),
            "REQUEST_CHANGES"
        );

        // 3. External SARIF without gate verdict sets `verdict_known = false` and refuses `--review-event auto`.
        let bare_sarif = tmp.path().join("external.sarif");
        std::fs::write(
            &bare_sarif,
            r#"{"version":"2.1.0","runs":[{"tool":{"driver":{"name":"Other"}},"results":[]}]}"#,
        )
        .unwrap();
        let bare_loaded = load_artifact_report(Some(&bare_sarif), None, None).unwrap();
        assert!(!bare_loaded.verdict_known);
        let auto_err = publish_review(
            &bare_loaded.report,
            &PublishOptions {
                platform: ReviewPlatform::GitHub,
                event_policy: ReviewEventPolicy::Auto,
                dry_run: true,
                verdict_known: bare_loaded.verdict_known,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(auto_err.contains("Gate verdict is absent"));
    }

    #[tokio::test]
    async fn test_parallel_tasks_isolate_overview_comments_and_inline_threads() {
        let server = MockServer::start().await;

        let sec_finding = sample_finding("sql-injection", "src/db.rs", 10, 11, "sec_ev", None);
        let any_finding = sample_finding("no-any", "src/db.rs", 9, 9, "any_ev", None);
        let fp_sec = finding_fingerprint(&sec_finding);
        let fp_any = finding_fingerprint(&any_finding);

        Mock::given(method("GET"))
            .and(path("/repos/acme/app/pulls/55"))
            .and(header("Accept", "application/vnd.github.v3.diff"))
            .respond_with(ResponseTemplate::new(200).set_body_string(SAMPLE_DIFF))
            .mount(&server)
            .await;

        // PR already has an active inline comment AND an overview comment from
        // `server-security-audit`, plus a stale inline comment from `no-any-type-check`.
        Mock::given(method("GET"))
            .and(path("/repos/acme/app/pulls/55/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "id": 301,
                    "body": format!("<!-- clausura-finding:{fp_sec} --> <!-- clausura-task:server-security-audit -->\n**Error · `sql-injection`**")
                },
                {
                    "id": 302,
                    "body": format!("<!-- clausura-finding:{fp_any} --> <!-- clausura-task:no-any-type-check -->\n**Error · `no-any`**")
                }
            ])))
            .mount(&server)
            .await;

        // Only `no-any-type-check`'s own stale comment (302) may be resolved;
        // `server-security-audit`'s active comment (301) must NEVER be touched!
        Mock::given(method("PATCH"))
            .and(path("/repos/acme/app/pulls/comments/302"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": 302})))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/repos/acme/app/issues/55/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "id": 701,
                    "body": "<!-- clausura-review -->\n<!-- clausura-review-task:server-security-audit -->\n### Clausura Review — server-security-audit\nPassed"
                }
            ])))
            .mount(&server)
            .await;

        // `no-any-type-check` must POST a separate overview comment instead of
        // overwriting `server-security-audit`'s comment 701.
        Mock::given(method("POST"))
            .and(path("/repos/acme/app/issues/55/comments"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 702})))
            .expect(1)
            .mount(&server)
            .await;

        let clean_report = make_report(vec![], RunStatus::Complete, 0);
        let opts = PublishOptions {
            platform: ReviewPlatform::GitHub,
            repo: Some("acme/app".into()),
            pr_number: Some(55),
            token: Some("ghs_test".into()),
            api_url: Some(server.uri()),
            commit_sha: Some("abcdef1234567890".into()),
            task_name: "no-any-type-check".into(),
            ..Default::default()
        };

        let outcome = publish_review(&clean_report, &opts).await.unwrap();
        assert_eq!(outcome.resolved_stale, 1);
        assert!(outcome.created_overview);
        assert!(!outcome.updated_overview);
        assert!(outcome
            .overview_markdown
            .contains("<!-- clausura-review-task:no-any-type-check -->"));
        assert_eq!(normalize_task_slug("Foo -- Bar / Baz"), "foo-bar-/-baz");
    }

    #[test]
    fn test_aggregated_batch_summary_failed_status_maps_cleanly() {
        let tmp = tempfile::TempDir::new().unwrap();
        let sarif = tmp.path().join("merged.sarif");
        SarifFormatter::write_to_file_with_verdict(&[], &sarif, false, None, None, &[]).unwrap();

        // 1. All batches completed, one violated a fail gate -> RunStatus::Complete, exit_code = 1.
        let gate_fail_summary = tmp.path().join("gate-fail.json");
        std::fs::write(
            &gate_fail_summary,
            r#"{
                "task_id": "task-server-security-audit",
                "status": "failed",
                "exit_code": 1,
                "batches": [
                    {"prefix": "b1", "ok": false, "returncode": 1, "status": "complete", "exit_code": 1},
                    {"prefix": "b2", "ok": true, "returncode": 0, "status": "complete", "exit_code": 0}
                ]
            }"#,
        )
        .unwrap();
        let loaded = load_artifact_report(Some(&sarif), Some(&gate_fail_summary), None).unwrap();
        assert_eq!(loaded.report.status, RunStatus::Complete);
        assert_eq!(loaded.report.exit_code, 1);
        assert!(loaded.verdict_known);

        // 2. One batch was incomplete -> RunStatus::Incomplete (must not auto-resolve threads).
        let incomplete_summary = tmp.path().join("incomplete-batch.json");
        std::fs::write(
            &incomplete_summary,
            r#"{
                "task_id": "task-server-security-audit",
                "status": "failed",
                "exit_code": 1,
                "batches": [
                    {"prefix": "b1", "ok": true, "returncode": 0, "status": "complete", "exit_code": 0},
                    {"prefix": "b2", "ok": false, "returncode": 2, "status": "incomplete", "exit_code": 2}
                ]
            }"#,
        )
        .unwrap();
        let loaded_inc =
            load_artifact_report(Some(&sarif), Some(&incomplete_summary), None).unwrap();
        assert_eq!(loaded_inc.report.status, RunStatus::Incomplete);

        // 3. One batch crashed / missing summary -> RunStatus::Error.
        let crash_summary = tmp.path().join("crash-batch.json");
        std::fs::write(
            &crash_summary,
            r#"{
                "task_id": "task-server-security-audit",
                "status": "failed",
                "exit_code": 1,
                "batches": [
                    {"prefix": "b1", "ok": false, "returncode": 2, "status": null, "exit_code": null}
                ]
            }"#,
        )
        .unwrap();
        let loaded_err = load_artifact_report(Some(&sarif), Some(&crash_summary), None).unwrap();
        assert_eq!(loaded_err.report.status, RunStatus::Error);
    }
}
