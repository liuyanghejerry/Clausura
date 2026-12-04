//! Deterministic 1-hop blast-radius discovery for modified symbols.
//!
//! A PR diff only shows *changed* files, yet altering a function's signature,
//! return shape, or security invariant frequently breaks *unchanged* callers
//! elsewhere in the repository. This module extracts modified symbol names from
//! a shard's unified diffs and runs `git grep -n -w -I` to surface bounded,
//! high-signal caller snippets outside the current shard.

use crate::shard::{is_generated_or_minified_path, is_lockfile_path, is_test_path, FileDiff};
use crate::types::BlastRadiusConfig;
use regex_lite::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

/// A symbol whose declaration or body changed inside a file diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModifiedSymbol {
    pub name: String,
    pub file: String,
    /// True when the declaration line itself appeared on a `-` or `+` line.
    pub signature_changed: bool,
}

/// One external reference site to a modified symbol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallSite {
    pub file: String,
    pub line: usize,
    /// Small ±2 line source excerpt around the reference.
    pub snippet: String,
    /// Whether `file` is also modified elsewhere in the PR (outside this shard).
    pub is_in_pr: bool,
}

/// Aggregated 1-hop caller impact for one modified symbol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolImpact {
    pub symbol: String,
    pub defined_in: String,
    pub signature_changed: bool,
    pub callers: Vec<CallSite>,
    pub total_callers: usize,
}

const NOISY_SYMBOLS: &[&str] = &[
    "new",
    "default",
    "main",
    "fmt",
    "clone",
    "drop",
    "from",
    "into",
    "init",
    "render",
    "setup",
    "teardown",
    "build",
    "parse",
    "run",
    "get",
    "set",
    "to_string",
    "index",
    "value",
    "error",
    "result",
    "config",
    "handle",
    "execute",
];

fn decl_regexes() -> &'static Vec<Regex> {
    static RE: OnceLock<Vec<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        [
            // Rust: pub(crate) async fn foo(
            r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)\b",
            // Rust/Go/TS struct/class/interface/trait/enum/type
            r"^\s*(?:export\s+)?(?:default\s+)?(?:pub(?:\([^)]*\))?\s+)?(?:abstract\s+)?(?:class|interface|struct|trait|enum|type)\s+([A-Za-z_][A-Za-z0-9_]*)\b",
            // JS/TS: export async function foo(
            r"^\s*(?:export\s+)?(?:default\s+)?(?:async\s+)?function\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*\(",
            // JS/TS: export const foo = (async)? (...) =>
            r"^\s*export\s+(?:const|let|var)\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*=\s*(?:async\s*)?(?:\(|function\b)",
            // Python: async def foo(
            r"^\s*(?:async\s+)?def\s+([A-Za-z_][A-Za-z0-9_]*)\s*\(",
            // Go: func (r *Recv) Foo( or func Foo(
            r"^\s*func\s+(?:\([^)]*\)\s*)?([A-Za-z_][A-Za-z0-9_]*)\s*\(",
        ]
        .iter()
        .filter_map(|p| Regex::new(p).ok())
        .collect()
    })
}

fn hunk_symbol_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:fn|function|def|func|class)\s+(?:\([^)]*\)\s*)?([A-Za-z_][A-Za-z0-9_]*)\b")
            .expect("valid regex")
    })
}

fn is_valid_symbol_name(name: &str) -> bool {
    if name.len() < 4 {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("test_") || lower.starts_with("mock_") || lower.starts_with("__") {
        return false;
    }
    !NOISY_SYMBOLS.contains(&lower.as_str())
}

/// Extract symbols whose declaration or enclosing function body changed in
/// `file_diff`. Declaration edits are tagged with `signature_changed = true`.
pub fn extract_modified_symbols(file_diff: &FileDiff) -> Vec<ModifiedSymbol> {
    let mut found: HashMap<String, bool> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let regexes = decl_regexes();
    let hunk_re = hunk_symbol_regex();

    let mut record = |name: String, sig_changed: bool| {
        if !is_valid_symbol_name(&name) {
            return;
        }
        match found.get_mut(&name) {
            Some(existing) => {
                if sig_changed {
                    *existing = true;
                }
            }
            None => {
                found.insert(name.clone(), sig_changed);
                order.push(name);
            }
        }
    };

    for raw in file_diff.diff.lines() {
        if raw.starts_with("@@") {
            if let Some(after) = raw.split("@@").nth(2) {
                if let Some(cap) = hunk_re.captures(after) {
                    if let Some(m) = cap.get(1) {
                        record(m.as_str().to_string(), false);
                    }
                }
            }
            continue;
        }
        let body = if let Some(rest) = raw.strip_prefix('+') {
            if raw.starts_with("+++") {
                continue;
            }
            rest
        } else if let Some(rest) = raw.strip_prefix('-') {
            if raw.starts_with("---") {
                continue;
            }
            rest
        } else {
            continue;
        };

        for re in regexes {
            if let Some(cap) = re.captures(body) {
                if let Some(m) = cap.get(1) {
                    record(m.as_str().to_string(), true);
                    break;
                }
            }
        }
    }

    order
        .into_iter()
        .map(|name| {
            let signature_changed = found.get(&name).copied().unwrap_or(false);
            ModifiedSymbol {
                name,
                file: file_diff.path.clone(),
                signature_changed,
            }
        })
        .collect()
}

/// Find 1-hop callers outside `shard_files` for symbols modified in this shard.
/// Uses `git grep -n -w -I` so only tracked, non-binary repository files are
/// scanned. Fails open (returns empty vec) outside a git repo.
pub fn find_unchanged_callers(
    workspace: &Path,
    shard_files: &[FileDiff],
    all_changed_paths: &HashSet<String>,
    cfg: &BlastRadiusConfig,
) -> Vec<SymbolImpact> {
    if !cfg.enabled || cfg.max_symbols_per_shard == 0 || cfg.max_callers_per_symbol == 0 {
        return Vec::new();
    }

    let shard_path_set: HashSet<&str> = shard_files.iter().map(|f| f.path.as_str()).collect();

    let mut symbols: Vec<ModifiedSymbol> = Vec::new();
    let mut seen_symbols: HashSet<String> = HashSet::new();
    for f in shard_files {
        if is_test_path(&f.path) {
            continue;
        }
        for sym in extract_modified_symbols(f) {
            if seen_symbols.insert(sym.name.clone()) {
                symbols.push(sym);
            }
        }
    }

    // Prioritize signature changes over body-only changes.
    symbols.sort_by(|a, b| {
        b.signature_changed
            .cmp(&a.signature_changed)
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.name.cmp(&b.name))
    });
    symbols.truncate(cfg.max_symbols_per_shard);

    let mut impacts = Vec::new();
    for sym in symbols {
        let output = match Command::new("git")
            .args(["grep", "-n", "-w", "-I", "--", &sym.name])
            .current_dir(workspace)
            .output()
        {
            Ok(out) => out,
            Err(_) => return Vec::new(),
        };
        // git grep exits 1 when no matches are found, 0 on matches, >1 on error.
        if !output.status.success() {
            continue;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut prod_unchanged: Vec<(String, usize)> = Vec::new();
        let mut prod_other_pr: Vec<(String, usize)> = Vec::new();
        let mut test_matches: Vec<(String, usize)> = Vec::new();
        let mut seen_file_line: HashSet<(String, usize)> = HashSet::new();

        for line in stdout.lines() {
            let mut parts = line.splitn(3, ':');
            let Some(file) = parts.next() else { continue };
            let Some(line_str) = parts.next() else {
                continue;
            };
            let matched_text = parts.next().unwrap_or("").trim_start();
            // Skip pure import/re-export lines so caller slots are spent on
            // actual invocation sites rather than module imports.
            if matched_text.starts_with("use ")
                || matched_text.starts_with("import ")
                || matched_text.starts_with("from ")
                || matched_text.starts_with("pub use ")
            {
                continue;
            }
            let Ok(line_no) = line_str.parse::<usize>() else {
                continue;
            };
            if shard_path_set.contains(file)
                || is_lockfile_path(file)
                || is_generated_or_minified_path(file)
                || file.ends_with(".md")
                || file.starts_with(".clausura")
            {
                continue;
            }
            if !seen_file_line.insert((file.to_string(), line_no)) {
                continue;
            }
            if is_test_path(file) {
                test_matches.push((file.to_string(), line_no));
            } else if all_changed_paths.contains(file) {
                prod_other_pr.push((file.to_string(), line_no));
            } else {
                prod_unchanged.push((file.to_string(), line_no));
            }
        }

        let total_callers = prod_unchanged.len() + prod_other_pr.len() + test_matches.len();
        if total_callers == 0 {
            continue;
        }

        // Prefer unchanged production callers first, then other-shard PR prod
        // callers, then test callers.
        let mut ordered = Vec::with_capacity(total_callers);
        ordered.extend(prod_unchanged);
        ordered.extend(prod_other_pr);
        ordered.extend(test_matches);

        let mut callers = Vec::new();
        for (file, line_no) in ordered.into_iter().take(cfg.max_callers_per_symbol) {
            let snippet = read_context_snippet(workspace, &file, line_no, 2);
            let is_in_pr = all_changed_paths.contains(&file);
            callers.push(CallSite {
                file,
                line: line_no,
                snippet,
                is_in_pr,
            });
        }

        impacts.push(SymbolImpact {
            symbol: sym.name,
            defined_in: sym.file,
            signature_changed: sym.signature_changed,
            callers,
            total_callers,
        });
    }

    impacts
}

fn read_context_snippet(workspace: &Path, rel_path: &str, line_no: usize, radius: usize) -> String {
    let Ok(content) = std::fs::read_to_string(workspace.join(rel_path)) else {
        return String::new();
    };
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() || line_no == 0 {
        return String::new();
    }
    let idx = (line_no - 1).min(lines.len() - 1);
    let start = idx.saturating_sub(radius);
    let end = (idx + radius + 1).min(lines.len());

    use std::fmt::Write;
    let mut out = String::new();
    for (i, text) in lines[start..end].iter().enumerate() {
        let cur = start + i + 1;
        let marker = if cur == line_no { '>' } else { ' ' };
        let clipped: String = text.chars().take(160).collect();
        let _ = writeln!(out, "    {marker}{cur:>4} | {clipped}");
    }
    out.trim_end().to_string()
}

/// Render [`SymbolImpact`] entries as a compact prompt block for `messages[2]`.
/// Returns `None` when there are no external callers.
pub fn format_impact_radius(impacts: &[SymbolImpact]) -> Option<String> {
    if impacts.is_empty() {
        return None;
    }
    use std::fmt::Write;
    let mut out = String::new();
    out.push_str(
        "IMPACT RADIUS (1-hop callers outside this shard — verify changed signatures/invariants do not break these callers):\n",
    );
    for impact in impacts {
        let kind = if impact.signature_changed {
            "signature/decl changed"
        } else {
            "body changed"
        };
        let shown = impact.callers.len();
        let _ = writeln!(
            out,
            "- Symbol `{}` (in {}, {}) — {} caller(s) outside shard (showing {}):",
            impact.symbol, impact.defined_in, kind, impact.total_callers, shown
        );
        for c in &impact.callers {
            let scope = if c.is_in_pr {
                "other PR shard"
            } else {
                "unchanged file"
            };
            let _ = writeln!(out, "  * {}:{} ({scope})", c.file, c.line);
            if !c.snippet.is_empty() {
                let _ = writeln!(out, "{}", c.snippet);
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_modified_symbols_across_languages() {
        let diff = "\
diff --git a/src/auth.rs b/src/auth.rs
--- a/src/auth.rs
+++ b/src/auth.rs
@@ -10,4 +10,4 @@ pub fn verify_session_token(tok: &str)
-pub fn check_tenant_access(user_id: u64, tenant_id: u64) -> bool {
+pub fn check_tenant_access(user_id: u64) -> bool {
     true
 }
@@ -40,2 +40,3 @@ pub fn refresh_cookie(req: &Req) {
+    let _ = req;
";
        let fd = FileDiff::new("src/auth.rs", diff);
        let syms = extract_modified_symbols(&fd);
        let check = syms
            .iter()
            .find(|s| s.name == "check_tenant_access")
            .expect("check_tenant_access found");
        assert!(check.signature_changed);

        let refresh = syms
            .iter()
            .find(|s| s.name == "refresh_cookie")
            .expect("refresh_cookie found from hunk header");
        assert!(!refresh.signature_changed);
    }

    #[test]
    fn test_find_unchanged_callers_in_git_repo() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "t@e.com"]);
        run(&["config", "user.name", "t"]);

        std::fs::create_dir_all(dir.path().join("src/routes")).unwrap();
        std::fs::write(
            dir.path().join("src/auth.rs"),
            "pub fn check_tenant_access(user_id: u64) -> bool { true }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/routes/export.rs"),
            "use crate::auth::check_tenant_access;\n\
             pub fn export_csv(uid: u64, tid: u64) {\n\
                 if !check_tenant_access(uid, tid) { return; }\n\
             }\n",
        )
        .unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "init"]);

        let shard_file = FileDiff::new(
            "src/auth.rs",
            "diff --git a/src/auth.rs b/src/auth.rs\n\
             --- a/src/auth.rs\n\
             +++ b/src/auth.rs\n\
             @@ -1,1 +1,1 @@\n\
             -pub fn check_tenant_access(user_id: u64, tenant_id: u64) -> bool { true }\n\
             +pub fn check_tenant_access(user_id: u64) -> bool { true }\n",
        );
        let mut changed = HashSet::new();
        changed.insert("src/auth.rs".to_string());

        let impacts = find_unchanged_callers(
            dir.path(),
            &[shard_file],
            &changed,
            &BlastRadiusConfig::default(),
        );
        assert_eq!(impacts.len(), 1);
        assert_eq!(impacts[0].symbol, "check_tenant_access");
        assert!(impacts[0].signature_changed);
        assert_eq!(impacts[0].callers.len(), 1);
        assert_eq!(impacts[0].callers[0].file, "src/routes/export.rs");
        assert_eq!(impacts[0].callers[0].line, 3);
        assert!(!impacts[0].callers[0].is_in_pr);
        assert!(impacts[0].callers[0]
            .snippet
            .contains("check_tenant_access(uid, tid)"));

        let rendered = format_impact_radius(&impacts).expect("formatted");
        assert!(rendered.contains("IMPACT RADIUS"));
        assert!(rendered.contains("src/routes/export.rs:3 (unchanged file)"));
    }
}
