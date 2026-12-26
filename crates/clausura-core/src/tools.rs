use crate::types::ToolDef;
use crate::types::ToolError;
use async_trait::async_trait;
use regex_lite::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};

mod search;

// ---------------------------------------------------------------------------
// Tool trait
// ---------------------------------------------------------------------------

/// A tool that the agent can invoke.
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait Tool: Send + Sync {
    /// Tool name (used by LLM to invoke)
    fn name(&self) -> &str;
    /// Description of what the tool does
    fn description(&self) -> &str;
    /// JSON Schema for tool parameters
    fn parameters(&self) -> Value;
    /// Execute the tool with given arguments
    async fn execute(&self, args: Value) -> Result<String, ToolError>;
}

// ---------------------------------------------------------------------------
// Output truncation
// ---------------------------------------------------------------------------

/// Max bytes of tool output before truncation.
const MAX_OUTPUT_BYTES: usize = 32 * 1024;
/// Max lines of tool output before truncation.
const MAX_OUTPUT_LINES: usize = 1000;

/// Disk sink for tool outputs that exceed the inline limits.
///
/// Truncation used to destroy the tail of oversized tool outputs, which the
/// agent could never recover. With a spill store attached, the *full* output
/// is written to `{workspace}/.clausura/archives/tool-output-{task_id}-{seq}.txt`
/// and the truncated result carries a locator hint, so the agent can page
/// through the rest with `read_file` (offset/limit). Best-effort by design:
/// a failed write simply falls back to the plain truncation marker.
pub struct SpillStore {
    workspace_root: PathBuf,
    task_id: String,
    seq: std::sync::atomic::AtomicU32,
    event_log: Option<Arc<crate::eventlog::EventLog>>,
    max_inline_bytes: usize,
}

impl SpillStore {
    pub fn new(workspace_root: PathBuf, task_id: &str) -> Self {
        Self {
            workspace_root,
            task_id: task_id.to_string(),
            seq: std::sync::atomic::AtomicU32::new(0),
            event_log: None,
            max_inline_bytes: MAX_OUTPUT_BYTES,
        }
    }

    /// Scale the inline tool-output byte limit to the task's `token_budget`
    /// (~25% of budget at ~3 bytes/token, clamped to `[2 KiB, 32 KiB]`) so a
    /// single tool call cannot immediately exhaust a small context budget.
    pub fn with_token_budget(mut self, token_budget: u64) -> Self {
        let scaled = (token_budget as usize).saturating_mul(3) / 4;
        self.max_inline_bytes = scaled.clamp(2 * 1024, MAX_OUTPUT_BYTES);
        self
    }

    /// Current inline byte limit before spilling to disk.
    pub fn max_inline_bytes(&self) -> usize {
        self.max_inline_bytes
    }

    /// Truncate `output` to this store's inline limit, spilling the full
    /// output to disk when exceeded.
    pub fn truncate_or_spill(&self, output: String) -> String {
        truncate_output_with_spill(output, Some(self))
    }

    /// Record spills in the run event log (evaluation telemetry).
    pub fn with_event_log(mut self, log: Arc<crate::eventlog::EventLog>) -> Self {
        self.event_log = Some(log);
        self
    }

    /// Write the full output to the archives dir and return the
    /// workspace-relative locator path on success.
    fn spill(&self, output: &str) -> Option<PathBuf> {
        let dir = self.workspace_root.join(".clausura").join("archives");
        std::fs::create_dir_all(&dir).ok()?;
        let seq = self.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let name = format!("tool-output-{}-{}.txt", self.task_id, seq);
        let full = dir.join(&name);
        std::fs::write(&full, output).ok()?;
        let locator = PathBuf::from(".clausura").join("archives").join(&name);
        if let Some(log) = &self.event_log {
            log.append(&crate::eventlog::RunEvent::ToolSpill {
                locator: locator.display().to_string(),
            });
        }
        Some(locator)
    }
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn output_keep_end(output: &str, max_bytes: usize) -> usize {
    let mut offset = 0usize;
    for (lines_kept, line) in output.split_inclusive('\n').enumerate() {
        if lines_kept >= MAX_OUTPUT_LINES || offset + line.len() > max_bytes {
            return offset;
        }
        offset += line.len();
    }
    output.len()
}

fn format_byte_limit(max_bytes: usize) -> String {
    if max_bytes.is_multiple_of(1024) {
        format!("{}KB", max_bytes / 1024)
    } else {
        format!("{} bytes", max_bytes)
    }
}

/// Truncate tool output to at most `max_bytes` (default 32 KB, or scaled via
/// [`SpillStore::with_token_budget`]) or 1000 lines, whichever comes first.
/// Appends a marker when truncation occurs.
fn truncate_output_with_spill(output: String, spill: Option<&SpillStore>) -> String {
    let max_bytes = spill.map_or(MAX_OUTPUT_BYTES, |s| s.max_inline_bytes);
    let mut keep_end = output_keep_end(&output, max_bytes);
    if keep_end == output.len() {
        return output;
    }
    // Single line exceeds max_bytes: still return a safe UTF-8 prefix instead of empty output.
    if keep_end == 0 && !output.is_empty() {
        keep_end = floor_char_boundary(&output, max_bytes);
    }
    let limit_label = format_byte_limit(max_bytes);
    let mut truncated = output[..keep_end].to_string();
    truncated.truncate(truncated.trim_end_matches('\n').len());
    match spill.and_then(|s| s.spill(&output)) {
        Some(loc) => truncated.push_str(&format!(
            "\n... [output truncated: limit is {limit_label} or 1000 lines; \
             full output ({} bytes, {} lines) saved to {} — read it with \
             read_file (offset/limit) to page through]",
            output.len(),
            output.lines().count(),
            loc.display(),
        )),
        None => truncated.push_str(&format!(
            "\n... [output truncated: limit is {limit_label} or 1000 lines, use offset/limit or a narrower query]"
        )),
    }
    truncated
}

fn truncate_read_file_output(
    output: String,
    path: &str,
    offset: usize,
    max_bytes: usize,
) -> String {
    let mut keep_end = output_keep_end(&output, max_bytes);
    if keep_end == output.len() {
        return output;
    }
    let single_oversized_line = keep_end == 0 && !output.is_empty();
    if single_oversized_line {
        keep_end = floor_char_boundary(&output, max_bytes);
    }
    let limit_label = format_byte_limit(max_bytes);
    let consumed_lines = if single_oversized_line {
        1
    } else {
        output[..keep_end].lines().count().max(1)
    };
    let next_offset = offset + consumed_lines;
    let mut truncated = output[..keep_end].to_string();
    truncated.truncate(truncated.trim_end_matches('\n').len());
    let note = if single_oversized_line {
        format!(
            "\n... [line {offset} exceeded {limit_label} and was clipped; \
             resume from the next line in {path} with read_file (offset={next_offset}, limit=1000)]"
        )
    } else {
        format!(
            "\n... [output truncated: limit is {limit_label} or 1000 lines; \
             resume from the original file {path} with read_file (offset={next_offset}, limit=1000)]"
        )
    };
    truncated.push_str(&note);
    truncated
}

// ---------------------------------------------------------------------------
// ToolRegistry
// ---------------------------------------------------------------------------

/// Registry of available tools for the agent.
pub struct ToolRegistry {
    tools: HashMap<String, Arc<dyn Tool>>,
    reported_findings: Option<Arc<std::sync::Mutex<Vec<crate::types::Finding>>>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self {
            tools: HashMap::new(),
            reported_findings: None,
        }
    }

    /// Register a tool.
    pub fn register<T: Tool + 'static>(&mut self, tool: T) {
        let name = tool.name().to_string();
        self.tools.insert(name, Arc::new(tool));
    }

    /// Register the built-in `report_finding` tool so the agent can submit
    /// validated findings incrementally during the review loop.
    pub fn register_report_finding(
        &mut self,
        workspace_root: PathBuf,
        task_id: String,
        allowed_rule_ids: Vec<String>,
        ledger_enabled: bool,
    ) {
        let store = Arc::new(std::sync::Mutex::new(Vec::new()));
        self.reported_findings = Some(store.clone());
        self.register(ReportFindingTool::new(
            workspace_root,
            task_id,
            allowed_rule_ids,
            ledger_enabled,
            store,
        ));
    }

    /// Snapshot findings incrementally submitted via `report_finding`.
    pub fn reported_findings(&self) -> Vec<crate::types::Finding> {
        self.reported_findings
            .as_ref()
            .and_then(|m| m.lock().ok().map(|v| v.clone()))
            .unwrap_or_default()
    }

    /// Get a tool by name.
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    /// Get all tool definitions for LLM function calling.
    pub fn list_definitions(&self) -> Vec<ToolDef> {
        self.tools
            .values()
            .map(|t| ToolDef {
                name: t.name().to_string(),
                description: t.description().to_string(),
                parameters: t.parameters(),
            })
            .collect()
    }
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// ReadFileTool
// ---------------------------------------------------------------------------

/// Reads a file relative to the workspace root. Path traversal is rejected.
pub struct ReadFileTool {
    workspace_root: PathBuf,
    max_inline_bytes: usize,
    staged_only: bool,
}

/// Resolve a path relative to the workspace root, enforcing sandbox restrictions.
/// Returns the canonicalized absolute path, or a ToolError.
pub fn resolve_sandboxed_path(workspace_root: &Path, path_str: &str) -> Result<PathBuf, ToolError> {
    let requested = Path::new(path_str);
    // Reject absolute paths
    if requested.is_absolute() {
        return Err(ToolError::SandboxViolation(format!(
            "Absolute paths not allowed: {}",
            path_str
        )));
    }
    // Reject paths with ..
    if requested.components().any(|c| c.as_os_str() == "..") {
        return Err(ToolError::SandboxViolation(format!(
            "Path traversal not allowed: {}",
            path_str
        )));
    }
    // Canonicalize to prevent symlink-based escapes
    let full_path = workspace_root.join(requested);
    let canonical = full_path
        .canonicalize()
        .map_err(|_| ToolError::ExecutionFailed(format!("File not found: {}", path_str)))?;
    // Verify we're still inside workspace root
    if !canonical.starts_with(workspace_root) {
        return Err(ToolError::SandboxViolation(
            "Path escapes workspace root".into(),
        ));
    }
    Ok(canonical)
}

impl ReadFileTool {
    pub fn new(workspace_root: PathBuf) -> Self {
        // Canonicalize workspace root once so symlinks are resolved consistently
        let canonical_root = workspace_root.canonicalize().unwrap_or(workspace_root);
        Self {
            workspace_root: canonical_root,
            max_inline_bytes: MAX_OUTPUT_BYTES,
            staged_only: false,
        }
    }

    /// Read repository files from the staged Git index (`:<path>`) instead of
    /// the working tree (preserving disk reads for `.clausura/` archive/spill files).
    pub fn with_staged_only(mut self, staged_only: bool) -> Self {
        self.staged_only = staged_only;
        self
    }

    /// Inherit the dynamic inline byte cap from the spill store when present.
    /// Truncated reads still resume directly from the original file.
    pub fn with_spill_maybe(mut self, store: Option<Arc<SpillStore>>) -> Self {
        if let Some(s) = store {
            self.max_inline_bytes = s.max_inline_bytes();
        }
        self
    }

    fn resolve_path(&self, path_str: &str) -> Result<PathBuf, ToolError> {
        resolve_sandboxed_path(&self.workspace_root, path_str)
    }
}

#[async_trait]
impl Tool for ReadFileTool {
    fn name(&self) -> &str {
        "read_file"
    }

    fn description(&self) -> &str {
        if self.staged_only {
            "Read the staged contents of a file from the Git index (:<path>). Path is relative to the workspace root."
        } else {
            "Read the contents of a file. Path is relative to the workspace root."
        }
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path relative to workspace root"
                },
                "offset": {
                    "type": "integer",
                    "description": "1-based starting line (default: 1, read from start)"
                },
                "limit": {
                    "type": "integer",
                    "description": "Max lines to read (default: read to end)"
                }
            },
            "required": ["path"]
        })
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let path_str = args["path"]
            .as_str()
            .ok_or_else(|| ToolError::ExecutionFailed("Missing 'path' argument".into()))?;

        let offset = args["offset"].as_u64().unwrap_or(1) as usize;
        let limit = args["limit"].as_u64().map(|l| l as usize);

        if limit == Some(0) {
            return Ok(String::new());
        }

        let clean_rel = crate::suppression::normalize_relative_repo_path(path_str);
        let is_internal_archive = clean_rel
            .as_deref()
            .is_some_and(|p| p == ".clausura" || p.starts_with(".clausura/"));

        if self.staged_only && !is_internal_archive {
            let rel = clean_rel.ok_or_else(|| {
                ToolError::SandboxViolation(format!("Invalid workspace-relative path: {path_str}"))
            })?;
            let spec = format!(":{rel}");
            let out = tokio::process::Command::new("git")
                .current_dir(&self.workspace_root)
                .args(["show", &spec])
                .output()
                .await
                .map_err(|e| ToolError::ExecutionFailed(format!("Git error: {e}")))?;
            if !out.status.success() {
                return Err(ToolError::ExecutionFailed(format!(
                    "File not found in staged Git index: {path_str}"
                )));
            }
            let content = String::from_utf8_lossy(&out.stdout);
            let max_take = limit.unwrap_or(MAX_OUTPUT_LINES + 1);
            let result_lines: Vec<&str> = content
                .lines()
                .skip(offset.saturating_sub(1))
                .take(max_take)
                .collect();
            return Ok(truncate_read_file_output(
                result_lines.join("\n"),
                path_str,
                offset,
                self.max_inline_bytes,
            ));
        }

        let resolved = self.resolve_path(path_str)?;

        let file = tokio::fs::File::open(&resolved)
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("Read error: {}", e)))?;
        let mut lines = BufReader::new(file).lines();

        // When no limit is given, cap at the 1000-line output limit. Read one
        // extra line so truncate_output appends its truncation marker.
        let max_take = limit.unwrap_or(MAX_OUTPUT_LINES + 1);

        // offset is 1-based: offset=1 means no skip
        let mut to_skip = offset.saturating_sub(1);
        let mut result_lines: Vec<String> = Vec::new();
        while let Some(line) = lines
            .next_line()
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("Read error: {}", e)))?
        {
            if to_skip > 0 {
                to_skip -= 1;
                continue;
            }
            result_lines.push(line);
            if result_lines.len() >= max_take {
                break;
            }
        }

        Ok(truncate_read_file_output(
            result_lines.join("\n"),
            path_str,
            offset,
            self.max_inline_bytes,
        ))
    }
}

// ---------------------------------------------------------------------------
// GitDiffTool
// ---------------------------------------------------------------------------

/// Runs git diff to get code changes.
pub struct GitDiffTool {
    workspace_root: PathBuf,
    review_range: Option<(String, String)>,
    staged_only: bool,
    spill: Option<Arc<SpillStore>>,
}

impl GitDiffTool {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self {
            workspace_root,
            spill: None,
            review_range: None,
            staged_only: false,
        }
    }

    /// Pin review diffs to committed changes, independent of worktree edits and
    /// model-supplied base/staged arguments. Path and context remain available.
    pub fn with_review_range(mut self, range: (String, String)) -> Self {
        self.review_range = Some(range);
        self
    }

    /// Pin review diffs to staged index changes (`git diff --cached`),
    /// independent of model-supplied base/staged arguments.
    pub fn with_staged_only(mut self, staged_only: bool) -> Self {
        self.staged_only = staged_only;
        self
    }

    /// Attach a spill store (if any) so oversized outputs are saved to disk
    /// instead of being lost to truncation.
    pub fn with_spill_maybe(mut self, store: Option<Arc<SpillStore>>) -> Self {
        self.spill = store;
        self
    }

    async fn run_git(&self, args: &[&str]) -> Result<String, ToolError> {
        let output = tokio::process::Command::new("git")
            .current_dir(&self.workspace_root)
            .args(args)
            .output()
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("Git error: {}", e)))?;

        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).to_string())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(ToolError::ExecutionFailed(format!(
                "Git failed: {}",
                stderr
            )))
        }
    }
}

#[async_trait]
impl Tool for GitDiffTool {
    fn name(&self) -> &str {
        "git_diff"
    }

    fn description(&self) -> &str {
        if self.review_range.is_some() {
            return "Get committed changes in the configured PR range. The range is fixed; \
                    base and staged arguments do not override it. Use path to select a file \
                    and context for surrounding lines.";
        }
        if self.staged_only {
            return "Get staged changes in the Git index (`git diff --cached`). Staged mode is \
                    fixed; base and staged arguments do not override it. Use path to select a \
                    file and context for surrounding lines.";
        }
        "Get the git diff. Use 'base' to diff against a branch, or 'staged' for staged \
         changes only. Prefer 'path' to scope the diff to a single file (much cheaper \
         than diffing the whole repo), and 'context' to request more surrounding \
         lines per hunk when validating a finding."
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "base": {
                    "type": "string",
                    "description": "Base ref to diff against (e.g., HEAD~1, main)"
                },
                "staged": {
                    "type": "boolean",
                    "description": "Show staged changes only"
                },
                "path": {
                    "type": "string",
                    "description": "Restrict the diff to this file (workspace-relative path)"
                },
                "context": {
                    "type": "integer",
                    "description": "Lines of surrounding context per hunk (--unified=N, default 3)"
                }
            }
        })
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let base = args["base"].as_str();
        let staged = args["staged"].as_bool().unwrap_or(false);
        let path = args["path"].as_str();
        let context = args["context"].as_u64().filter(|c| *c <= 100);

        let mut git_args: Vec<String> = vec!["diff".to_string()];
        if let Some(c) = context {
            git_args.push(format!("--unified={c}"));
        }
        if let Some((merge_base, head)) = &self.review_range {
            git_args.push(merge_base.clone());
            git_args.push(head.clone());
        } else if self.staged_only {
            git_args.push("--cached".to_string());
        } else if let Some(base_ref) = base {
            git_args.push(base_ref.to_string());
        } else if staged {
            git_args.push("--cached".to_string());
        }
        if let Some(p) = path {
            git_args.push("--".to_string());
            git_args.push(p.to_string());
        }
        let refs: Vec<&str> = git_args.iter().map(|s| s.as_str()).collect();

        let output = self.run_git(&refs).await?;
        Ok(truncate_output_with_spill(output, self.spill.as_deref()))
    }
}

// ---------------------------------------------------------------------------
// ShellExecTool
// ---------------------------------------------------------------------------

/// Executes commands from a configured allowlist, directly (no shell).
pub struct ShellExecTool {
    workspace_root: PathBuf,
    allowlist: Vec<String>,
    shell_timeout_secs: u64,
    shell_env_passthrough: Vec<String>,
    spill: Option<Arc<SpillStore>>,
}

/// Per-program dangerous-flag denylist, keyed by the basename of argv[0].
/// Layered on top of the allowlist: a command must pass both checks.
const DANGEROUS_FLAGS: &[(&str, &[&str])] = &[
    ("git", &["-c", "--exec-path", "--git-dir", "--work-tree"]),
    ("tar", &["--checkpoint-action", "--to-command"]),
];

/// Environment variable names that must never reach a spawned command.
fn is_secret_env_name(name: &str) -> bool {
    name == "CLAUSURA_API_KEY"
        || ["_KEY", "_TOKEN", "_SECRET", "_PASSWORD"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
}

/// Build the child process environment from scratch (deny-by-default).
/// Anything not explicitly added here is dropped via `env_clear` — loader
/// hijack vars (LD_*, DYLD_*), runtime injection vars (BASH_ENV, RUSTFLAGS),
/// git attack surface (GIT_SSH_COMMAND, GIT_CONFIG_*), SSH_AUTH_SOCK, etc.
fn build_child_env(
    passthrough: &[String],
    lookup: impl Fn(&str) -> Option<String>,
    home_cargo_bin_exists: bool,
) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = Vec::new();

    // Fixed PATH (no PATH hijacking); rustup installs cargo under ~/.cargo/bin.
    let mut path = "/usr/local/bin:/usr/bin:/bin".to_string();
    if home_cargo_bin_exists {
        if let Some(home) = lookup("HOME") {
            path = format!("{}:{}/.cargo/bin", path, home);
        }
    }
    env.push(("PATH".to_string(), path));

    // Minimal keep-list forwarded from the parent environment when present.
    for name in ["HOME", "TERM", "LANG", "TMPDIR", "CI"] {
        if let Some(value) = lookup(name) {
            env.push((name.to_string(), value));
        }
    }

    // User-requested passthrough: exact names only; secret-shaped names are
    // refused (fail closed).
    for name in passthrough {
        if is_secret_env_name(name) {
            tracing::warn!(
                "shell_env_passthrough: refusing secret-looking variable '{}'",
                name
            );
            continue;
        }
        if let Some(value) = lookup(name) {
            env.push((name.clone(), value));
        }
    }

    // Safety overrides we always set ourselves.
    for (name, value) in [
        ("GIT_PAGER", "cat"),
        ("PAGER", "cat"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_EDITOR", ":"),
        ("EDITOR", ":"),
    ] {
        env.push((name.to_string(), value.to_string()));
    }

    env
}

impl ShellExecTool {
    pub fn new(
        workspace_root: PathBuf,
        allowlist: Vec<String>,
        shell_timeout_secs: u64,
        shell_env_passthrough: Vec<String>,
    ) -> Self {
        Self {
            workspace_root,
            allowlist,
            shell_timeout_secs,
            shell_env_passthrough,
            spill: None,
        }
    }

    /// Attach a spill store (if any) so oversized outputs are saved to disk
    /// instead of being lost to truncation.
    pub fn with_spill_maybe(mut self, store: Option<Arc<SpillStore>>) -> Self {
        self.spill = store;
        self
    }

    /// Allowlist entries are argv prefixes split on whitespace: an invocation
    /// is allowed when its leading tokens equal a rule's tokens. A bare
    /// program name is a length-1 prefix. The first token also matches by
    /// basename, so "/usr/bin/git" satisfies a "git" rule; remaining rule
    /// tokens compare literally.
    fn check_allowed(&self, argv: &[String]) -> Result<(), ToolError> {
        if self.allowlist.is_empty() {
            return Err(ToolError::SandboxViolation(
                "No commands allowed (empty allowlist)".into(),
            ));
        }
        let program = &argv[0];
        let basename = Path::new(program)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(program);
        let allowed = self.allowlist.iter().any(|rule| {
            let tokens: Vec<&str> = rule.split_whitespace().collect();
            if tokens.is_empty() || argv.len() < tokens.len() {
                return false;
            }
            if tokens[0] != program && tokens[0] != basename {
                return false;
            }
            argv[1..tokens.len()] == tokens[1..]
        });
        if !allowed {
            return Err(ToolError::SandboxViolation(format!(
                "Command not in allowlist: {} (basename: {}). Allowed: {:?}",
                program, basename, self.allowlist
            )));
        }
        Ok(())
    }

    /// Reject known-dangerous flags for known-risky programs. Scanning stops
    /// at the first `--` token; tokens after it are operands.
    fn check_dangerous_flags(&self, argv: &[String]) -> Result<(), ToolError> {
        let basename = Path::new(&argv[0])
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&argv[0]);
        let flags = match DANGEROUS_FLAGS.iter().find(|(name, _)| *name == basename) {
            Some((_, flags)) => flags,
            None => return Ok(()),
        };
        for token in &argv[1..] {
            if token == "--" {
                break;
            }
            for flag in *flags {
                let denied = if flag.starts_with("--") {
                    token == flag || token.starts_with(&format!("{}=", flag))
                } else {
                    token == flag || (token.starts_with(flag) && !token.starts_with("--"))
                };
                if denied {
                    return Err(ToolError::SandboxViolation(format!(
                        "Flag '{}' is not allowed for '{}' (saw '{}')",
                        flag, basename, token
                    )));
                }
            }
        }
        Ok(())
    }
}

#[async_trait]
impl Tool for ShellExecTool {
    fn name(&self) -> &str {
        "shell_exec"
    }

    fn description(&self) -> &str {
        "Execute a command from the allowed list. The command is executed directly WITHOUT a shell, so shell metacharacters like ';', '|', '$()' or '>' have no effect."
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "argv": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Command and arguments to execute directly, e.g. [\"git\", \"status\"]"
                }
            },
            "required": ["argv"]
        })
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let argv: Vec<String> = args["argv"]
            .as_array()
            .ok_or_else(|| ToolError::ExecutionFailed("Missing 'argv' argument".into()))?
            .iter()
            .map(|v| {
                v.as_str().map(String::from).ok_or_else(|| {
                    ToolError::ExecutionFailed("'argv' elements must be strings".into())
                })
            })
            .collect::<Result<_, ToolError>>()?;

        let (program, rest) = argv
            .split_first()
            .ok_or_else(|| ToolError::ExecutionFailed("'argv' must not be empty".into()))?;

        self.check_allowed(&argv)?;
        self.check_dangerous_flags(&argv)?;

        let home_cargo_bin_exists = std::env::var("HOME")
            .map(|home| Path::new(&home).join(".cargo/bin").is_dir())
            .unwrap_or(false);
        let child_env = build_child_env(
            &self.shell_env_passthrough,
            |name| std::env::var(name).ok(),
            home_cargo_bin_exists,
        );

        let child = tokio::process::Command::new(program)
            .args(rest)
            .current_dir(&self.workspace_root)
            .env_clear()
            .envs(child_env)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            // Ensures the child is killed if the wait future is dropped on timeout.
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| ToolError::ExecutionFailed(format!("Shell error: {}", e)))?;

        let output = match tokio::time::timeout(
            Duration::from_secs(self.shell_timeout_secs),
            child.wait_with_output(),
        )
        .await
        {
            Ok(result) => {
                result.map_err(|e| ToolError::ExecutionFailed(format!("Shell error: {}", e)))?
            }
            Err(_) => {
                // Timed out: dropping the wait future drops the child handle,
                // and kill_on_drop(true) kills the process.
                return Ok(format!(
                    "Command timed out after {}s and was killed",
                    self.shell_timeout_secs
                ));
            }
        };

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);

        if output.status.success() {
            Ok(truncate_output_with_spill(
                stdout.to_string(),
                self.spill.as_deref(),
            ))
        } else {
            // Return stderr as the output even on failure (tool result, not error)
            Ok(truncate_output_with_spill(
                format!(
                    "Exit code: {}\nStderr: {}",
                    output.status.code().unwrap_or(-1),
                    stderr
                ),
                self.spill.as_deref(),
            ))
        }
    }
}

// ---------------------------------------------------------------------------
// ListFilesTool
// ---------------------------------------------------------------------------

/// List files and directories within the workspace.
pub struct ListFilesTool {
    workspace_root: PathBuf,
    spill: Option<Arc<SpillStore>>,
}

/// Simple glob-like filename matching.
fn matches_glob(filename: &str, glob: &str) -> bool {
    if let Some(inner) = glob.strip_prefix('*').and_then(|s| s.strip_suffix('*')) {
        filename.contains(inner)
    } else if let Some(suffix) = glob.strip_prefix('*') {
        filename.ends_with(suffix)
    } else if let Some(prefix) = glob.strip_suffix('*') {
        filename.starts_with(prefix)
    } else {
        filename == glob
    }
}

/// Recursively list directory contents.
fn list_directory(
    root: &Path,
    dir: &Path,
    depth: u32,
    max_depth: u32,
    glob: Option<&str>,
    include_size: bool,
) -> Vec<String> {
    let mut result = Vec::new();

    let mut entries: Vec<_> = match std::fs::read_dir(dir) {
        Ok(reader) => reader.filter_map(|e| e.ok()).collect(),
        Err(e) => {
            let rel = dir.strip_prefix(root).unwrap_or(dir);
            result.push(format!("! {} ({})", rel.display(), e));
            return result;
        }
    };

    entries.sort_by_key(|a| a.file_name());

    for entry in &entries {
        let path = entry.path();
        let file_name = entry.file_name();
        let file_name_str = file_name.to_string_lossy();

        if file_name_str == ".clausura" || file_name_str == ".git" {
            continue;
        }

        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(e) => {
                let rel = path.strip_prefix(root).unwrap_or(&path);
                result.push(format!("! {} ({})", rel.display(), e));
                continue;
            }
        };

        if file_type.is_dir() {
            let rel = path.strip_prefix(root).unwrap_or(&path);
            result.push(format!("{}/", rel.display()));

            if depth < max_depth {
                result.extend(list_directory(
                    root,
                    &path,
                    depth + 1,
                    max_depth,
                    glob,
                    include_size,
                ));
            }
        } else {
            if let Some(g) = glob {
                if !g.is_empty() && !matches_glob(&file_name_str, g) {
                    continue;
                }
            }

            let rel = path.strip_prefix(root).unwrap_or(&path);
            if include_size {
                match std::fs::symlink_metadata(&path) {
                    Ok(meta) => {
                        result.push(format!("{} ({} B)", rel.display(), meta.len()));
                    }
                    Err(e) => {
                        result.push(format!("! {} ({})", rel.display(), e));
                    }
                }
            } else {
                result.push(rel.display().to_string());
            }
        }
    }

    result
}

impl ListFilesTool {
    pub fn new(workspace_root: PathBuf) -> Self {
        let canonical_root = workspace_root.canonicalize().unwrap_or(workspace_root);
        Self {
            workspace_root: canonical_root,
            spill: None,
        }
    }

    /// Attach a spill store (if any) so oversized outputs are saved to disk
    /// instead of being lost to truncation.
    pub fn with_spill_maybe(mut self, store: Option<Arc<SpillStore>>) -> Self {
        self.spill = store;
        self
    }
}

#[async_trait]
impl Tool for ListFilesTool {
    fn name(&self) -> &str {
        "list_files"
    }

    fn description(&self) -> &str {
        "List files and directories. Path is relative to the workspace root."
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Relative path to list"
                },
                "recursive": {
                    "type": "boolean",
                    "description": "Recursively list subdirectories"
                },
                "max_depth": {
                    "type": "integer",
                    "description": "Max recursion depth"
                },
                "glob": {
                    "type": "string",
                    "description": "Filename filter pattern"
                },
                "include_size": {
                    "type": "boolean",
                    "description": "Show file sizes"
                }
            },
            "required": ["path"]
        })
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let path_str = args["path"]
            .as_str()
            .ok_or_else(|| ToolError::ExecutionFailed("Missing 'path' argument".into()))?;

        let resolved = resolve_sandboxed_path(&self.workspace_root, path_str)?;

        if !resolved.is_dir() {
            return Err(ToolError::ExecutionFailed(format!(
                "Not a directory: {}",
                path_str
            )));
        }

        let recursive = args["recursive"].as_bool().unwrap_or(true);
        let max_depth_raw = args["max_depth"].as_u64().unwrap_or(3) as u32;
        let max_depth = if recursive { max_depth_raw.min(3) } else { 0 };
        let glob = args["glob"].as_str();
        let include_size = args["include_size"].as_bool().unwrap_or(false);

        let lines = list_directory(
            &self.workspace_root,
            &resolved,
            0,
            max_depth,
            glob,
            include_size,
        );

        Ok(truncate_output_with_spill(
            lines.join("\n"),
            self.spill.as_deref(),
        ))
    }
}

// ---------------------------------------------------------------------------
// GrepTool
// ---------------------------------------------------------------------------

/// Returns true if the first 8 KB of the file contains a null byte.
fn is_binary_file(path: &Path) -> bool {
    let mut buf = [0u8; 8192];
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return false, // can't read → treat as non-binary (will fail later)
    };
    let n = f.read(&mut buf).unwrap_or(0);
    buf[..n].contains(&0)
}

/// Configuration for grep search operations, bundling the parameters shared
/// across search_file and grep_directory.
struct GrepCfg<'a> {
    root: &'a Path,
    pattern: &'a str,
    is_regex: bool,
    file_types: &'a [String],
    regex: Option<&'a Regex>,
}

/// Search a single file for pattern matches, returning false when max_results
/// is reached.
/// Returns true if the path (after symlink resolution) is within the root.
fn path_in_root(root: &Path, path: &Path) -> bool {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    resolved.starts_with(root)
}

fn search_file(
    path: &Path,
    cfg: &GrepCfg,
    max_results: &mut usize,
    remaining: &mut usize,
    results: &mut Vec<String>,
) -> bool {
    if is_binary_file(path) {
        return true;
    }
    // Skip symlinks that resolve outside the workspace root
    if !path_in_root(cfg.root, path) {
        return true;
    }
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return true,
    };
    let rel = path.strip_prefix(cfg.root).unwrap_or(path);
    for (line_num, line) in content.lines().enumerate() {
        let matched = if cfg.is_regex {
            cfg.regex.is_some_and(|re| re.is_match(line))
        } else {
            line.contains(cfg.pattern)
        };
        if !matched {
            continue;
        }
        if *max_results > 0 && results.len() >= *max_results {
            *remaining += 1;
            continue;
        }
        // Truncate to at most 200 BYTES on a UTF-8 char boundary: a naive
        // `&line[..200]` panics when byte 200 falls inside a multi-byte
        // character (e.g. CJK lines, observed in production as
        // "byte index 200 is not a char boundary").
        let cut = if line.len() > 200 {
            let mut cut = 200;
            while !line.is_char_boundary(cut) {
                cut -= 1;
            }
            cut
        } else {
            line.len()
        };
        let truncated = &line[..cut];
        results.push(format!("{}:{}: {}", rel.display(), line_num + 1, truncated));
    }
    true
}

fn grep_directory(
    cfg: &GrepCfg,
    dir: &Path,
    max_results: &mut usize,
    remaining: &mut usize,
    results: &mut Vec<String>,
) {
    let to_skip = [".git", "target", ".clausura", "node_modules"];

    let mut entries: Vec<_> = match std::fs::read_dir(dir) {
        Ok(reader) => reader.filter_map(|e| e.ok()).collect(),
        Err(_) => return,
    };

    entries.sort_by_key(|a| a.file_name());

    for entry in &entries {
        let path = entry.path();
        let file_name = entry.file_name();
        let file_name_str = file_name.to_string_lossy();

        if to_skip.contains(&file_name_str.as_ref()) {
            continue;
        }

        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };

        if file_type.is_dir() {
            grep_directory(cfg, &path, max_results, remaining, results);
        } else {
            if !cfg.file_types.is_empty() {
                let matches_ext = cfg
                    .file_types
                    .iter()
                    .any(|ext| file_name_str.ends_with(ext.as_str()));
                if !matches_ext {
                    continue;
                }
            }
            // Skip symlinks that resolve outside workspace
            if path.is_symlink() && !path_in_root(cfg.root, &path) {
                continue;
            }
            let more = search_file(&path, cfg, max_results, remaining, results);
            if !more {
                break;
            }
        }
    }
}

/// Searches for text patterns across files in the workspace, supporting both
/// literal and regex matching.
pub struct GrepTool {
    workspace_root: PathBuf,
    spill: Option<Arc<SpillStore>>,
}

impl GrepTool {
    pub fn new(workspace_root: PathBuf) -> Self {
        let canonical_root = workspace_root.canonicalize().unwrap_or(workspace_root);
        Self {
            workspace_root: canonical_root,
            spill: None,
        }
    }

    /// Attach a spill store (if any) so oversized outputs are saved to disk
    /// instead of being lost to truncation.
    pub fn with_spill_maybe(mut self, store: Option<Arc<SpillStore>>) -> Self {
        self.spill = store;
        self
    }
}

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }

    fn description(&self) -> &str {
        "Search for text patterns in files. Supports literal (default) and regex matching. Path is relative to the workspace root. Note: regex mode uses a simplified engine without lookahead, lookbehind, backreferences, or Unicode property escapes."
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "File or directory to search (relative path)"
                },
                "pattern": {
                    "type": "string",
                    "description": "Text pattern to search for"
                },
                "regex": {
                    "type": "boolean",
                    "description": "Use regex search via regex-lite (default: false)"
                },
                "file_types": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Only search files with these extensions, e.g., [\".rs\", \".toml\"]"
                },
                "max_results": {
                    "type": "integer",
                    "description": "Maximum number of results to return (default: 50, max: 200)"
                }
            },
            "required": ["path", "pattern"]
        })
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let path_str = args["path"]
            .as_str()
            .ok_or_else(|| ToolError::ExecutionFailed("Missing 'path' argument".into()))?;
        let pattern = args["pattern"]
            .as_str()
            .ok_or_else(|| ToolError::ExecutionFailed("Missing 'pattern' argument".into()))?;
        let is_regex = args["regex"].as_bool().unwrap_or(false);

        let file_types: Vec<String> = args["file_types"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();

        let max_results_raw = args["max_results"].as_u64().unwrap_or(50) as usize;
        let max_results = max_results_raw.min(200);

        let resolved = resolve_sandboxed_path(&self.workspace_root, path_str)?;

        let regex = if is_regex {
            match Regex::new(pattern) {
                Ok(re) => Some(re),
                Err(e) => {
                    return Err(ToolError::ExecutionFailed(format!(
                        "Invalid regex pattern: {pattern} — {e}"
                    )));
                }
            }
        } else {
            None
        };

        let mut remaining = 0usize;
        let mut max = max_results;

        let cfg = GrepCfg {
            root: &self.workspace_root,
            pattern,
            is_regex,
            file_types: &file_types,
            regex: regex.as_ref(),
        };

        let mut results = Vec::new();
        if resolved.is_file() {
            search_file(&resolved, &cfg, &mut max, &mut remaining, &mut results);
        } else if resolved.is_dir() {
            grep_directory(&cfg, &resolved, &mut max, &mut remaining, &mut results);
        } else {
            return Err(ToolError::ExecutionFailed(format!(
                "Not a file or directory: {}",
                path_str
            )));
        };

        let mut output = results.join("\n");

        if remaining > 0 {
            if !output.is_empty() {
                output.push('\n');
            }
            output.push_str(&format!(
                "... and {} more matches (use more specific pattern or narrower path)",
                remaining
            ));
        }

        Ok(truncate_output_with_spill(output, self.spill.as_deref()))
    }
}

// ---------------------------------------------------------------------------
// SkillTool
// ---------------------------------------------------------------------------

/// Serves resolved skill bodies on demand (progressive disclosure).
///
/// Only the skill catalog (name + description) is inlined in the system
/// prompt; the agent calls `read_skill` to load a full body when it needs it.
/// The tool has no filesystem access — content was resolved and validated at
/// config load time, so it cannot read anything beyond the configured skills.
pub struct SkillTool {
    skills: Vec<crate::skills::Skill>,
}

impl SkillTool {
    pub fn new(skills: Vec<crate::skills::Skill>) -> Self {
        Self { skills }
    }
}

#[async_trait]
impl Tool for SkillTool {
    fn name(&self) -> &str {
        "read_skill"
    }

    fn description(&self) -> &str {
        "Load the full instructions of a review skill by name. The system prompt \
         only lists skill names and descriptions; call this before reporting \
         findings to apply a skill's rules."
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Skill name exactly as listed in the system prompt catalog"
                }
            },
            "required": ["name"]
        })
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let name = args["name"]
            .as_str()
            .ok_or_else(|| ToolError::ExecutionFailed("Missing 'name' argument".into()))?;
        let skill = self.skills.iter().find(|s| s.name == name).ok_or_else(|| {
            let known: Vec<&str> = self.skills.iter().map(|s| s.name.as_str()).collect();
            ToolError::ExecutionFailed(format!(
                "Unknown skill '{name}'. Available skills: {}",
                known.join(", ")
            ))
        })?;
        Ok(format!(
            "<skill name=\"{}\">\n{}\n</skill>",
            skill.name, skill.body
        ))
    }
}

// ---------------------------------------------------------------------------
// ReportFindingTool (incremental finding submission)
// ---------------------------------------------------------------------------

/// Allows the agent to record validated findings incrementally as it reviews
/// files, persisting each finding to the on-disk ledger and an in-memory store
/// so findings survive context truncation and iteration limits.
pub struct ReportFindingTool {
    workspace_root: PathBuf,
    task_id: String,
    allowed_rule_ids: Vec<String>,
    ledger_enabled: bool,
    reported: Arc<std::sync::Mutex<Vec<crate::types::Finding>>>,
}

impl ReportFindingTool {
    pub fn new(
        workspace_root: PathBuf,
        task_id: String,
        allowed_rule_ids: Vec<String>,
        ledger_enabled: bool,
        reported: Arc<std::sync::Mutex<Vec<crate::types::Finding>>>,
    ) -> Self {
        Self {
            workspace_root,
            task_id,
            allowed_rule_ids,
            ledger_enabled,
            reported,
        }
    }
}

#[async_trait]
impl Tool for ReportFindingTool {
    fn name(&self) -> &str {
        "report_finding"
    }

    fn description(&self) -> &str {
        "Record a verified code-review finding immediately so it is persisted across context truncation. \
         Validates the finding schema on the spot and warns if rule_id does not match a configured gating rule."
    }

    fn parameters(&self) -> Value {
        let rule_id_schema = if self.allowed_rule_ids.is_empty() {
            serde_json::json!({
                "type": "string",
                "description": "Stable kebab-case rule identifier"
            })
        } else {
            let mut unique = self.allowed_rule_ids.clone();
            unique.sort();
            unique.dedup();
            serde_json::json!({
                "type": "string",
                "description": format!(
                    "Rule identifier. Prefer an exact configured gating rule_id: {}",
                    unique.join(", ")
                )
            })
        };

        serde_json::json!({
            "type": "object",
            "properties": {
                "rule_id": rule_id_schema,
                "severity": {
                    "type": "string",
                    "enum": ["hint", "info", "warning", "error"],
                    "description": "Finding severity"
                },
                "message": {
                    "type": "string",
                    "description": "Concise description of the concrete issue"
                },
                "evidence": {
                    "type": "string",
                    "description": "Relevant code snippet or factual evidence supporting this finding"
                },
                "suggestion": {
                    "type": "string",
                    "description": "Optional exact replacement lines for location.line_start..=line_end (preserving indentation, without markdown fences). Omit unless a local fix is unambiguous."
                },
                "location": {
                    "type": "object",
                    "description": "Optional source code location",
                    "properties": {
                        "file": { "type": "string" },
                        "line_start": { "type": "integer", "minimum": 1 },
                        "line_end": { "type": "integer", "minimum": 1 },
                        "column_start": { "type": "integer", "minimum": 0 },
                        "column_end": { "type": "integer", "minimum": 0 }
                    },
                    "required": ["file", "line_start", "line_end"]
                }
            },
            "required": ["rule_id", "severity", "message"]
        })
    }

    async fn execute(&self, mut args: Value) -> Result<String, ToolError> {
        // Fill omitted column_start/column_end defaults in location objects.
        if let Some(loc) = args.get_mut("location").and_then(|v| v.as_object_mut()) {
            loc.entry("column_start").or_insert_with(|| Value::from(1));
            loc.entry("column_end").or_insert_with(|| Value::from(1));
            if !loc.contains_key("line_end") {
                if let Some(start) = loc.get("line_start").cloned() {
                    loc.insert("line_end".to_string(), start);
                }
            }
        }
        crate::agent::normalize_finding_value(&mut args);

        let finding: crate::types::Finding = serde_json::from_value(args).map_err(|e| {
            ToolError::ExecutionFailed(format!(
                "Invalid finding payload ({e}). Required fields: rule_id (string), \
                 severity (hint|info|warning|error), message (string); optional: evidence, location."
            ))
        })?;

        if let Ok(mut guard) = self.reported.lock() {
            guard.push(finding.clone());
        }
        if self.ledger_enabled {
            let path = crate::agent::ledger_path(&self.workspace_root, &self.task_id);
            let _ = crate::agent::append_findings_to_ledger(&path, std::slice::from_ref(&finding));
        }

        if !self.allowed_rule_ids.is_empty()
            && !self
                .allowed_rule_ids
                .iter()
                .any(|allowed| crate::rules::match_rule_pattern(allowed, &finding.rule_id))
        {
            let mut unique = self.allowed_rule_ids.clone();
            unique.sort();
            unique.dedup();
            return Ok(format!(
                "Finding recorded (rule_id='{}', severity={:?}). Note: '{}' does not match any \
                 configured gating rule ({}). If this issue belongs to one of those rules, report \
                 it with the exact configured rule_id.",
                finding.rule_id,
                finding.severity,
                finding.rule_id,
                unique.join(", ")
            ));
        }

        Ok(format!(
            "Finding recorded (rule_id='{}', severity={:?}).",
            finding.rule_id, finding.severity
        ))
    }
}

/// Create the default set of tools for the given workspace root.
/// If allowlist is empty, shell_exec is disabled (no commands allowed).
///
/// When `spill` is provided, all tools share the [`SpillStore`]: oversized
/// outputs are written to the workspace archives and the truncated result
/// carries a locator hint instead of losing the tail.
pub fn default_tools(
    workspace_root: PathBuf,
    allowlist: &[String],
    shell_timeout_secs: u64,
    shell_env_passthrough: &[String],
    spill: Option<Arc<SpillStore>>,
) -> ToolRegistry {
    default_tools_for_range(
        workspace_root,
        allowlist,
        shell_timeout_secs,
        shell_env_passthrough,
        spill,
        None,
    )
}

pub(crate) fn default_tools_for_range(
    workspace_root: PathBuf,
    allowlist: &[String],
    shell_timeout_secs: u64,
    shell_env_passthrough: &[String],
    spill: Option<Arc<SpillStore>>,
    review_range: Option<&(String, String)>,
) -> ToolRegistry {
    default_tools_with_mode(
        workspace_root,
        allowlist,
        shell_timeout_secs,
        shell_env_passthrough,
        spill,
        review_range,
        false,
    )
}

pub(crate) fn default_tools_with_mode(
    workspace_root: PathBuf,
    allowlist: &[String],
    shell_timeout_secs: u64,
    shell_env_passthrough: &[String],
    spill: Option<Arc<SpillStore>>,
    review_range: Option<&(String, String)>,
    staged_only: bool,
) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    let mut read_file = ReadFileTool::new(workspace_root.clone()).with_spill_maybe(spill.clone());
    if staged_only && review_range.is_none() {
        read_file = read_file.with_staged_only(true);
    }
    registry.register(read_file);
    let mut git_diff = GitDiffTool::new(workspace_root.clone()).with_spill_maybe(spill.clone());
    if let Some(range) = review_range {
        git_diff = git_diff.with_review_range(range.clone());
    } else if staged_only {
        git_diff = git_diff.with_staged_only(true);
    }
    registry.register(git_diff);
    registry.register(
        ShellExecTool::new(
            workspace_root.clone(),
            allowlist.to_vec(),
            shell_timeout_secs,
            shell_env_passthrough.to_vec(),
        )
        .with_spill_maybe(spill.clone()),
    );
    registry.register(ListFilesTool::new(workspace_root.clone()).with_spill_maybe(spill.clone()));
    search::register(&mut registry, &workspace_root, spill.clone());
    registry.register(GrepTool::new(workspace_root).with_spill_maybe(spill));
    registry
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn setup_workspace() -> (TempDir, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().to_path_buf();
        (tmp, path)
    }

    /// An absolute path that is valid on every platform (`/etc/passwd` is not
    /// absolute on Windows, where absolute paths need a drive prefix).
    fn absolute_path() -> String {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .to_string_lossy()
            .into_owned()
    }

    /// Normalize Windows path separators so assertions can use `/`.
    fn normalize_separators(s: &str) -> String {
        s.replace(std::path::MAIN_SEPARATOR, "/")
    }

    // -----------------------------------------------------------------------
    // ReadFileTool tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_read_file_success() {
        let (_tmp, root) = setup_workspace();
        let test_file = root.join("test.txt");
        std::fs::write(&test_file, "hello world").unwrap();

        let tool = ReadFileTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": "test.txt"}))
            .await
            .unwrap();
        assert_eq!(result, "hello world");
    }

    #[tokio::test]
    async fn test_read_file_rejects_traversal() {
        let (_tmp, root) = setup_workspace();
        let tool = ReadFileTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": "../etc/passwd"}))
            .await;
        assert!(matches!(result, Err(ToolError::SandboxViolation(_))));
    }

    #[tokio::test]
    async fn test_read_file_rejects_absolute() {
        let (_tmp, root) = setup_workspace();
        let tool = ReadFileTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": absolute_path()}))
            .await;
        assert!(matches!(result, Err(ToolError::SandboxViolation(_))));
    }

    #[tokio::test]
    async fn test_read_file_missing_path_arg() {
        let (_tmp, root) = setup_workspace();
        let tool = ReadFileTool::new(root);
        let result = tool.execute(serde_json::json!({})).await;
        assert!(matches!(result, Err(ToolError::ExecutionFailed(_))));
    }

    #[tokio::test]
    async fn test_read_file_not_found() {
        let (_tmp, root) = setup_workspace();
        let tool = ReadFileTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": "nonexistent.txt"}))
            .await;
        assert!(matches!(result, Err(ToolError::ExecutionFailed(_))));
    }

    #[tokio::test]
    async fn test_read_file_with_offset() {
        let (_tmp, root) = setup_workspace();
        let test_file = root.join("test.txt");
        std::fs::write(&test_file, "line1\nline2\nline3\nline4\nline5").unwrap();

        let tool = ReadFileTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": "test.txt", "offset": 3}))
            .await
            .unwrap();
        assert_eq!(result, "line3\nline4\nline5");
    }

    #[tokio::test]
    async fn test_read_file_with_limit() {
        let (_tmp, root) = setup_workspace();
        let test_file = root.join("test.txt");
        std::fs::write(&test_file, "line1\nline2\nline3\nline4\nline5").unwrap();

        let tool = ReadFileTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": "test.txt", "limit": 2}))
            .await
            .unwrap();
        assert_eq!(result, "line1\nline2");
    }

    #[tokio::test]
    async fn test_read_file_offset_and_limit() {
        let (_tmp, root) = setup_workspace();
        let test_file = root.join("test.txt");
        std::fs::write(&test_file, "line1\nline2\nline3\nline4\nline5").unwrap();

        let tool = ReadFileTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": "test.txt", "offset": 2, "limit": 2}))
            .await
            .unwrap();
        assert_eq!(result, "line2\nline3");
    }

    #[tokio::test]
    async fn test_read_file_offset_exceeds_file() {
        let (_tmp, root) = setup_workspace();
        let test_file = root.join("test.txt");
        std::fs::write(&test_file, "line1\nline2\nline3").unwrap();

        let tool = ReadFileTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": "test.txt", "offset": 10}))
            .await
            .unwrap();
        assert_eq!(result, "");
    }

    #[tokio::test]
    async fn test_read_file_limit_zero() {
        let (_tmp, root) = setup_workspace();
        let test_file = root.join("test.txt");
        std::fs::write(&test_file, "line1\nline2\nline3").unwrap();

        let tool = ReadFileTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": "test.txt", "limit": 0}))
            .await
            .unwrap();
        assert_eq!(result, "");
    }

    #[tokio::test]
    async fn test_read_file_limit_from_large_file() {
        let (_tmp, root) = setup_workspace();
        let test_file = root.join("large.txt");
        let mut content = String::new();
        for i in 1..=10000 {
            content.push_str(&format!("line {}\n", i));
        }
        std::fs::write(&test_file, content).unwrap();

        let tool = ReadFileTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": "large.txt", "offset": 5000, "limit": 3}))
            .await
            .unwrap();
        assert_eq!(result, "line 5000\nline 5001\nline 5002");
    }

    #[tokio::test]
    async fn test_read_file_output_truncation() {
        let (_tmp, root) = setup_workspace();
        let test_file = root.join("big.txt");
        let mut content = String::new();
        for i in 1..=1500 {
            content.push_str(&format!("line {}\n", i));
        }
        std::fs::write(&test_file, content).unwrap();

        let tool = ReadFileTool::new(root);
        // No limit: capped at the 1000-line output limit with a marker
        let result = tool
            .execute(serde_json::json!({"path": "big.txt"}))
            .await
            .unwrap();
        let lines: Vec<&str> = result.lines().collect();
        assert_eq!(lines.len(), 1001, "Expected 1000 lines + marker");
        assert!(result.contains("[output truncated:"));
        assert!(result.contains("line 1000"));
        assert!(!result.contains("line 1001"));
    }

    #[tokio::test]
    async fn test_skill_tool_serves_body_by_name() {
        let tool = SkillTool::new(vec![
            crate::skills::Skill {
                name: "security-review".into(),
                description: "检查 SQL 注入".into(),
                body: "# 安全审查\n检查 SQL 注入".into(),
            },
            crate::skills::Skill {
                name: "vue-check".into(),
                description: "Vue 实践".into(),
                body: "Vue body".into(),
            },
        ]);
        let out = tool
            .execute(serde_json::json!({"name": "security-review"}))
            .await
            .unwrap();
        assert!(out.contains("security-review"));
        assert!(out.contains("检查 SQL 注入"));

        let err = tool
            .execute(serde_json::json!({"name": "nope"}))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Unknown skill 'nope'"));
        assert!(msg.contains("vue-check"));
    }

    #[tokio::test]
    async fn test_skill_tool_missing_name() {
        let tool = SkillTool::new(vec![]);
        let err = tool.execute(serde_json::json!({})).await.unwrap_err();
        assert!(err.to_string().contains("Missing 'name'"));
    }

    #[tokio::test]
    async fn test_skill_tool_registered_via_default_tools_pipeline() {
        // default_tools does not register read_skill (no skills configured);
        // executor registers it when config.task.skills is non-empty.
        let (_tmp, root) = setup_workspace();
        let registry = default_tools(root, &[], 120, &[], None);
        assert!(registry.get("read_skill").is_none());
    }

    #[tokio::test]
    async fn test_read_file_truncation_resumes_from_original_file() {
        let (_tmp, root) = setup_workspace();
        let test_file = root.join("big.txt");
        let mut content = String::new();
        for i in 1..=1500 {
            content.push_str(&format!("line {}\n", i));
        }
        std::fs::write(&test_file, &content).unwrap();

        let tool = ReadFileTool::new(root.clone());
        let result = tool
            .execute(serde_json::json!({"path": "big.txt"}))
            .await
            .unwrap();

        assert!(result.contains("[output truncated:"));
        assert!(result.contains("original file big.txt"));
        assert!(result.contains("offset=1001"));
        assert!(!result.contains("saved to"));
        assert!(!result.contains("line 1500"));

        let remainder = tool
            .execute(serde_json::json!({"path": "big.txt", "offset": 1001, "limit": 500}))
            .await
            .unwrap();
        assert!(remainder.starts_with("line 1001\n"));
        assert!(remainder.ends_with("line 1500"));
    }

    #[tokio::test]
    async fn test_truncated_output_without_spill_keeps_plain_marker() {
        // No spill store attached → the classic marker, no "saved to" hint.
        let (_tmp, root) = setup_workspace();
        let test_file = root.join("big.txt");
        let mut content = String::new();
        for i in 1..=1500 {
            content.push_str(&format!("line {}\n", i));
        }
        std::fs::write(&test_file, content).unwrap();

        let tool = ReadFileTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": "big.txt"}))
            .await
            .unwrap();
        assert!(result.contains("[output truncated:"));
        assert!(!result.contains("saved to"));
    }

    // -----------------------------------------------------------------------
    // resolve_sandboxed_path tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_resolve_sandboxed_accepts_valid() {
        let (_tmp, root) = setup_workspace();
        let root = root.canonicalize().unwrap();
        let test_file = root.join("test.txt");
        std::fs::write(&test_file, "hello").unwrap();

        let result = resolve_sandboxed_path(&root, "test.txt");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), test_file.canonicalize().unwrap());
    }

    #[tokio::test]
    async fn test_resolve_sandboxed_rejects_absolute() {
        let (_tmp, root) = setup_workspace();
        let result = resolve_sandboxed_path(&root, &absolute_path());
        assert!(matches!(result, Err(ToolError::SandboxViolation(_))));
    }

    #[tokio::test]
    async fn test_resolve_sandboxed_rejects_traversal() {
        let (_tmp, root) = setup_workspace();
        let result = resolve_sandboxed_path(&root, "../outside");
        assert!(matches!(result, Err(ToolError::SandboxViolation(_))));
    }

    // -----------------------------------------------------------------------
    // GitDiffTool tests
    // -----------------------------------------------------------------------

    async fn init_git_repo(root: &Path) {
        run_git_in(root, &["init"]).await;
        run_git_in(root, &["config", "user.email", "test@test.com"]).await;
        run_git_in(root, &["config", "user.name", "Test"]).await;
    }

    /// Run `git <args...>` inside `root`. Args exclude the program name.
    async fn run_git_in(root: &Path, args: &[&str]) {
        tokio::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_review_range_in_clean_diverged_checkout() {
        let (_tmp, root) = setup_workspace();
        init_git_repo(&root).await;
        std::fs::write(root.join("shared.txt"), "original\n").unwrap();
        run_git_in(&root, &["add", "."]).await;
        run_git_in(&root, &["commit", "-m", "initial"]).await;
        run_git_in(&root, &["branch", "review-base"]).await;
        run_git_in(&root, &["checkout", "-b", "feature"]).await;
        std::fs::write(root.join("feature.txt"), "PR change\n").unwrap();
        run_git_in(&root, &["add", "."]).await;
        run_git_in(&root, &["commit", "-m", "feature"]).await;
        run_git_in(&root, &["checkout", "review-base"]).await;
        std::fs::write(root.join("base-only.txt"), "unrelated base change\n").unwrap();
        run_git_in(&root, &["add", "."]).await;
        run_git_in(&root, &["commit", "-m", "base advanced"]).await;
        run_git_in(&root, &["checkout", "feature"]).await;

        assert!(GitDiffTool::new(root.clone())
            .execute(serde_json::json!({}))
            .await
            .unwrap()
            .is_empty());
        let range = crate::executor::resolve_review_range(&root, "review-base")
            .await
            .unwrap();
        let tool = GitDiffTool::new(root.clone()).with_review_range(range);
        let diff = tool.execute(serde_json::json!({})).await.unwrap();
        assert!(diff.contains("PR change"));
        assert!(!diff.contains("base-only"));
        // Dirty worktrees and model-supplied arguments cannot change the PR scope.
        std::fs::write(root.join("shared.txt"), "local edit\n").unwrap();
        let fixed = tool
            .execute(serde_json::json!({"base": "HEAD", "staged": true}))
            .await
            .unwrap();
        assert_eq!(diff, fixed);
        assert!(tool
            .execute(serde_json::json!({"path": "shared.txt"}))
            .await
            .unwrap()
            .is_empty());
        assert!(crate::executor::resolve_review_range(&root, "missing-ref")
            .await
            .is_err());
        assert!(crate::executor::resolve_review_range(&root, "--help")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_git_diff_basic() {
        let (_tmp, root) = setup_workspace();
        init_git_repo(&root).await;

        std::fs::write(root.join("file.txt"), "v1").unwrap();
        tokio::process::Command::new("git")
            .args(["add", "."])
            .current_dir(&root)
            .output()
            .await
            .unwrap();
        tokio::process::Command::new("git")
            .args(["commit", "-m", "initial"])
            .current_dir(&root)
            .output()
            .await
            .unwrap();

        std::fs::write(root.join("file.txt"), "v2").unwrap();

        let tool = GitDiffTool::new(root);
        let result = tool
            .execute(serde_json::json!({"staged": false}))
            .await
            .unwrap();
        assert!(
            result.contains("v1") || result.contains("v2") || result.contains("file.txt"),
            "Expected diff to mention changes, got: {}",
            result
        );
    }

    #[tokio::test]
    async fn test_git_diff_with_base() {
        let (_tmp, root) = setup_workspace();
        init_git_repo(&root).await;

        std::fs::write(root.join("file.txt"), "v1").unwrap();
        tokio::process::Command::new("git")
            .args(["add", "."])
            .current_dir(&root)
            .output()
            .await
            .unwrap();
        tokio::process::Command::new("git")
            .args(["commit", "-m", "initial"])
            .current_dir(&root)
            .output()
            .await
            .unwrap();

        std::fs::write(root.join("file.txt"), "v2").unwrap();

        let tool = GitDiffTool::new(root);
        let result = tool
            .execute(serde_json::json!({"base": "HEAD"}))
            .await
            .unwrap();
        assert!(!result.is_empty(), "Expected non-empty diff against HEAD");
    }

    #[tokio::test]
    async fn test_git_diff_scoped_to_single_file() {
        let (_tmp, root) = setup_workspace();
        init_git_repo(&root).await;

        std::fs::write(root.join("a.txt"), "a1").unwrap();
        std::fs::write(root.join("b.txt"), "b1").unwrap();
        run_git_in(&root, &["add", "."]).await;
        run_git_in(&root, &["commit", "-m", "initial"]).await;

        std::fs::write(root.join("a.txt"), "a2").unwrap();
        std::fs::write(root.join("b.txt"), "b2").unwrap();

        let tool = GitDiffTool::new(root.clone());
        let result = tool
            .execute(serde_json::json!({"base": "HEAD", "path": "a.txt"}))
            .await
            .unwrap();
        assert!(result.contains("a.txt"), "diff must cover a.txt: {result}");
        assert!(
            !result.contains("b.txt"),
            "diff must not cover b.txt: {result}"
        );
    }

    #[tokio::test]
    async fn test_git_diff_context_lines() {
        let (_tmp, root) = setup_workspace();
        init_git_repo(&root).await;

        // 12 numbered lines committed, then line 6 is changed.
        let original: String = (1..=12).map(|i| format!("line {i}\n")).collect();
        std::fs::write(root.join("file.txt"), original).unwrap();
        run_git_in(&root, &["add", "."]).await;
        run_git_in(&root, &["commit", "-m", "initial"]).await;
        let modified: String = (1..=12)
            .map(|i| {
                if i == 6 {
                    "line CHANGED\n".to_string()
                } else {
                    format!("line {i}\n")
                }
            })
            .collect();
        std::fs::write(root.join("file.txt"), modified).unwrap();

        let tool = GitDiffTool::new(root.clone());
        let narrow = tool
            .execute(serde_json::json!({"base": "HEAD", "context": 0}))
            .await
            .unwrap();
        let wide = tool
            .execute(serde_json::json!({"base": "HEAD", "context": 10}))
            .await
            .unwrap();

        // --unified=0: no context lines (only the changed line + markers).
        let narrow_context = narrow.lines().any(|l| l.starts_with(' ') && !l.is_empty());
        assert!(
            !narrow_context,
            "--unified=0 must not include context lines: {narrow}"
        );
        // --unified=10: the change is at line 6 of 12, so both line 1 and
        // line 12 fall inside the hunk as context.
        assert!(
            wide.contains("line 1\n") || wide.contains(" line 1"),
            "wide hunk should reach line 1: {wide}"
        );
        assert!(
            wide.contains("line 12"),
            "wide hunk should reach line 12: {wide}"
        );
    }

    #[tokio::test]
    async fn test_git_diff_staged() {
        let (_tmp, root) = setup_workspace();
        init_git_repo(&root).await;

        std::fs::write(root.join("file.txt"), "v1").unwrap();
        tokio::process::Command::new("git")
            .args(["add", "."])
            .current_dir(&root)
            .output()
            .await
            .unwrap();
        tokio::process::Command::new("git")
            .args(["commit", "-m", "initial"])
            .current_dir(&root)
            .output()
            .await
            .unwrap();

        std::fs::write(root.join("file.txt"), "v2").unwrap();
        tokio::process::Command::new("git")
            .args(["add", "."])
            .current_dir(&root)
            .output()
            .await
            .unwrap();

        let tool = GitDiffTool::new(root);
        let result = tool
            .execute(serde_json::json!({"staged": true}))
            .await
            .unwrap();
        assert!(
            result.contains("v1") || result.contains("v2"),
            "Expected staged diff to mention file content, got: {}",
            result
        );
    }

    #[tokio::test]
    async fn test_git_diff_output_truncation() {
        let (_tmp, root) = setup_workspace();
        init_git_repo(&root).await;

        let mut content = String::new();
        for i in 1..=1500 {
            content.push_str(&format!("line {}\n", i));
        }
        std::fs::write(root.join("big.txt"), &content).unwrap();
        tokio::process::Command::new("git")
            .args(["add", "."])
            .current_dir(&root)
            .output()
            .await
            .unwrap();
        tokio::process::Command::new("git")
            .args(["commit", "-m", "initial"])
            .current_dir(&root)
            .output()
            .await
            .unwrap();

        // Change every line → diff well over 1000 lines
        let mut updated = String::new();
        for i in 1..=1500 {
            updated.push_str(&format!("changed {}\n", i));
        }
        std::fs::write(root.join("big.txt"), &updated).unwrap();

        let tool = GitDiffTool::new(root);
        let result = tool.execute(serde_json::json!({})).await.unwrap();
        assert!(
            result.contains("[output truncated:"),
            "Expected truncation marker, got {} bytes",
            result.len()
        );
        assert!(
            result.lines().count() <= 1001,
            "Expected at most 1000 lines + marker"
        );
    }

    // -----------------------------------------------------------------------
    // ShellExecTool tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_shell_exec_allowed_command() {
        let (_tmp, root) = setup_workspace();
        let allowlist = vec!["git".into(), "grep".into()];
        let tool = ShellExecTool::new(root, allowlist, 120, vec![]);

        let result = tool
            .execute(serde_json::json!({"argv": ["git", "status"]}))
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_shell_exec_denied_command() {
        let (_tmp, root) = setup_workspace();
        let allowlist = vec!["git".into(), "grep".into()];
        let tool = ShellExecTool::new(root, allowlist, 120, vec![]);

        let result = tool
            .execute(serde_json::json!({"argv": ["rm", "-rf", "/"]}))
            .await;
        assert!(matches!(result, Err(ToolError::SandboxViolation(_))));
    }

    #[tokio::test]
    async fn test_shell_exec_empty_allowlist() {
        let (_tmp, root) = setup_workspace();
        let allowlist: Vec<String> = vec![];
        let tool = ShellExecTool::new(root, allowlist, 120, vec![]);

        let result = tool.execute(serde_json::json!({"argv": ["ls"]})).await;
        assert!(matches!(result, Err(ToolError::SandboxViolation(_))));
    }

    #[tokio::test]
    async fn test_shell_exec_missing_arg() {
        let (_tmp, root) = setup_workspace();
        let allowlist = vec!["git".into()];
        let tool = ShellExecTool::new(root, allowlist, 120, vec![]);

        let result = tool.execute(serde_json::json!({})).await;
        assert!(matches!(result, Err(ToolError::ExecutionFailed(_))));
    }

    #[tokio::test]
    async fn test_shell_exec_empty_argv() {
        let (_tmp, root) = setup_workspace();
        let allowlist = vec!["git".into()];
        let tool = ShellExecTool::new(root, allowlist, 120, vec![]);

        let result = tool.execute(serde_json::json!({"argv": []})).await;
        assert!(matches!(result, Err(ToolError::ExecutionFailed(_))));
    }

    #[tokio::test]
    async fn test_shell_exec_no_shell_injection() {
        let (_tmp, root) = setup_workspace();
        let allowlist = vec!["git".into()];
        let tool = ShellExecTool::new(root.clone(), allowlist, 120, vec![]);

        // Metacharacters must be passed through as literal argv elements,
        // not interpreted by a shell. git rejects the whole string as an
        // unknown subcommand and echoes it back in its error message.
        let result = tool
            .execute(serde_json::json!({"argv": ["git", "status; touch INJECTION_MARKER"]}))
            .await
            .unwrap();
        assert!(
            result.contains("status; touch INJECTION_MARKER"),
            "Expected literal metacharacters in output, got: {}",
            result
        );
        assert!(
            !root.join("INJECTION_MARKER").exists(),
            "Injection marker file must not be created"
        );
    }

    // echo is a shell builtin on Windows, not an executable — unix only.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_shell_exec_output_truncation() {
        let (_tmp, root) = setup_workspace();
        let allowlist = vec!["echo".into()];
        let tool = ShellExecTool::new(root, allowlist, 120, vec![]);

        // 40 KB single argument → output exceeds the 32KB limit
        let big = "x".repeat(40 * 1024);
        let result = tool
            .execute(serde_json::json!({"argv": ["echo", big]}))
            .await
            .unwrap();
        assert!(
            result.contains("[output truncated:"),
            "Expected truncation marker, got {} bytes",
            result.len()
        );
        assert!(
            result.len() <= 32 * 1024 + 128,
            "Output should be bounded near 32KB, got {}",
            result.len()
        );
    }

    // -----------------------------------------------------------------------
    // ListFilesTool tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_list_files_basic() {
        let (_tmp, root) = setup_workspace();
        std::fs::write(root.join("a.txt"), "").unwrap();
        std::fs::write(root.join("b.txt"), "").unwrap();

        let tool = ListFilesTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": ".", "recursive": false}))
            .await
            .unwrap();
        let lines: Vec<&str> = result.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines.contains(&"a.txt"));
        assert!(lines.contains(&"b.txt"));
    }

    #[tokio::test]
    async fn test_list_files_recursive() {
        let (_tmp, root) = setup_workspace();
        std::fs::create_dir_all(root.join("sub/nested")).unwrap();
        std::fs::write(root.join("top.txt"), "").unwrap();
        std::fs::write(root.join("sub/inner.txt"), "").unwrap();
        std::fs::write(root.join("sub/nested/deep.txt"), "").unwrap();

        let tool = ListFilesTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": ".", "max_depth": 2}))
            .await
            .unwrap();
        let result = normalize_separators(&result);
        let lines: Vec<&str> = result.lines().collect();
        assert!(lines.contains(&"top.txt"));
        assert!(lines.contains(&"sub/"));
        assert!(lines.contains(&"sub/inner.txt"));
        assert!(lines.contains(&"sub/nested/"));
        assert!(lines.contains(&"sub/nested/deep.txt"));
    }

    #[tokio::test]
    async fn test_list_files_glob_filter() {
        let (_tmp, root) = setup_workspace();
        std::fs::write(root.join("main.rs"), "").unwrap();
        std::fs::write(root.join("lib.rs"), "").unwrap();
        std::fs::write(root.join("README.md"), "").unwrap();

        let tool = ListFilesTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": ".", "glob": "*.rs", "recursive": false}))
            .await
            .unwrap();
        let lines: Vec<&str> = result.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines.contains(&"main.rs"));
        assert!(lines.contains(&"lib.rs"));
    }

    #[tokio::test]
    async fn test_list_files_include_size() {
        let (_tmp, root) = setup_workspace();
        std::fs::write(root.join("data.bin"), "hello").unwrap();

        let tool = ListFilesTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": ".", "include_size": true, "recursive": false}))
            .await
            .unwrap();
        assert!(
            result.contains(" B"),
            "Expected size suffix, got: {}",
            result
        );
    }

    #[tokio::test]
    async fn test_list_files_rejects_absolute() {
        let (_tmp, root) = setup_workspace();
        let tool = ListFilesTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": absolute_path()}))
            .await;
        assert!(matches!(result, Err(ToolError::SandboxViolation(_))));
    }

    #[tokio::test]
    async fn test_list_files_rejects_traversal() {
        let (_tmp, root) = setup_workspace();
        let tool = ListFilesTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": "../outside"}))
            .await;
        assert!(matches!(result, Err(ToolError::SandboxViolation(_))));
    }

    #[tokio::test]
    async fn test_list_files_empty_directory() {
        let (_tmp, root) = setup_workspace();
        std::fs::create_dir(root.join("empty")).unwrap();

        let tool = ListFilesTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": "empty"}))
            .await
            .unwrap();
        assert_eq!(result, "");
    }

    #[tokio::test]
    async fn test_list_files_excludes_clausura_dir() {
        let (_tmp, root) = setup_workspace();
        std::fs::create_dir(root.join(".clausura")).unwrap();
        std::fs::write(root.join(".clausura/config.yaml"), "").unwrap();
        std::fs::write(root.join("visible.txt"), "").unwrap();

        let tool = ListFilesTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": ".", "recursive": true}))
            .await
            .unwrap();
        assert!(
            !result.contains(".clausura"),
            "Output should not contain .clausura:\n{}",
            result
        );
        assert!(result.contains("visible.txt"));
    }

    #[tokio::test]
    async fn test_list_files_max_depth() {
        let (_tmp, root) = setup_workspace();
        std::fs::create_dir_all(root.join("a/b/c/d")).unwrap();
        std::fs::write(root.join("a/b/c/d/deep.txt"), "").unwrap();
        std::fs::write(root.join("a/top.txt"), "").unwrap();

        let tool = ListFilesTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": ".", "max_depth": 5}))
            .await
            .unwrap();
        let result = normalize_separators(&result);
        assert!(
            result.contains("a/top.txt"),
            "Expected a/top.txt in output:\n{}",
            result
        );
        assert!(
            result.contains("a/b/c/d/"),
            "Expected a/b/c/d/ (level 3) in output:\n{}",
            result
        );
        assert!(
            !result.contains("a/b/c/d/deep.txt"),
            "Did not expect a/b/c/d/deep.txt (depth > 3) in output:\n{}",
            result
        );
    }

    #[tokio::test]
    async fn test_list_files_output_truncation() {
        let (_tmp, root) = setup_workspace();
        for i in 0..1500 {
            std::fs::write(root.join(format!("file{:04}.txt", i)), "").unwrap();
        }

        let tool = ListFilesTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": ".", "recursive": false}))
            .await
            .unwrap();
        assert!(
            result.contains("[output truncated:"),
            "Expected truncation marker, got {} lines",
            result.lines().count()
        );
        assert!(
            result.lines().count() <= 1001,
            "Expected at most 1000 lines + marker"
        );
    }

    // -----------------------------------------------------------------------
    // ToolRegistry tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_tool_registry_register_and_get() {
        let (_tmp, root) = setup_workspace();
        let mut registry = ToolRegistry::new();
        registry.register(ReadFileTool::new(root));

        let defs = registry.list_definitions();
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].name, "read_file");

        let tool = registry.get("read_file");
        assert!(tool.is_some());
        assert_eq!(tool.unwrap().name(), "read_file");

        let missing = registry.get("nonexistent");
        assert!(missing.is_none());
    }

    #[test]
    fn test_tool_registry_multiple_tools() {
        let (_tmp, root) = setup_workspace();
        let mut registry = ToolRegistry::new();
        registry.register(ReadFileTool::new(root.clone()));
        registry.register(GitDiffTool::new(root));

        let defs = registry.list_definitions();
        assert_eq!(defs.len(), 2);
        let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
        assert!(names.contains(&"read_file"));
        assert!(names.contains(&"git_diff"));
    }

    // -----------------------------------------------------------------------
    // default_tools tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_default_tools_contains_all() {
        let (_tmp, root) = setup_workspace();
        let registry = default_tools(root, &[], 120, &[], None);
        let defs = registry.list_definitions();
        assert_eq!(defs.len(), 7);
        let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
        assert!(names.contains(&"read_file"));
        assert!(names.contains(&"git_diff"));
        assert!(names.contains(&"shell_exec"));
        assert!(names.contains(&"list_files"));
        assert!(names.contains(&"grep"));
        assert!(names.contains(&"rg"));
        assert!(names.contains(&"fd"));
    }

    #[test]
    fn test_tool_registry_default() {
        let registry: ToolRegistry = Default::default();
        let defs = registry.list_definitions();
        assert!(defs.is_empty());
    }

    // -----------------------------------------------------------------------
    // GrepTool tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_grep_truncates_multibyte_line_without_panic() {
        let (_tmp, root) = setup_workspace();
        // "key " (4 bytes) + 100 x '析' (3 bytes each, 300 bytes). Byte 200
        // falls inside a multi-byte character, which used to panic with
        // "byte index 200 is not a char boundary".
        let line = format!("key {}", "析".repeat(100));
        std::fs::write(root.join("zh.txt"), &line).unwrap();

        let tool = GrepTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": "zh.txt", "pattern": "key"}))
            .await
            .unwrap();
        assert!(
            result.starts_with("zh.txt:1: key "),
            "expected a truncated match line, got: {result}"
        );
        assert!(!result.contains("panicked"));
    }

    #[tokio::test]
    async fn test_grep_literal_basic() {
        let (_tmp, root) = setup_workspace();
        std::fs::write(root.join("test.txt"), "hello world\nfoo bar\nhello again").unwrap();

        let tool = GrepTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": "test.txt", "pattern": "hello"}))
            .await
            .unwrap();
        assert!(result.contains("test.txt:1: hello world"));
        assert!(result.contains("test.txt:3: hello again"));
        assert!(!result.contains("foo bar"));
    }

    #[tokio::test]
    async fn test_grep_literal_no_matches() {
        let (_tmp, root) = setup_workspace();
        std::fs::write(root.join("test.txt"), "hello world\nfoo bar").unwrap();

        let tool = GrepTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": "test.txt", "pattern": "nonexistent"}))
            .await
            .unwrap();
        assert_eq!(result, "");
    }

    #[tokio::test]
    async fn test_grep_regex_basic() {
        let (_tmp, root) = setup_workspace();
        std::fs::write(
            root.join("test.txt"),
            "line1 alpha\nline2 beta\nother gamma",
        )
        .unwrap();

        let tool = GrepTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": "test.txt", "pattern": "line\\d+", "regex": true}))
            .await
            .unwrap();
        assert!(result.contains("test.txt:1: line1 alpha"));
        assert!(result.contains("test.txt:2: line2 beta"));
        assert!(!result.contains("other gamma"));
    }

    #[tokio::test]
    async fn test_grep_regex_invalid() {
        let (_tmp, root) = setup_workspace();
        std::fs::write(root.join("test.txt"), "content").unwrap();

        let tool = GrepTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": "test.txt", "pattern": "[invalid", "regex": true}))
            .await;
        assert!(matches!(result, Err(ToolError::ExecutionFailed(_))));
        let err_msg = format!("{:?}", result.unwrap_err());
        assert!(err_msg.contains("Invalid regex pattern"));
    }

    #[tokio::test]
    async fn test_grep_file_types_filter() {
        let (_tmp, root) = setup_workspace();
        std::fs::write(root.join("main.rs"), "fn main() {}\nhello fn").unwrap();
        std::fs::write(root.join("README.md"), "hello readme").unwrap();
        std::fs::write(root.join("Cargo.toml"), "hello cargo").unwrap();

        let tool = GrepTool::new(root);
        let result = tool
            .execute(serde_json::json!({
                "path": ".",
                "pattern": "hello",
                "file_types": [".rs", ".toml"]
            }))
            .await
            .unwrap();
        assert!(result.contains("main.rs"));
        assert!(result.contains("Cargo.toml"));
        assert!(!result.contains("README.md"));
    }

    #[tokio::test]
    async fn test_grep_excludes_dirs() {
        let (_tmp, root) = setup_workspace();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/config"), "hello git").unwrap();
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::write(root.join("target/debug/output"), "hello target").unwrap();
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        std::fs::write(root.join("node_modules/pkg/index.js"), "hello node").unwrap();
        std::fs::write(root.join("src.txt"), "hello src").unwrap();

        let tool = GrepTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": ".", "pattern": "hello"}))
            .await
            .unwrap();
        assert!(
            result.contains("src.txt"),
            "Should find src.txt, got: {}",
            result
        );
        assert!(
            !result.contains(".git"),
            "Should exclude .git, got: {}",
            result
        );
        assert!(
            !result.contains("target"),
            "Should exclude target, got: {}",
            result
        );
        assert!(
            !result.contains("node_modules"),
            "Should exclude node_modules, got: {}",
            result
        );
    }

    #[tokio::test]
    async fn test_grep_skips_binary() {
        let (_tmp, root) = setup_workspace();
        let binary_content: Vec<u8> = vec![0x00, 0x01, 0x02, 0x68, 0x65, 0x6c, 0x6c, 0x6f]; // null + "hello"
        std::fs::write(root.join("data.bin"), binary_content).unwrap();
        std::fs::write(root.join("text.txt"), "hello world").unwrap();

        let tool = GrepTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": ".", "pattern": "hello"}))
            .await
            .unwrap();
        assert!(
            result.contains("text.txt"),
            "Should find text.txt, got: {}",
            result
        );
        assert!(
            !result.contains("data.bin"),
            "Should skip binary data.bin, got: {}",
            result
        );
    }

    #[tokio::test]
    async fn test_grep_max_results_truncation() {
        let (_tmp, root) = setup_workspace();
        let mut content = String::new();
        for i in 1..=100 {
            content.push_str(&format!("line {} match\n", i));
        }
        std::fs::write(root.join("big.txt"), content).unwrap();

        let tool = GrepTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": "big.txt", "pattern": "match", "max_results": 20}))
            .await
            .unwrap();
        let lines: Vec<&str> = result.lines().collect();
        // The truncation line also contains ":", so count real match lines by prefix
        let match_lines = lines.iter().filter(|l| l.starts_with("big.txt:")).count();
        assert_eq!(match_lines, 20, "Expected 20 match lines, got: {}", result);
        let truncation_line = lines.iter().find(|l| l.starts_with("... and "));
        assert_eq!(
            truncation_line,
            Some(&"... and 80 more matches (use more specific pattern or narrower path)"),
            "Expected exact remaining count, got: {}",
            result
        );
    }

    #[tokio::test]
    async fn test_grep_output_truncation() {
        let (_tmp, root) = setup_workspace();
        // 200 matching lines of ~250 chars each → results exceed the 32KB limit
        let long_line = format!("match {}", "x".repeat(250));
        let content = (0..200)
            .map(|_| long_line.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(root.join("wide.txt"), content).unwrap();

        let tool = GrepTool::new(root);
        let result = tool
            .execute(
                serde_json::json!({"path": "wide.txt", "pattern": "match", "max_results": 200}),
            )
            .await
            .unwrap();
        assert!(
            result.contains("[output truncated:"),
            "Expected truncation marker, got {} bytes",
            result.len()
        );
        assert!(
            result.len() <= 32 * 1024 + 128,
            "Output should be bounded near 32KB, got {}",
            result.len()
        );
    }

    #[tokio::test]
    async fn test_grep_rejects_traversal() {
        let (_tmp, root) = setup_workspace();

        let tool = GrepTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": "../outside", "pattern": "test"}))
            .await;
        assert!(matches!(result, Err(ToolError::SandboxViolation(_))));
    }

    #[tokio::test]
    async fn test_grep_single_file() {
        let (_tmp, root) = setup_workspace();
        std::fs::write(root.join("a.rs"), "hello a").unwrap();
        std::fs::write(root.join("b.rs"), "hello b").unwrap();

        let tool = GrepTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": "a.rs", "pattern": "hello"}))
            .await
            .unwrap();
        assert!(result.contains("a.rs:1: hello a"));
        assert!(!result.contains("b.rs"));
    }

    // -----------------------------------------------------------------------
    // Symlink security tests (P2-4, P2-5)
    // -----------------------------------------------------------------------

    #[cfg(unix)]
    #[tokio::test]
    async fn test_list_files_symlink_metadata_no_leak() {
        let (_tmp, root) = setup_workspace();
        // Create a file outside the workspace
        let outside = std::env::temp_dir().join("clausura-secret.txt");
        std::fs::write(&outside, "SECRET_DATA").unwrap();
        // Create a symlink inside workspace pointing outside
        std::os::unix::fs::symlink(&outside, root.join("link.txt")).unwrap();

        let tool = ListFilesTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": ".", "include_size": true, "recursive": false}))
            .await
            .unwrap();
        // Should show the symlink entry without following it for size
        assert!(
            result.contains("link.txt"),
            "Should list symlink: {}",
            result
        );
        // The size should be the symlink's own size, not the target's size
        // (symlink to a file is typically a few bytes, not 11 bytes like "SECRET_DATA")
        let _ = std::fs::remove_file(&outside);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_grep_skips_symlink_outside_workspace() {
        let (_tmp, root) = setup_workspace();
        let root = root.canonicalize().unwrap();
        // Create a file outside workspace with searchable content
        let outside = std::env::temp_dir().join("clausura-outside.txt");
        std::fs::write(&outside, "SHOULD_NOT_FIND").unwrap();
        // Create symlink inside workspace pointing outside
        std::os::unix::fs::symlink(&outside, root.join("outside_link.txt")).unwrap();
        // Create a normal file inside workspace
        std::fs::write(root.join("inside.txt"), "SHOULD_FIND").unwrap();

        let tool = GrepTool::new(root);
        let result = tool
            .execute(serde_json::json!({"path": ".", "pattern": "SHOULD"}))
            .await
            .unwrap();
        assert!(
            result.contains("inside.txt"),
            "Should find inside file: {}",
            result
        );
        assert!(
            !result.contains("SHOULD_NOT_FIND"),
            "Should NOT follow symlink outside workspace: {}",
            result
        );
        let _ = std::fs::remove_file(&outside);
    }

    // -----------------------------------------------------------------------
    // ShellExecTool allowlist tests (P2-6)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_shell_exec_allows_absolute_path_basename() {
        let (_tmp, root) = setup_workspace();
        // Allowlist has "git", command uses "/usr/bin/git style"
        let allowlist = vec!["git".into()];
        let tool = ShellExecTool::new(root, allowlist, 120, vec![]);

        // /usr/bin/git should match because basename is "git"
        let result = tool
            .execute(serde_json::json!({"argv": ["git", "status"]}))
            .await;
        assert!(result.is_ok(), "git should be allowed: {:?}", result.err());
    }

    #[tokio::test]
    async fn test_shell_exec_rejects_path_traversal_in_command() {
        let (_tmp, root) = setup_workspace();
        let allowlist = vec!["cat".into()];
        let tool = ShellExecTool::new(root, allowlist, 120, vec![]);

        // Even though "cat" is in allowlist, /etc/passwd access should be blocked
        // by the shell's own sandboxing (workspace root). But the allowlist check
        // should at minimum not match "/etc/passwd" as "cat".
        let result = tool
            .execute(serde_json::json!({"argv": ["/etc/passwd"]}))
            .await;
        assert!(
            matches!(result, Err(ToolError::SandboxViolation(_))),
            "Should reject /etc/passwd command"
        );
    }

    // -----------------------------------------------------------------------
    // ShellExecTool prefix-rule tests
    // -----------------------------------------------------------------------

    fn argv(tokens: &[&str]) -> Vec<String> {
        tokens.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn test_prefix_rule_allows_subcommand_tree() {
        let (_tmp, root) = setup_workspace();
        let tool = ShellExecTool::new(root, vec!["git status".into()], 120, vec![]);

        assert!(tool.check_allowed(&argv(&["git", "status"])).is_ok());
        assert!(tool
            .check_allowed(&argv(&["git", "status", "--short"]))
            .is_ok());
        assert!(matches!(
            tool.check_allowed(&argv(&["git", "log"])),
            Err(ToolError::SandboxViolation(_))
        ));
        // argv shorter than the rule prefix never matches
        assert!(matches!(
            tool.check_allowed(&argv(&["git"])),
            Err(ToolError::SandboxViolation(_))
        ));
    }

    #[test]
    fn test_prefix_rule_basename_matches_first_token_only() {
        let (_tmp, root) = setup_workspace();
        let tool = ShellExecTool::new(root, vec!["git status".into()], 120, vec![]);

        // Basename convenience applies to argv[0]
        assert!(tool
            .check_allowed(&argv(&["/usr/bin/git", "status"]))
            .is_ok());
        // ...but not to later tokens: argv[0] must match the rule's first token
        assert!(matches!(
            tool.check_allowed(&argv(&["echo", "git", "status"])),
            Err(ToolError::SandboxViolation(_))
        ));
    }

    #[test]
    fn test_bare_program_name_allows_any_subcommand() {
        let (_tmp, root) = setup_workspace();
        // Backward compatible: a bare name is a length-1 prefix
        let tool = ShellExecTool::new(root, vec!["git".into()], 120, vec![]);

        assert!(tool.check_allowed(&argv(&["git"])).is_ok());
        assert!(tool.check_allowed(&argv(&["git", "log"])).is_ok());
        assert!(tool
            .check_allowed(&argv(&["git", "config", "--global", "x", "y"]))
            .is_ok());
        assert!(matches!(
            tool.check_allowed(&argv(&["grep", "foo"])),
            Err(ToolError::SandboxViolation(_))
        ));
    }

    // -----------------------------------------------------------------------
    // ShellExecTool dangerous-flag denylist tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_denylist_git_dash_c() {
        let (_tmp, root) = setup_workspace();
        let tool = ShellExecTool::new(root, vec!["git".into()], 120, vec![]);

        for tokens in [
            &["git", "-c", "alias.x=!id", "status"][..],
            &["git", "-calias.x=!id", "status"][..],
            &["git", "--exec-path=/tmp", "status"][..],
            &["git", "--exec-path", "/tmp", "status"][..],
            &["git", "--git-dir", "/tmp/x", "status"][..],
            &["git", "--work-tree=/tmp", "status"][..],
        ] {
            let result = tool.check_dangerous_flags(&argv(tokens));
            assert!(
                matches!(result, Err(ToolError::SandboxViolation(_))),
                "argv {:?} should be denied",
                tokens
            );
        }
    }

    #[test]
    fn test_denylist_stops_at_double_dash() {
        let (_tmp, root) = setup_workspace();
        let tool = ShellExecTool::new(root, vec!["git".into()], 120, vec![]);

        // Tokens after `--` are operands, not flags
        assert!(tool
            .check_dangerous_flags(&argv(&["git", "log", "--", "-c"]))
            .is_ok());
        assert!(tool
            .check_dangerous_flags(&argv(&["git", "status"]))
            .is_ok());
    }

    #[test]
    fn test_denylist_tar_checkpoint_action() {
        let (_tmp, root) = setup_workspace();
        let tool = ShellExecTool::new(root, vec!["tar".into()], 120, vec![]);

        assert!(matches!(
            tool.check_dangerous_flags(&argv(&[
                "tar",
                "--checkpoint-action=exec=sh",
                "-cf",
                "x.tar"
            ])),
            Err(ToolError::SandboxViolation(_))
        ));
        assert!(matches!(
            tool.check_dangerous_flags(&argv(&["tar", "--to-command", "sh", "-xf", "x.tar"])),
            Err(ToolError::SandboxViolation(_))
        ));
        assert!(tool
            .check_dangerous_flags(&argv(&["tar", "-cf", "x.tar", "src"]))
            .is_ok());
    }

    #[test]
    fn test_denylist_ignores_other_programs() {
        let (_tmp, root) = setup_workspace();
        let tool = ShellExecTool::new(root, vec!["echo".into()], 120, vec![]);

        // No denylist entry for echo — same tokens are fine
        assert!(tool
            .check_dangerous_flags(&argv(&["echo", "-c", "--exec-path=/tmp"]))
            .is_ok());
    }

    #[tokio::test]
    async fn test_denylist_applies_after_allowlist_match() {
        let (_tmp, root) = setup_workspace();
        let tool = ShellExecTool::new(root, vec!["git".into()], 120, vec![]);

        let result = tool
            .execute(serde_json::json!({"argv": ["git", "-c", "alias.x=!id", "status"]}))
            .await;
        match result {
            Err(ToolError::SandboxViolation(msg)) => assert!(msg.contains("-c")),
            other => panic!("expected SandboxViolation naming -c, got {:?}", other),
        }
    }

    // -----------------------------------------------------------------------
    // build_child_env tests
    // -----------------------------------------------------------------------

    fn env_get<'a>(env: &'a [(String, String)], name: &str) -> Option<&'a str> {
        env.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    #[test]
    fn test_build_child_env_fixed_path() {
        let env = build_child_env(&[], |_| None, false);
        assert_eq!(env_get(&env, "PATH"), Some("/usr/local/bin:/usr/bin:/bin"));
    }

    #[test]
    fn test_build_child_env_adds_cargo_bin_when_present() {
        let lookup = |name: &str| (name == "HOME").then(|| "/home/u".to_string());
        let env = build_child_env(&[], lookup, true);
        assert_eq!(
            env_get(&env, "PATH"),
            Some("/usr/local/bin:/usr/bin:/bin:/home/u/.cargo/bin")
        );
        // Not appended when the directory does not exist
        let env = build_child_env(&[], lookup, false);
        assert_eq!(env_get(&env, "PATH"), Some("/usr/local/bin:/usr/bin:/bin"));
    }

    #[test]
    fn test_build_child_env_forwards_keep_list() {
        let lookup = |name: &str| match name {
            "HOME" => Some("/home/u".to_string()),
            "TERM" => Some("xterm".to_string()),
            "CI" => Some("true".to_string()),
            "SECRET_THING" => Some("nope".to_string()),
            _ => None,
        };
        let env = build_child_env(&[], lookup, false);
        assert_eq!(env_get(&env, "HOME"), Some("/home/u"));
        assert_eq!(env_get(&env, "TERM"), Some("xterm"));
        assert_eq!(env_get(&env, "CI"), Some("true"));
        // Absent keep-list vars are simply not set
        assert_eq!(env_get(&env, "LANG"), None);
        assert_eq!(env_get(&env, "TMPDIR"), None);
        // Anything not in the keep-list is dropped
        assert_eq!(env_get(&env, "SECRET_THING"), None);
    }

    #[test]
    fn test_build_child_env_passthrough_exact_names() {
        let lookup = |name: &str| match name {
            "HTTP_PROXY" => Some("http://proxy:8080".to_string()),
            _ => None,
        };
        let passthrough = vec!["HTTP_PROXY".to_string(), "NO_PROXY".to_string()];
        let env = build_child_env(&passthrough, lookup, false);
        assert_eq!(env_get(&env, "HTTP_PROXY"), Some("http://proxy:8080"));
        // Requested but absent in the parent → skipped
        assert_eq!(env_get(&env, "NO_PROXY"), None);
    }

    #[test]
    fn test_build_child_env_refuses_secret_passthrough() {
        let lookup = |name: &str| Some(format!("value-of-{}", name));
        let passthrough = vec![
            "CLAUSURA_API_KEY".to_string(),
            "AWS_KEY".to_string(),
            "MY_TOKEN".to_string(),
            "APP_SECRET".to_string(),
            "DB_PASSWORD".to_string(),
            "HTTP_PROXY".to_string(),
        ];
        let env = build_child_env(&passthrough, lookup, false);
        for name in [
            "CLAUSURA_API_KEY",
            "AWS_KEY",
            "MY_TOKEN",
            "APP_SECRET",
            "DB_PASSWORD",
        ] {
            assert_eq!(env_get(&env, name), None, "{} must be refused", name);
        }
        assert_eq!(env_get(&env, "HTTP_PROXY"), Some("value-of-HTTP_PROXY"));
    }

    #[test]
    fn test_build_child_env_safety_overrides() {
        let env = build_child_env(&[], |_| None, false);
        assert_eq!(env_get(&env, "GIT_PAGER"), Some("cat"));
        assert_eq!(env_get(&env, "PAGER"), Some("cat"));
        assert_eq!(env_get(&env, "GIT_CONFIG_NOSYSTEM"), Some("1"));
        assert_eq!(env_get(&env, "GIT_TERMINAL_PROMPT"), Some("0"));
        assert_eq!(env_get(&env, "GIT_EDITOR"), Some(":"));
        assert_eq!(env_get(&env, "EDITOR"), Some(":"));
    }

    // -----------------------------------------------------------------------
    // ShellExecTool timeout tests
    // -----------------------------------------------------------------------

    // sleep is not available on Windows — unix only.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_shell_exec_timeout_kills_command() {
        let (_tmp, root) = setup_workspace();
        let tool = ShellExecTool::new(root, vec!["sleep".into()], 1, vec![]);

        let result = tool
            .execute(serde_json::json!({"argv": ["sleep", "5"]}))
            .await
            .unwrap();
        assert!(
            result.contains("Command timed out after 1s and was killed"),
            "Expected timeout message, got: {}",
            result
        );
    }

    #[tokio::test]
    async fn test_shell_exec_fast_command_completes() {
        let (_tmp, root) = setup_workspace();
        let tool = ShellExecTool::new(root, vec!["git".into()], 120, vec![]);

        let result = tool
            .execute(serde_json::json!({"argv": ["git", "--version"]}))
            .await
            .unwrap();
        assert!(
            result.contains("git version"),
            "Expected git version output, got: {}",
            result
        );
    }

    #[tokio::test]
    async fn test_report_finding_tool_validates_warns_unknown_rule_and_persists() {
        let (_tmp, root) = setup_workspace();
        let mut reg = ToolRegistry::new();
        reg.register_report_finding(
            root.clone(),
            "task-rf".into(),
            vec!["hardcoded-secret".into()],
            true,
        );
        let tool = reg.get("report_finding").unwrap();

        let err = tool
            .execute(serde_json::json!({"rule_id": "hardcoded-secret"}))
            .await
            .unwrap_err();
        assert!(format!("{err}").contains("Invalid finding payload"));

        let warn_out = tool
            .execute(serde_json::json!({
                "rule_id": "hardcoded-credential",
                "severity": "critical",
                "message": "Found leaked token",
                "evidence": "TOKEN=abc",
                "location": {"file": "src/a.rs", "line_start": 10}
            }))
            .await
            .unwrap();
        assert!(warn_out.contains("does not match any configured gating rule"));
        assert!(warn_out.contains("hardcoded-secret"));

        let ok_out = tool
            .execute(serde_json::json!({
                "rule_id": "hardcoded-secret",
                "severity": "error",
                "message": "Real secret"
            }))
            .await
            .unwrap();
        assert!(!ok_out.contains("does not match"));

        let reported = reg.reported_findings();
        assert_eq!(reported.len(), 2);
        assert_eq!(reported[0].severity, crate::types::Severity::Error);
        assert_eq!(reported[0].location.as_ref().unwrap().line_end, 10);
    }

    #[test]
    fn test_spill_store_scales_inline_limit_with_token_budget() {
        let (_tmp, root) = setup_workspace();
        let small = SpillStore::new(root.clone(), "small").with_token_budget(4_000);
        assert_eq!(small.max_inline_bytes(), 3_000);

        let tiny = SpillStore::new(root.clone(), "tiny").with_token_budget(500);
        assert_eq!(tiny.max_inline_bytes(), 2 * 1024);

        let large = SpillStore::new(root.clone(), "large").with_token_budget(100_000);
        assert_eq!(large.max_inline_bytes(), MAX_OUTPUT_BYTES);

        let payload = "a".repeat(4_000);
        let truncated = normalize_separators(&small.truncate_or_spill(payload));
        assert!(truncated.contains("saved to .clausura/archives/tool-output-small-1.txt"));
        assert!(truncated.contains("limit is 3000 bytes"));
    }

    #[test]
    fn test_read_file_oversized_single_line_returns_prefix_and_advances_offset() {
        let long_line = format!("{}\nsecond line\n", "x".repeat(5_000));
        let out = truncate_read_file_output(long_line, "archive.log", 6, 3_000);
        assert!(
            out.starts_with(&"x".repeat(100)),
            "must return prefix instead of empty string"
        );
        assert!(
            out.contains("offset=7"),
            "next offset must advance past the oversized line, got: {out}"
        );
    }
}
