//! Shard planning, bisection, and manifest building for diff-based audits.
//!
//! A large PR is split into bounded shards (groups of per-file diffs) so a
//! single agent run can always finish within its token/iteration budget.
//! When a shard still runs out of budget, it is bisected — by file list, or
//! by hunk boundaries for a single oversized file — and retried, instead of
//! re-billing the same oversized context.

use crate::risk::{tags_for_file, RiskHit};
use crate::rules::match_glob_path;
use crate::types::GateRule;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

/// Change classification parsed from a unified diff header.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeStatus {
    Added,
    #[default]
    Modified,
    Deleted,
    Renamed {
        from: String,
    },
}

/// One file's unified diff with planning metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileDiff {
    /// Workspace-relative path.
    pub path: String,
    /// Unified diff text (produced with `--unified=<context_lines>`).
    pub diff: String,
    /// Byte length of `diff`, cached for shard planning.
    pub diff_bytes: usize,
    /// First and last added line in the new file version; `None` when the
    /// change is deletions-only.
    pub changed_lines: Option<(u32, u32)>,
    /// File status (added, modified, deleted, renamed).
    #[serde(default)]
    pub status: FileChangeStatus,
    /// Count of `+` lines in hunks.
    #[serde(default)]
    pub added_lines: usize,
    /// Count of `-` lines in hunks.
    #[serde(default)]
    pub deleted_lines: usize,
    /// True when the git diff marks this file as binary.
    #[serde(default)]
    pub is_binary: bool,
    /// True when the file is a 100% pure rename with no content hunks.
    #[serde(default)]
    pub is_pure_rename: bool,
    /// Optional top-of-file header skeleton (imports/types/middleware) attached
    /// when a large file is pre-split across multiple hunk shards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header_skeleton: Option<String>,
}

impl FileDiff {
    pub fn new(path: impl Into<String>, diff: impl Into<String>) -> Self {
        let diff = diff.into();
        let diff_bytes = diff.len();
        let changed_lines = extract_changed_lines(&diff);
        let (status, added_lines, deleted_lines, is_binary, is_pure_rename) =
            parse_diff_stats(&diff);
        FileDiff {
            path: path.into(),
            diff,
            diff_bytes,
            changed_lines,
            status,
            added_lines,
            deleted_lines,
            is_binary,
            is_pure_rename,
            header_skeleton: None,
        }
    }
}

/// Summary of files excluded by the deterministic pre-sharding noise sieve.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterSummary {
    pub lockfiles: usize,
    pub generated_or_binary: usize,
    pub pure_renames: usize,
    pub excluded_by_config: usize,
    pub excluded_by_gating: usize,
}

impl FilterSummary {
    pub fn total_skipped(&self) -> usize {
        self.lockfiles
            + self.generated_or_binary
            + self.pure_renames
            + self.excluded_by_config
            + self.excluded_by_gating
    }
}

fn parse_diff_stats(diff: &str) -> (FileChangeStatus, usize, usize, bool, bool) {
    let mut is_new = false;
    let mut is_deleted = false;
    let mut rename_from: Option<String> = None;
    let mut is_binary = false;
    let mut in_hunk = false;
    let mut has_hunk = false;
    let mut added = 0usize;
    let mut deleted = 0usize;

    for line in diff.lines() {
        if line.starts_with("@@") {
            in_hunk = true;
            has_hunk = true;
            continue;
        }
        if !in_hunk {
            if line.starts_with("new file mode") || line == "--- /dev/null" {
                is_new = true;
            } else if line.starts_with("deleted file mode") || line == "+++ /dev/null" {
                is_deleted = true;
            } else if let Some(from) = line.strip_prefix("rename from ") {
                rename_from = Some(unquote_git_path(from));
            } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
                is_binary = true;
            }
            continue;
        }
        if line.starts_with('+') && !line.starts_with("+++") {
            added += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            deleted += 1;
        }
    }

    let is_pure_rename = rename_from.is_some() && !has_hunk && added == 0 && deleted == 0;
    let status = if let Some(from) = rename_from {
        FileChangeStatus::Renamed { from }
    } else if is_new {
        FileChangeStatus::Added
    } else if is_deleted {
        FileChangeStatus::Deleted
    } else {
        FileChangeStatus::Modified
    };
    (status, added, deleted, is_binary, is_pure_rename)
}

/// A group of files reviewed together as one bounded agent task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Shard {
    pub files: Vec<FileDiff>,
}

impl Shard {
    pub fn total_bytes(&self) -> usize {
        self.files.iter().map(|f| f.diff_bytes).sum()
    }

    pub fn paths(&self) -> Vec<&str> {
        self.files.iter().map(|f| f.path.as_str()).collect()
    }
}

/// Greedy planner: pack files into shards in input order until a shard
/// would exceed `max_diff_bytes` or `max_files_per_shard`, then start a new
/// one. A single file whose diff alone exceeds the byte budget still gets
/// its own shard — the orchestrator bisects it by hunks if it fails.
pub fn plan_shards(
    files: Vec<FileDiff>,
    max_diff_bytes: usize,
    max_files_per_shard: usize,
) -> Vec<Shard> {
    let mut shards: Vec<Shard> = Vec::new();
    let mut current = Shard { files: Vec::new() };
    let mut current_bytes = 0usize;

    for file in files {
        let fits_bytes =
            current_bytes + file.diff_bytes <= max_diff_bytes || current.files.is_empty();
        let fits_files = current.files.len() < max_files_per_shard;
        if !fits_bytes || !fits_files {
            if !current.files.is_empty() {
                shards.push(current);
            }
            current = Shard { files: Vec::new() };
            current_bytes = 0;
        }
        current_bytes += file.diff_bytes;
        current.files.push(file);
    }
    if !current.files.is_empty() {
        shards.push(current);
    }
    shards
}

/// Split a shard for a smaller retry.
///
/// Multi-file shards split by file list (order-preserving halves); a
/// single-file shard splits its diff by hunk boundaries. Returns `None`
/// when no further split is possible (one file, one hunk).
pub fn bisect_shard(shard: &Shard) -> Option<(Shard, Shard)> {
    if shard.files.len() > 1 {
        let mid = shard.files.len().div_ceil(2);
        let mut left = shard.files.clone();
        let right = left.split_off(mid);
        return Some((Shard { files: left }, Shard { files: right }));
    }
    let file = shard.files.first()?;
    let (l, r) = bisect_file_hunks(file)?;
    Some((Shard { files: vec![l] }, Shard { files: vec![r] }))
}

/// Split one file's diff at a hunk boundary near the byte midpoint. The
/// preamble (`diff --git`, `index`, `---`, `+++` lines) is duplicated into
/// both halves so each remains a valid unified diff. Returns `None` when
/// the diff has fewer than two hunks.
fn bisect_file_hunks(file: &FileDiff) -> Option<(FileDiff, FileDiff)> {
    let mut preamble = String::new();
    let mut hunks: Vec<String> = Vec::new();
    for line in file.diff.lines() {
        if line.starts_with("@@") {
            hunks.push(String::new());
        }
        match hunks.last_mut() {
            Some(cur) => {
                cur.push_str(line);
                cur.push('\n');
            }
            None => {
                preamble.push_str(line);
                preamble.push('\n');
            }
        }
    }
    if hunks.len() < 2 {
        return None;
    }

    let total: usize = hunks.iter().map(|h| h.len()).sum();
    let mut accumulated = 0usize;
    let mut split_at = hunks.len() / 2;
    for (i, hunk) in hunks.iter().enumerate() {
        accumulated += hunk.len();
        if accumulated >= total / 2 {
            split_at = i + 1;
            break;
        }
    }
    // Both halves must keep at least one hunk; clamp even when the last
    // hunk is what crossed the midpoint.
    split_at = split_at.clamp(1, hunks.len() - 1);

    let left: String = hunks[..split_at].concat();
    let right: String = hunks[split_at..].concat();
    let mut left_file = FileDiff::new(file.path.clone(), preamble.clone() + &left);
    let mut right_file = FileDiff::new(file.path.clone(), preamble + &right);
    left_file.header_skeleton.clone_from(&file.header_skeleton);
    right_file.header_skeleton.clone_from(&file.header_skeleton);
    Some((left_file, right_file))
}

/// Returns true when `path` is a common package-manager lockfile.
pub fn is_lockfile_path(path: &str) -> bool {
    let basename = path.rsplit('/').next().unwrap_or(path);
    matches!(
        basename,
        "Cargo.lock"
            | "package-lock.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "bun.lockb"
            | "poetry.lock"
            | "uv.lock"
            | "go.sum"
            | "Gemfile.lock"
            | "composer.lock"
            | "Podfile.lock"
            | "flake.lock"
    )
}

/// Returns true when `path` looks like generated, minified, vendored, or
/// snapshot output that adds token noise without review signal.
pub fn is_generated_or_minified_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".min.js")
        || lower.ends_with(".min.css")
        || lower.ends_with(".map")
        || lower.ends_with(".snap")
        || lower.ends_with(".pb.go")
        || lower.ends_with("_pb2.py")
        || lower.contains(".generated.")
        || lower.starts_with("dist/")
        || lower.contains("/dist/")
        || lower.starts_with("vendor/")
        || lower.contains("/vendor/")
        || lower.starts_with("node_modules/")
        || lower.contains("/node_modules/")
        || lower.starts_with("target/")
        || lower.contains("/target/")
}

/// Returns true when `path` is a test file (used to separate Prod vs Test
/// shard pools and risk-tiered scheduling).
pub fn is_test_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let basename = lower.rsplit('/').next().unwrap_or(&lower);
    lower.starts_with("tests/")
        || lower.contains("/tests/")
        || lower.starts_with("test/")
        || lower.contains("/test/")
        || lower.starts_with("__tests__/")
        || lower.contains("/__tests__/")
        || basename.contains("_test.")
        || basename.contains(".test.")
        || basename.contains(".spec.")
        || basename.contains("_spec.")
}

/// Returns true when `path` is a test or documentation-only file.
pub fn is_test_or_doc_path(path: &str) -> bool {
    if is_test_path(path) {
        return true;
    }
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".md")
        || lower.ends_with(".rst")
        || lower.ends_with(".txt")
        || lower.starts_with("docs/")
        || lower.contains("/docs/")
}

/// Filter out non-reviewable noise (lockfiles, binaries/generated output,
/// pure renames, user `exclude_paths`, and paths unreachable by any gating
/// rule) before sharding. Returns `(kept_diffs, summary)`.
pub fn filter_file_diffs(
    files: Vec<FileDiff>,
    ignore_lockfiles: bool,
    exclude_paths: &[String],
    gating_rules: &[GateRule],
) -> (Vec<FileDiff>, FilterSummary) {
    let mut kept = Vec::with_capacity(files.len());
    let mut summary = FilterSummary::default();

    for f in files {
        if ignore_lockfiles && is_lockfile_path(&f.path) {
            summary.lockfiles += 1;
            continue;
        }
        if f.is_binary || is_generated_or_minified_path(&f.path) {
            summary.generated_or_binary += 1;
            continue;
        }
        if f.is_pure_rename {
            summary.pure_renames += 1;
            continue;
        }
        if exclude_paths.iter().any(|p| match_glob_path(p, &f.path)) {
            summary.excluded_by_config += 1;
            continue;
        }
        if !gating_rules.is_empty() && !any_gating_rule_can_match(gating_rules, &f.path) {
            summary.excluded_by_gating += 1;
            continue;
        }
        kept.push(f);
    }

    (kept, summary)
}

fn any_gating_rule_can_match(rules: &[GateRule], path: &str) -> bool {
    rules.iter().any(|rule| {
        let included = rule.paths.is_empty() || rule.paths.iter().any(|p| match_glob_path(p, path));
        let excluded = rule.exclude_paths.iter().any(|p| match_glob_path(p, path));
        included && !excluded
    })
}

/// Extract a compact top-of-file header skeleton (up to 40 lines / 1500 bytes)
/// so hunk-split shards of a large file keep imports, type definitions, and
/// middleware declarations in view.
pub fn extract_file_skeleton(workspace: &Path, rel_path: &str) -> Option<String> {
    let full_path = workspace.join(rel_path);
    let content = std::fs::read_to_string(full_path).ok()?;
    let mut out = String::new();
    const MAX_LINES: usize = 40;
    const MAX_BYTES: usize = 1500;
    for (idx, line) in content.lines().take(MAX_LINES).enumerate() {
        let next_len = out.len() + line.len() + 1;
        if next_len > MAX_BYTES {
            if idx == 0 {
                let prefix: String = line.chars().take(MAX_BYTES).collect();
                out.push_str(&prefix);
                out.push('\n');
            }
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    let trimmed = out.trim_end();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Proactively split any single file whose diff exceeds `max_diff_bytes` along
/// hunk boundaries before bin-packing, attaching a compact file header skeleton
/// to each slice when `workspace` is provided.
pub fn pre_split_oversized_files(
    files: Vec<FileDiff>,
    max_diff_bytes: usize,
    workspace: Option<&Path>,
) -> Vec<FileDiff> {
    let mut out = Vec::with_capacity(files.len());
    for mut file in files {
        if file.diff_bytes <= max_diff_bytes {
            out.push(file);
            continue;
        }
        if file.header_skeleton.is_none() {
            if let Some(ws) = workspace {
                file.header_skeleton = extract_file_skeleton(ws, &file.path);
            }
        }
        split_file_recursive(file, max_diff_bytes, 0, &mut out);
    }
    out
}

fn split_file_recursive(
    file: FileDiff,
    max_diff_bytes: usize,
    depth: usize,
    out: &mut Vec<FileDiff>,
) {
    const MAX_PRE_SPLIT_DEPTH: usize = 5;
    if file.diff_bytes <= max_diff_bytes || depth >= MAX_PRE_SPLIT_DEPTH {
        out.push(file);
        return;
    }
    match bisect_file_hunks(&file) {
        Some((left, right)) => {
            split_file_recursive(left, max_diff_bytes, depth + 1, out);
            split_file_recursive(right, max_diff_bytes, depth + 1, out);
        }
        None => out.push(file),
    }
}

/// Affinity + bottom-up directory subtree bin-packer.
///
/// 1. Separates production files from test files so test churn never dilutes
///    production security/correctness shards.
/// 2. Within each pool, clusters files that share explicit import/use
///    references in their diff or share a directory + module stem prefix
///    (e.g. `order_handler.rs` and `order_repo.rs`).
/// 3. Packs clusters bottom-up by directory subtree (deepest directories first,
///    then merging sibling subtrees under the byte and file budgets).
pub fn plan_shards_affinity(
    files: Vec<FileDiff>,
    max_diff_bytes: usize,
    max_files_per_shard: usize,
) -> Vec<Shard> {
    if files.is_empty() {
        return Vec::new();
    }
    let mut prod = Vec::new();
    let mut tests = Vec::new();
    for f in files {
        if is_test_path(&f.path) {
            tests.push(f);
        } else {
            prod.push(f);
        }
    }
    let mut shards = pack_pool_affinity(prod, max_diff_bytes, max_files_per_shard);
    shards.extend(pack_pool_affinity(
        tests,
        max_diff_bytes,
        max_files_per_shard,
    ));
    shards
}

fn file_module_stem(path: &str) -> String {
    let basename = path.rsplit('/').next().unwrap_or(path);
    basename
        .split('.')
        .next()
        .unwrap_or(basename)
        .to_ascii_lowercase()
}

fn file_prefix_stem(path: &str) -> Option<String> {
    let stem = file_module_stem(path);
    let prefix = stem.split(['_', '-']).next().unwrap_or(&stem);
    if prefix.len() >= 4 {
        Some(prefix.to_string())
    } else {
        None
    }
}

fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("")
}

fn diff_references_stem(diff: &str, stem: &str) -> bool {
    if stem.len() < 4 {
        return false;
    }
    for line in diff.lines() {
        let trimmed = line.trim_start_matches(['+', '-', ' ']).trim_start();
        let is_import_line = trimmed.starts_with("use ")
            || trimmed.starts_with("import ")
            || trimmed.starts_with("from ")
            || trimmed.starts_with("mod ")
            || trimmed.starts_with("#include ")
            || trimmed.contains("require(");
        if !is_import_line {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if contains_word_token(&lower, stem) {
            return true;
        }
    }
    false
}

fn contains_word_token(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let end = abs + needle.len();
        let left_ok =
            abs == 0 || !(bytes[abs - 1].is_ascii_alphanumeric() || bytes[abs - 1] == b'_');
        let right_ok =
            end == bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

struct UnionFind {
    parent: Vec<usize>,
    bytes: Vec<usize>,
    count: Vec<usize>,
}

impl UnionFind {
    fn new(files: &[FileDiff]) -> Self {
        Self {
            parent: (0..files.len()).collect(),
            bytes: files.iter().map(|f| f.diff_bytes).collect(),
            count: vec![1; files.len()],
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            self.parent[x] = self.parent[self.parent[x]];
            x = self.parent[x];
        }
        x
    }

    fn try_union(&mut self, a: usize, b: usize, max_bytes: usize, max_files: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra == rb {
            return;
        }
        if self.bytes[ra] + self.bytes[rb] <= max_bytes
            && self.count[ra] + self.count[rb] <= max_files
        {
            self.parent[rb] = ra;
            self.bytes[ra] += self.bytes[rb];
            self.count[ra] += self.count[rb];
        }
    }
}

fn pack_pool_affinity(
    files: Vec<FileDiff>,
    max_diff_bytes: usize,
    max_files_per_shard: usize,
) -> Vec<Shard> {
    if files.is_empty() {
        return Vec::new();
    }
    let n = files.len();
    let mut uf = UnionFind::new(&files);
    let stems: Vec<String> = files.iter().map(|f| file_module_stem(&f.path)).collect();
    let prefixes: Vec<Option<String>> = files.iter().map(|f| file_prefix_stem(&f.path)).collect();

    // 1. Cluster by explicit import/use reference or shared directory + prefix stem.
    for i in 0..n {
        for j in (i + 1)..n {
            if files[i].path == files[j].path {
                continue;
            }
            let same_dir_stem = parent_dir(&files[i].path) == parent_dir(&files[j].path)
                && prefixes[i].is_some()
                && prefixes[i] == prefixes[j];
            let import_edge = diff_references_stem(&files[i].diff, &stems[j])
                || diff_references_stem(&files[j].diff, &stems[i]);
            if same_dir_stem || import_edge {
                uf.try_union(i, j, max_diff_bytes, max_files_per_shard);
            }
        }
    }

    // Collect clusters preserving relative order.
    let mut by_root: HashMap<usize, Vec<usize>> = HashMap::new();
    for i in 0..n {
        let r = uf.find(i);
        by_root.entry(r).or_default().push(i);
    }

    let mut file_slots: Vec<Option<FileDiff>> = files.into_iter().map(Some).collect();
    let mut clusters: Vec<(String, usize, Vec<FileDiff>)> = Vec::with_capacity(by_root.len());
    for mut idxs in by_root.into_values() {
        idxs.sort_unstable();
        let mut group = Vec::with_capacity(idxs.len());
        for idx in idxs {
            if let Some(f) = file_slots[idx].take() {
                group.push(f);
            }
        }
        if group.is_empty() {
            continue;
        }
        // Representative directory is the deepest parent directory in the cluster.
        let rep_dir = group
            .iter()
            .map(|f| parent_dir(&f.path))
            .max_by_key(|d| (d.matches('/').count(), *d))
            .unwrap_or("")
            .to_string();
        let depth = if rep_dir.is_empty() {
            0
        } else {
            rep_dir.matches('/').count() + 1
        };
        clusters.push((rep_dir, depth, group));
    }

    // 2. Sort bottom-up by directory depth (deepest first), then by directory
    // path so sibling subtrees land adjacent to one another during bin-packing.
    clusters.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.2[0].path.cmp(&b.2[0].path))
    });

    // 3. Pack clusters greedily under budget.
    let mut shards: Vec<Shard> = Vec::new();
    let mut current: Vec<FileDiff> = Vec::new();
    let mut current_bytes = 0usize;

    for (_dir, _depth, group) in clusters {
        let group_bytes: usize = group.iter().map(|f| f.diff_bytes).sum();
        let group_len = group.len();
        let fits_bytes = current_bytes + group_bytes <= max_diff_bytes || current.is_empty();
        let fits_files = current.len() + group_len <= max_files_per_shard || current.is_empty();
        if !fits_bytes || !fits_files {
            shards.push(Shard { files: current });
            current = Vec::new();
            current_bytes = 0;
        }
        current_bytes += group_bytes;
        current.extend(group);
    }
    if !current.is_empty() {
        shards.push(Shard { files: current });
    }
    shards
}

/// Build an annotated PR topology tree suitable for injection into the shared
/// cross-shard context (`messages[1]`). Directories with more than 5
/// non-hotspot files auto-fold their non-hotspot entries into a single summary
/// line so 200-file PRs remain compact.
pub fn build_pr_topology_tree(
    all_files: &[FileDiff],
    risk_hits: &[RiskHit],
    filter_summary: Option<&FilterSummary>,
) -> String {
    use std::fmt::Write;

    if all_files.is_empty() {
        return String::new();
    }

    let mut by_dir: BTreeMap<&str, Vec<&FileDiff>> = BTreeMap::new();
    let mut total_added = 0usize;
    let mut total_deleted = 0usize;
    for f in all_files {
        total_added += f.added_lines;
        total_deleted += f.deleted_lines;
        by_dir.entry(parent_dir(&f.path)).or_default().push(f);
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "PR TOPOLOGY ({} file(s), +{total_added}/-{total_deleted}):",
        all_files.len()
    );

    const FOLD_THRESHOLD: usize = 5;
    for (dir, entries) in by_dir {
        let dir_label = if dir.is_empty() { "./" } else { dir };
        let _ = writeln!(out, "{dir_label}/");

        let mut hotspots = Vec::new();
        let mut normal = Vec::new();
        for f in entries {
            let tags = tags_for_file(risk_hits, &f.path);
            if !tags.is_empty() || matches!(f.status, FileChangeStatus::Deleted) {
                hotspots.push((f, tags));
            } else {
                normal.push(f);
            }
        }

        for (f, tags) in hotspots {
            write_topology_entry(&mut out, f, &tags);
        }

        if normal.len() > FOLD_THRESHOLD {
            let fold_add: usize = normal.iter().map(|f| f.added_lines).sum();
            let fold_del: usize = normal.iter().map(|f| f.deleted_lines).sum();
            let _ = writeln!(
                out,
                "  ... ({} other file(s), +{fold_add}/-{fold_del})",
                normal.len()
            );
        } else {
            for f in normal {
                write_topology_entry(&mut out, f, "");
            }
        }
    }

    if let Some(s) = filter_summary {
        if s.total_skipped() > 0 {
            let mut parts = Vec::new();
            if s.lockfiles > 0 {
                parts.push(format!("{} lockfile(s)", s.lockfiles));
            }
            if s.generated_or_binary > 0 {
                parts.push(format!("{} generated/binary", s.generated_or_binary));
            }
            if s.pure_renames > 0 {
                parts.push(format!("{} pure rename(s)", s.pure_renames));
            }
            if s.excluded_by_config > 0 {
                parts.push(format!("{} excluded by config", s.excluded_by_config));
            }
            if s.excluded_by_gating > 0 {
                parts.push(format!("{} outside gating scope", s.excluded_by_gating));
            }
            let _ = writeln!(out, "Filtered before sharding: {}", parts.join(", "));
        }
    }

    out
}

fn write_topology_entry(out: &mut String, f: &FileDiff, tags: &str) {
    use std::fmt::Write;
    let name = f.path.rsplit('/').next().unwrap_or(&f.path);
    let status_label = match &f.status {
        FileChangeStatus::Added => "New".to_string(),
        FileChangeStatus::Modified => "Mod".to_string(),
        FileChangeStatus::Deleted => "Del".to_string(),
        FileChangeStatus::Renamed { from } => format!("Ren<-{from}"),
    };
    if tags.is_empty() {
        let _ = writeln!(
            out,
            "  - {name} [{status_label} +{}/-{}]",
            f.added_lines, f.deleted_lines
        );
    } else {
        let _ = writeln!(
            out,
            "  - {name} [{status_label} +{}/-{}] [risk: {tags}]",
            f.added_lines, f.deleted_lines
        );
    }
}

/// Pure-Rust FIPS 180-4 SHA-256 returning lowercase hex.
/// Used for content-addressed shard cache keys without extra crate dependencies.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    use std::fmt::Write;
    let mut out = String::with_capacity(64);
    for word in h {
        let _ = write!(out, "{word:08x}");
    }
    out
}

/// Build the shard manifest for the agent's initial message: per-file
/// metadata plus the deterministic pre-scan hotspots.
pub fn build_manifest(shard: &Shard, risk_hits: &[RiskHit]) -> String {
    build_manifest_with_overview(shard, risk_hits, &[])
}

/// Build the shard manifest, optionally including a compact list of all
/// changed files in the PR so the reviewer has cross-file awareness without
/// reading the entire repository.
pub fn build_manifest_with_overview(
    shard: &Shard,
    risk_hits: &[RiskHit],
    all_pr_files: &[String],
) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "SHARD: {} file(s), {} diff bytes total",
        shard.files.len(),
        shard.total_bytes()
    );

    for file in &shard.files {
        let _ = writeln!(out, "FILE: {}", file.path);
        match file.changed_lines {
            Some((first, last)) => {
                let _ = writeln!(out, "CHANGED_LINES: {first}-{last}");
            }
            None => {
                let _ = writeln!(out, "CHANGED_LINES: (deletions only)");
            }
        }
        let _ = writeln!(out, "DIFF_BYTES: {}", file.diff_bytes);
        let tags = tags_for_file(risk_hits, &file.path);
        if tags.is_empty() {
            let _ = writeln!(out, "RISK_TAGS: (none)");
        } else {
            let _ = writeln!(out, "RISK_TAGS: {tags}");
        }
    }

    let shard_paths: Vec<&str> = shard.paths();
    let hotspots: Vec<&RiskHit> = risk_hits
        .iter()
        .filter(|h| shard_paths.contains(&h.file.as_str()))
        .collect();
    if hotspots.is_empty() {
        out.push_str(
            "CANDIDATE HOTSPOTS: none flagged by the deterministic pre-scan — review the full diff.\n",
        );
    } else {
        out.push_str("CANDIDATE HOTSPOTS (deterministic pre-scan of added lines — start here):\n");
        for h in hotspots {
            let _ = writeln!(out, "- {}:{} [{}] {}", h.file, h.line, h.tag, h.snippet);
        }
    }

    if all_pr_files.len() > shard.files.len() {
        const MAX_OVERVIEW_FILES: usize = 60;
        let _ = writeln!(
            out,
            "\nPR CHANGED FILES ({} total; inspect outside this shard only if needed to validate a finding):",
            all_pr_files.len()
        );
        for f in all_pr_files.iter().take(MAX_OVERVIEW_FILES) {
            let _ = writeln!(out, "- {f}");
        }
        if all_pr_files.len() > MAX_OVERVIEW_FILES {
            let _ = writeln!(
                out,
                "- ... (+{} more files)",
                all_pr_files.len() - MAX_OVERVIEW_FILES
            );
        }
    }
    out
}

/// Split a multi-file `git diff` output into per-file [`FileDiff`] entries in
/// a single pass, avoiding per-file `git diff` subprocess invocations.
/// Skips Clausura's own config/archive files.
pub fn split_unified_diff_by_file(full_diff: &str) -> Vec<FileDiff> {
    let mut sections: Vec<String> = Vec::new();
    for line in full_diff.split_inclusive('\n') {
        if line.starts_with("diff --git ") {
            sections.push(String::new());
        }
        if let Some(cur) = sections.last_mut() {
            cur.push_str(line);
        }
    }

    let mut out = Vec::with_capacity(sections.len());
    for section in sections {
        let Some(path) = extract_diff_section_path(&section) else {
            continue;
        };
        if path.is_empty()
            || path == ".clausura.yaml"
            || path == ".clausura.yml"
            || path.starts_with(".clausura/")
        {
            continue;
        }
        out.push(FileDiff::new(path, section));
    }
    out
}

/// Extract the workspace-relative file path from one `diff --git ...` section.
fn extract_diff_section_path(section: &str) -> Option<String> {
    let mut from_minus: Option<String> = None;
    for line in section.lines() {
        if let Some(rest) = line.strip_prefix("+++ ") {
            let p = unquote_git_path(rest.trim());
            if p != "/dev/null" {
                return Some(p.strip_prefix("b/").unwrap_or(&p).to_string());
            }
        } else if let Some(rest) = line.strip_prefix("--- ") {
            let p = unquote_git_path(rest.trim());
            if p != "/dev/null" {
                from_minus = Some(p.strip_prefix("a/").unwrap_or(&p).to_string());
            }
        } else if line.starts_with("@@") {
            break;
        }
    }
    if let Some(p) = from_minus {
        return Some(p);
    }
    // Fallback for binary/mode-only diffs without --- / +++ lines:
    // parse `diff --git a/<p> b/<p>`.
    let header = section.lines().next()?.strip_prefix("diff --git ")?;
    if let Some(idx) = header.rfind(" b/") {
        return Some(unquote_git_path(&header[idx + 3..]));
    }
    None
}

fn unquote_git_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2 {
        serde_json::from_str::<String>(trimmed)
            .unwrap_or_else(|_| trimmed[1..trimmed.len() - 1].to_string())
    } else {
        trimmed.to_string()
    }
}

/// Extract the min/max added line numbers from a unified diff.
fn extract_changed_lines(diff: &str) -> Option<(u32, u32)> {
    let mut new_line: u32 = 0;
    let mut in_hunk = false;
    let mut first: Option<u32> = None;
    let mut last: u32 = 0;

    for raw in diff.lines() {
        if raw.starts_with("@@") {
            new_line = parse_new_start(raw)?;
            in_hunk = true;
            continue;
        }
        if !in_hunk {
            continue;
        }
        if raw.starts_with('+') {
            if first.is_none() {
                first = Some(new_line);
            }
            last = new_line;
            new_line += 1;
        } else if raw.starts_with(' ') || raw.is_empty() {
            new_line += 1;
        }
    }
    first.map(|f| (f, last))
}

fn parse_new_start(header: &str) -> Option<u32> {
    let token = header
        .split_whitespace()
        .find(|t| t.starts_with('+') && t.len() > 1)?;
    let start = token[1..].split(',').next()?;
    start.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a FileDiff whose total diff size is (within rounding) `bytes`.
    fn file(path: &str, bytes: usize) -> FileDiff {
        let overhead = format!(
            "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1,3 +1,3 @@\n+\n context\n+\n"
        )
        .len();
        let content = bytes.saturating_sub(overhead);
        let diff = format!(
            "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1,3 +1,3 @@\n+{}\n context\n+{}\n",
            "a".repeat(content / 2),
            "b".repeat(content / 2)
        );
        FileDiff::new(path, diff)
    }

    #[test]
    fn test_file_diff_metadata() {
        let f = FileDiff::new(
            "src/a.ts",
            "--- a/src/a.ts\n+++ b/src/a.ts\n@@ -5,2 +10,4 @@\n ctx\n+new1\n+new2\n",
        );
        assert!(f.diff_bytes > 0);
        assert_eq!(f.changed_lines, Some((11, 12)));
    }

    #[test]
    fn test_changed_lines_deletions_only() {
        let f = FileDiff::new("src/b.ts", "@@ -3,2 +3,1 @@\n-deleted\n ctx\n");
        assert_eq!(f.changed_lines, None);
    }

    #[test]
    fn test_plan_shards_packs_under_byte_budget() {
        let files = vec![file("a.ts", 100), file("b.ts", 100), file("c.ts", 100)];
        let shards = plan_shards(files, 250, 10);
        assert_eq!(shards.len(), 2);
        assert_eq!(shards[0].paths(), vec!["a.ts", "b.ts"]);
        assert_eq!(shards[1].paths(), vec!["c.ts"]);
    }

    #[test]
    fn test_plan_shards_respects_file_cap() {
        let files = vec![file("a.ts", 10), file("b.ts", 10), file("c.ts", 10)];
        let shards = plan_shards(files, 10_000, 2);
        assert_eq!(shards.len(), 2);
        assert_eq!(shards[0].files.len(), 2);
        assert_eq!(shards[1].files.len(), 1);
    }

    #[test]
    fn test_plan_shards_oversized_single_file_gets_own_shard() {
        let files = vec![file("a.ts", 10), file("big.ts", 100_000), file("b.ts", 10)];
        let shards = plan_shards(files, 1000, 10);
        assert_eq!(
            shards.len(),
            3,
            "oversized file isolates into its own shard"
        );
        assert_eq!(shards[1].paths(), vec!["big.ts"]);
    }

    #[test]
    fn test_plan_shards_empty_input() {
        assert!(plan_shards(vec![], 100, 10).is_empty());
    }

    #[test]
    fn test_bisect_shard_multi_file_halves() {
        let files = vec![
            file("a.ts", 10),
            file("b.ts", 10),
            file("c.ts", 10),
            file("d.ts", 10),
        ];
        let shard = Shard { files };
        let (l, r) = bisect_shard(&shard).unwrap();
        assert_eq!(l.paths(), vec!["a.ts", "b.ts"]);
        assert_eq!(r.paths(), vec!["c.ts", "d.ts"]);
    }

    #[test]
    fn test_bisect_shard_single_file_by_hunks() {
        let diff = "diff --git a/big.ts b/big.ts\n--- a/big.ts\n+++ b/big.ts\n\
                    @@ -1,3 +1,3 @@\n+first hunk change\n ctx\n ctx\n\
                    @@ -20,3 +20,3 @@\n ctx\n+second hunk change\n ctx\n";
        let shard = Shard {
            files: vec![FileDiff::new("big.ts", diff)],
        };
        let (l, r) = bisect_shard(&shard).unwrap();
        assert_eq!(l.files.len(), 1);
        assert_eq!(r.files.len(), 1);
        assert_eq!(l.files[0].path, "big.ts");
        assert!(l.files[0].diff.contains("first hunk change"));
        assert!(!l.files[0].diff.contains("second hunk change"));
        assert!(r.files[0].diff.contains("second hunk change"));
        // Both halves keep the preamble, so each stays a valid diff.
        assert!(l.files[0].diff.contains("diff --git"));
        assert!(r.files[0].diff.contains("diff --git"));
    }

    #[test]
    fn test_bisect_shard_single_hunk_is_terminal() {
        let diff = "--- a/x.ts\n+++ b/x.ts\n@@ -1,9 +1,9 @@\n+a\n+b\n+c\n ctx\n ctx\n";
        let shard = Shard {
            files: vec![FileDiff::new("x.ts", diff)],
        };
        assert!(bisect_shard(&shard).is_none());
    }

    #[test]
    fn test_build_manifest_fields() {
        let shard = Shard {
            files: vec![file("services/data-manager.ts", 200)],
        };
        let hits = vec![RiskHit {
            tag: "filesystem".to_string(),
            file: "services/data-manager.ts".to_string(),
            line: 472,
            snippet: "fs.writeFile(path, data)".to_string(),
        }];
        let manifest = build_manifest(&shard, &hits);
        assert!(manifest.contains("SHARD: 1 file(s)"), "got: {manifest}");
        assert!(manifest.contains("FILE: services/data-manager.ts"));
        assert!(manifest.contains("CHANGED_LINES: "));
        assert!(manifest.contains("DIFF_BYTES: "));
        assert!(manifest.contains("RISK_TAGS: filesystem"));
        assert!(manifest.contains("CANDIDATE HOTSPOTS"));
        assert!(manifest.contains("- services/data-manager.ts:472 [filesystem] fs.writeFile"));
    }

    #[test]
    fn test_build_manifest_without_hits() {
        let shard = Shard {
            files: vec![file("a.ts", 50)],
        };
        let manifest = build_manifest(&shard, &[]);
        assert!(manifest.contains("RISK_TAGS: (none)"));
        assert!(manifest.contains("none flagged by the deterministic pre-scan"));
    }

    #[test]
    fn test_build_manifest_with_pr_overview() {
        let shard = Shard {
            files: vec![file("src/a.ts", 50)],
        };
        let all_files = vec![
            "src/a.ts".to_string(),
            "src/b.ts".to_string(),
            "src/c.ts".to_string(),
        ];
        let manifest = build_manifest_with_overview(&shard, &[], &all_files);
        assert!(manifest.contains("PR CHANGED FILES (3 total"));
        assert!(manifest.contains("- src/b.ts"));
        assert!(manifest.contains("- src/c.ts"));
    }

    #[test]
    fn test_split_unified_diff_by_file_parses_multiple_and_skips_clausura() {
        let full = "\
diff --git a/src/a.ts b/src/a.ts
--- a/src/a.ts
+++ b/src/a.ts
@@ -1,2 +1,3 @@
 line1
+added_a
diff --git a/.clausura.yaml b/.clausura.yaml
--- a/.clausura.yaml
+++ b/.clausura.yaml
@@ -1 +1 @@
+version: 1
diff --git a/src/deleted.ts b/src/deleted.ts
--- a/src/deleted.ts
+++ /dev/null
@@ -1,2 +0,0 @@
-gone
";
        let diffs = split_unified_diff_by_file(full);
        assert_eq!(diffs.len(), 2);
        assert_eq!(diffs[0].path, "src/a.ts");
        assert!(diffs[0].diff.contains("+added_a"));
        assert_eq!(diffs[1].path, "src/deleted.ts");
        assert_eq!(diffs[1].changed_lines, None);
        assert_eq!(diffs[1].status, FileChangeStatus::Deleted);
        assert_eq!(diffs[1].deleted_lines, 1);
    }

    #[test]
    fn test_filter_file_diffs_sieve() {
        let lock = file("Cargo.lock", 200);
        let minified = file("assets/app.min.js", 200);
        let pure_rename = FileDiff::new(
            "src/new_name.rs",
            "diff --git a/src/old_name.rs b/src/new_name.rs\nsimilarity index 100%\nrename from src/old_name.rs\nrename to src/new_name.rs\n",
        );
        assert!(pure_rename.is_pure_rename);
        let excluded_cfg = file("docs/notes.md", 100);
        let outside_gating = file("scripts/tool.py", 100);
        let kept_prod = file("src/auth.rs", 150);

        let gating_rules = vec![GateRule {
            rule_id: "security/*".into(),
            description: "security".into(),
            min_severity: crate::types::Severity::Error,
            max_findings: 0,
            action: crate::types::GateAction::Fail,
            paths: vec!["src/**".into()],
            exclude_paths: vec![],
        }];

        let (kept, summary) = filter_file_diffs(
            vec![
                lock,
                minified,
                pure_rename,
                excluded_cfg,
                outside_gating,
                kept_prod,
            ],
            true,
            &["docs/**".into()],
            &gating_rules,
        );
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].path, "src/auth.rs");
        assert_eq!(summary.lockfiles, 1);
        assert_eq!(summary.generated_or_binary, 1);
        assert_eq!(summary.pure_renames, 1);
        assert_eq!(summary.excluded_by_config, 1);
        assert_eq!(summary.excluded_by_gating, 1);
        assert_eq!(summary.total_skipped(), 5);
    }

    #[test]
    fn test_pre_split_oversized_files_attaches_header_skeleton() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(
            src_dir.join("big.rs"),
            "use crate::auth::Guard;\nstruct Service {}\n// rest of file\n",
        )
        .unwrap();

        let big_diff = format!(
            "diff --git a/src/big.rs b/src/big.rs\n--- a/src/big.rs\n+++ b/src/big.rs\n\
             @@ -10,3 +10,4 @@\n+{}\n ctx\n\
             @@ -90,3 +91,4 @@\n+{}\n ctx\n",
            "a".repeat(200),
            "b".repeat(200)
        );
        let split = pre_split_oversized_files(
            vec![FileDiff::new("src/big.rs", big_diff)],
            300,
            Some(dir.path()),
        );
        assert_eq!(split.len(), 2);
        for slice in &split {
            let skel = slice.header_skeleton.as_deref().expect("skeleton attached");
            assert!(skel.contains("use crate::auth::Guard;"));
        }
    }

    #[test]
    fn test_plan_shards_affinity_separates_prod_and_tests_and_groups_imports() {
        let auth = FileDiff::new(
            "src/auth/token.rs",
            "diff --git a/src/auth/token.rs b/src/auth/token.rs\n--- a/src/auth/token.rs\n+++ b/src/auth/token.rs\n@@ -1,2 +1,3 @@\n+pub fn verify() {}\n",
        );
        let route = FileDiff::new(
            "src/routes/admin.rs",
            "diff --git a/src/routes/admin.rs b/src/routes/admin.rs\n--- a/src/routes/admin.rs\n+++ b/src/routes/admin.rs\n@@ -1,2 +1,3 @@\n+use crate::auth::token;\n+pub fn handle() {}\n",
        );
        let unrelated = FileDiff::new(
            "src/ui/theme.rs",
            "diff --git a/src/ui/theme.rs b/src/ui/theme.rs\n--- a/src/ui/theme.rs\n+++ b/src/ui/theme.rs\n@@ -1,2 +1,3 @@\n+pub const COLOR: &str = \"blue\";\n",
        );
        let test_file = FileDiff::new(
            "tests/auth_test.rs",
            "diff --git a/tests/auth_test.rs b/tests/auth_test.rs\n--- a/tests/auth_test.rs\n+++ b/tests/auth_test.rs\n@@ -1,2 +1,3 @@\n+#[test] fn t() {}\n",
        );

        let shards = plan_shards_affinity(vec![unrelated, auth, test_file, route], 10_000, 2);
        // Prod pool has 3 files (auth + route clustered together via `use ... token`, plus unrelated).
        // Test pool is strictly separated into its own shard.
        let test_shard = shards
            .iter()
            .find(|s| s.paths().contains(&"tests/auth_test.rs"))
            .unwrap();
        assert_eq!(test_shard.paths(), vec!["tests/auth_test.rs"]);

        let auth_shard = shards
            .iter()
            .find(|s| s.paths().contains(&"src/auth/token.rs"))
            .unwrap();
        assert!(
            auth_shard.paths().contains(&"src/routes/admin.rs"),
            "importing file should co-locate with imported module: {:?}",
            auth_shard.paths()
        );
    }

    #[test]
    fn test_build_pr_topology_tree_folds_large_non_hotspot_dirs() {
        let mut files = vec![file("src/auth/login.rs", 100)];
        for i in 0..7 {
            files.push(file(&format!("src/models/m{i}.rs"), 80));
        }
        let hits = vec![RiskHit {
            tag: "auth".into(),
            file: "src/auth/login.rs".into(),
            line: 2,
            snippet: "verify_jwt".into(),
        }];
        let summary = FilterSummary {
            lockfiles: 1,
            ..Default::default()
        };
        let tree = build_pr_topology_tree(&files, &hits, Some(&summary));
        assert!(tree.contains("PR TOPOLOGY (8 file(s)"));
        assert!(tree.contains("login.rs [Mod +2/-0] [risk: auth]"));
        assert!(tree.contains("... (7 other file(s)"));
        assert!(tree.contains("Filtered before sharding: 1 lockfile(s)"));
    }

    #[test]
    fn test_sha256_hex_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
