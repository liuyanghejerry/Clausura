use super::{floor_char_boundary, resolve_sandboxed_path, truncate_output_with_spill};
use super::{SpillStore, Tool, ToolError, ToolRegistry, MAX_OUTPUT_BYTES};
use async_trait::async_trait;
use grep_matcher::{LineTerminator, Matcher};
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{sinks::Lossy, BinaryDetection, SearcherBuilder};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::overrides::OverrideBuilder;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use walkdir::{DirEntry, WalkDir};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Rg,
    Fd,
}

struct WorkspaceSearch {
    kind: Kind,
    root: PathBuf,
    spill: Option<Arc<SpillStore>>,
}

pub(super) fn register(registry: &mut ToolRegistry, root: &Path, spill: Option<Arc<SpillStore>>) {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_owned());
    for kind in [Kind::Rg, Kind::Fd] {
        registry.register(WorkspaceSearch {
            kind,
            root: root.clone(),
            spill: spill.clone(),
        });
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    path: Option<String>,
    pattern: Option<String>,
    glob: Option<String>,
    ignore_case: Option<bool>,
    #[serde(default)]
    fixed_strings: bool,
    #[serde(default)]
    hidden: bool,
    max_results: Option<usize>,
}

#[async_trait]
impl Tool for WorkspaceSearch {
    fn name(&self) -> &str {
        match self.kind {
            Kind::Rg => "rg",
            Kind::Fd => "fd",
        }
    }

    fn description(&self) -> &str {
        match self.kind {
            Kind::Rg => "Search workspace file contents with ripgrep and return path:line:text. Omit pattern to list files (rg --files). Respects repository ignore files.",
            Kind::Fd => "Find workspace files and directories by basename regex. Returns relative paths. Respects repository ignore files.",
        }
    }

    fn parameters(&self) -> Value {
        let (pattern, case) = match self.kind {
            Kind::Rg => (
                "Line regex. Omit to list file paths.",
                "Case-insensitive matching (default false).",
            ),
            Kind::Fd => (
                "Basename regex. Omit to list all names.",
                "Case-insensitive matching (default smart case).",
            ),
        };
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "path": {"type": "string", "description": "Workspace-relative search path (default .)."},
                "pattern": {"type": "string", "description": pattern},
                "glob": {"type": "string", "description": "Filter paths by a glob such as *.rs or src/**/*.ts."},
                "ignore_case": {"type": "boolean", "description": case},
                "fixed_strings": {"type": "boolean", "description": "Match pattern as literal text."},
                "hidden": {"type": "boolean", "description": "Include hidden entries during traversal."},
                "max_results": {"type": "integer", "minimum": 1, "maximum": 200, "default": 50}
            }
        })
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let args = serde_json::from_value(args).map_err(search_error)?;
        let (kind, root, spill) = (self.kind, self.root.clone(), self.spill.clone());
        tokio::task::spawn_blocking(move || {
            let output = search(kind, &root, args)?;
            Ok(truncate_output_with_spill(output, spill.as_deref()))
        })
        .await
        .map_err(search_error)?
    }
}

fn search_error(error: impl std::fmt::Display) -> ToolError {
    ToolError::ExecutionFailed(error.to_string())
}

fn reserved(name: &std::ffi::OsStr) -> bool {
    name == ".git" || name == ".clausura"
}

// Load only regular ignore files from the workspace. Automatic ignore
// discovery can follow a symlinked ignore file or read the user's Git config.
fn local_ignore(dir: &Path, name: &str) -> Result<Option<Gitignore>, ToolError> {
    let path = dir.join(name);
    match path.symlink_metadata() {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(search_error(e)),
    }
    let mut builder = GitignoreBuilder::new(dir);
    if let Some(error) = builder.add(path) {
        return Err(search_error(error));
    }
    builder.build().map(Some).map_err(search_error)
}

struct IgnoreFiles {
    layers: [(&'static str, Vec<Gitignore>); 3],
}

impl IgnoreFiles {
    fn new(kind: Kind) -> Self {
        let specific = match kind {
            Kind::Rg => ".rgignore",
            Kind::Fd => ".fdignore",
        };
        Self {
            layers: [
                (specific, vec![]),
                (".ignore", vec![]),
                (".gitignore", vec![]),
            ],
        }
    }

    fn enter(&mut self, dir: &Path) -> Result<(), ToolError> {
        for (name, rules) in &mut self.layers {
            rules.extend(local_ignore(dir, name)?);
        }
        Ok(())
    }

    fn excludes(&mut self, path: &Path, is_dir: bool) -> bool {
        for (_, rules) in &mut self.layers {
            // The depth-first walker has left any sibling directories.
            rules.retain(|r| path.starts_with(r.path()));
        }
        self.layers
            .iter()
            .flat_map(|(_, rules)| rules.iter().rev())
            .map(|rules| rules.matched(path, is_dir))
            .find(|m| !m.is_none())
            .is_some_and(|m| m.is_ignore())
    }
}

/// Visit selected entries in path order until the consumer has enough results.
fn visit_entries(
    kind: Kind,
    root: &Path,
    args: &SearchArgs,
    mut visit: impl FnMut(&DirEntry) -> Result<bool, ToolError>,
) -> Result<(), ToolError> {
    let scope = resolve_sandboxed_path(root, args.path.as_deref().unwrap_or("."))?;
    let relative_scope = scope.strip_prefix(root).map_err(search_error)?;
    if relative_scope.iter().any(reserved) {
        return Err(ToolError::SandboxViolation(
            "Search excludes .git and .clausura".into(),
        ));
    }
    let mut ignores = IgnoreFiles::new(kind);
    if scope.is_dir() {
        let mut ancestor = root.to_owned();
        for component in relative_scope.iter() {
            ignores.enter(&ancestor)?;
            ancestor.push(component);
        }
    }

    let mut globs = OverrideBuilder::new(root);
    if let Some(glob) = &args.glob {
        globs.add(glob).map_err(search_error)?;
    }
    let globs = globs.build().map_err(search_error)?;
    let mut walk = WalkDir::new(&scope).sort_by_file_name().into_iter();
    while let Some(entry) = walk.next() {
        let entry = entry.map_err(search_error)?;
        let path = entry.path();
        let is_dir = entry.file_type().is_dir();
        let glob_match = globs.matched(path, is_dir);
        if glob_match.is_ignore()
            || (entry.depth() > 0
                && (reserved(entry.file_name())
                    || (!args.hidden && entry.file_name().as_encoded_bytes().starts_with(b"."))
                    || ignores.excludes(path, is_dir)))
        {
            if is_dir {
                walk.skip_current_dir();
            }
            continue;
        }
        if is_dir {
            ignores.enter(path)?;
            if kind == Kind::Rg
                || entry.depth() == 0
                || (globs.num_whitelists() > 0 && !glob_match.is_whitelist())
            {
                continue;
            }
        } else if !entry.file_type().is_file() {
            continue;
        }
        if !visit(&entry)? {
            break;
        }
    }
    Ok(())
}

fn search(kind: Kind, root: &Path, args: SearchArgs) -> Result<String, ToolError> {
    let limit = args.max_results.unwrap_or(50);
    if !(1..=200).contains(&limit) {
        return Err(search_error("max_results must be between 1 and 200"));
    }
    let mut builder = RegexMatcherBuilder::new();
    builder
        .fixed_strings(args.fixed_strings)
        .case_insensitive(args.ignore_case.unwrap_or(false))
        .case_smart(kind == Kind::Fd && args.ignore_case.is_none());
    if kind == Kind::Rg {
        builder.multi_line(true).crlf(true);
    }
    let matcher = args
        .pattern
        .as_deref()
        .map(|p| builder.build(p))
        .transpose()
        .map_err(search_error)?;
    let mut searcher = SearcherBuilder::new()
        .line_number(true)
        .line_terminator(LineTerminator::crlf())
        .binary_detection(BinaryDetection::quit(0))
        .heap_limit(Some(32 * 1024 * 1024))
        .build();

    let mut results = Vec::new();
    visit_entries(kind, root, &args, |entry| {
        let path = entry.path();
        let relative = path.strip_prefix(root).map_err(search_error)?.display();
        let matches_name = match &matcher {
            Some(re) if kind == Kind::Rg => {
                searcher
                    .search_path(
                        re,
                        path,
                        Lossy(|number, line| {
                            let line = line.trim_end_matches(['\r', '\n']);
                            let end = floor_char_boundary(line, MAX_OUTPUT_BYTES);
                            let suffix = if end < line.len() {
                                "… [line clipped]"
                            } else {
                                ""
                            };
                            results.push(format!("{relative}:{number}:{}{suffix}", &line[..end]));
                            Ok(results.len() <= limit)
                        }),
                    )
                    .map_err(|e| search_error(format!("{relative}: {e}")))?;
                return Ok(results.len() <= limit);
            }
            Some(re) => re
                .is_match(entry.file_name().as_encoded_bytes())
                .map_err(search_error)?,
            None => true,
        };
        if matches_name {
            let suffix = if entry.file_type().is_dir() { "/" } else { "" };
            results.push(format!("{relative}{suffix}"));
        }
        Ok(results.len() <= limit)
    })?;
    if results.len() > limit {
        results[limit] = format!("... [more than {limit} results, narrow the path or pattern]");
    }
    Ok(if results.is_empty() {
        "No matches.".into()
    } else {
        results.join("\n")
    })
}
