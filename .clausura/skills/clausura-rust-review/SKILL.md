---
name: clausura-rust-review
description: Security, sandbox integrity, and fail-closed gating checklist for Clausura PRs
---

# Clausura Self-Review Checklist

Load this skill with `read_skill` and inspect the committed PR diff (`git_diff`). Read surrounding Rust source with `read_file` only where needed to verify a concrete issue before reporting it.

## 1. Tool & MCP Sandbox Integrity (`sandbox-escape`, severity: `error`)
- Verify `read_file`, `list_files`, `grep`, `suppression`, and `jev` source-context readers canonicalize paths and reject `..` or symlink escapes outside `workspace_root`.
- Verify `shell_exec` never invokes a shell (`sh -c`), enforces `tool_allowlist` argv prefixes and dangerous-flag denylists, and scrubs `CLAUSURA_API_KEY` and secret-shaped environment variables.
- Verify subprocess spawners (`shell_exec`, `mcp`) do not leak `CLAUSURA_API_KEY` or `TYPESAFE_API_KEY` into child processes unless explicitly configured by the user.

## 2. Fail-Closed Pipeline Semantics (`fail-open-regression`, severity: `error`)
- Verify incomplete runs (`iteration_limit`, `context_limit`, `token_cap`, `length`, `timeout`, `malformed_json`, `shard_incomplete`) never return exit code `0` when `on_incomplete: fail` or `on_shard_incomplete: fail` is active.
- Verify corrective JSON recovery or partial ledger merges preserve the original `incomplete_reason` when a sweep did not finish cleanly.

## 3. Hardcoded Secrets (`hardcoded-secret`, severity: `error`)
- Flag real API keys, tokens, or credentials committed in source, scripts, or workflows.
- Ignore obvious test/eval fixtures (`sk-test`, `sk-ant-test`, `sk-eval-seeded-*`, `REPLACE_ME`, `example-*`).

## 4. Production Panics (`panic-unwrap`, severity: `warning`)
- Flag `.unwrap()` / `.expect()` on fallible filesystem I/O, HTTP responses, user YAML/JSON input, or slice indexing in non-`#[cfg(test)]` code inside `crates/*/src/**`.
- Do NOT flag `.unwrap()` inside `#[cfg(test)] mod tests` blocks or provably infallible compile-time regex literals.
