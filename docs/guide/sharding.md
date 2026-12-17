# Sharded Audits (Large PRs)

A pull request with a multi-thousand-line diff cannot be reviewed by a single
agent run: the model spends its context reading, the budget evaporates, and
the run ends *incomplete* with zero findings. The sharding path splits the
same review into bounded per-file shards so every agent run can actually
finish.

## How it works

Adding a `sharding:` section to `.clausura.yaml` (or passing `--base <ref>` on a
large PR exceeding 128 KiB / 12 reviewable files) runs the Sharded Review v2
pipeline:

1. **Collect & Sieve** — a single `git diff -M --no-ext-diff --unified=<context_lines>`
   between `git merge-base <base> HEAD` and `HEAD` is split into per-file diffs.
   A deterministic noise sieve filters lockfiles (`ignore_lockfiles: true`),
   generated/minified/binary files, pure 100% renames, `exclude_paths`, and
   files outside all configured `gating_rules` path scopes before sharding.
2. **Bidirectional Pre-scan** — a deterministic regex scanner (`risk.rs`) flags
   candidate hotspots on both *added* lines (routes, SQL, string-built SQL,
   request-body, filesystem, auth, logging, exec, crypto) and *deleted* security
   guards (`removed-auth`, `removed-validation`, `removed-tenant-scope`,
   suppressed when a matching guard is re-added in the same hunk).
3. **Pre-split & Affinity Packing** — oversized files (`> max_diff_bytes`) are
   proactively split along hunk boundaries with a compact top-of-file header
   skeleton attached (imports/types/middleware). Remaining files are separated
   into Production vs. Test pools, clustered by import/module affinity, and
   packed bottom-up by directory subtree under `max_diff_bytes` /
   `max_files_per_shard` (default 128 KiB / 8 files).
4. **Shared PR Context (`messages[1]`, Prompt-Cache Friendly)** — built once
   byte-identically across all shards:
   - **PR Intent Brief** (`<untrusted_pr_context>`): PR title, description,
     labels, and commit subjects from GitHub/GitLab CI or `git log`, fenced
     against prompt injection.
   - **PR Topology Tree**: annotated directory diffstat tree (`[New/Mod/Del/Ren +A/-D]`,
     risk tags, auto-folding large non-hotspot directories).
   - **Pass-1 Contract Deltas** (enabled by default when `shards >= 2`): fast,
     no-tool factual extraction of cross-file signature/behavior deltas
     (fail-open; configurable via `contract_summary`).
   - **Preflight Summary**: configured `preflight` MCP checks run once per PR
     before shard dispatch, and their deterministic findings are merged into
     final gating.
5. **1-Hop Blast Radius & Risk-Tiered Review (`messages[2]`)** — for each shard,
   Clausura extracts modified symbols and runs `git grep -n -w -I` to surface
   bounded 1-hop callers outside the shard (`IMPACT RADIUS`). Shards are
   scheduled by risk tier (Tier-A hotspots/callers → Tier-B prod → Tier-C
   tests/docs with capped iterations). Completed shards can be reused across
   follow-up PR commits via the content-addressed SHA-256 shard cache
   (`cache_dir` / `--shard-cache-dir` / `CLAUSURA_SHARD_CACHE_DIR`).
6. **Retry & Aggregate** — an incomplete shard is bisected and retried up to
   `max_splits` times. All findings are deduplicated, verified (if enabled),
   merged with deterministic preflight findings, filtered by suppressions and
   baseline, and evaluated against gating rules.

## Configuration

```yaml
task:
  timeout_secs: 1800           # overall wall-clock deadline across all shards
  sharding:
    mode: auto                 # always (default) | auto | off
    base: origin/main          # required unless mode: off
    auto_threshold_bytes: 40960  # mode: auto single-task cutoff (default 40 KiB)
    auto_threshold_files: 6    # mode: auto file-count cutoff (default 6)
    paths: ["packages/server/src"]   # optional path filters
    exclude_paths: ["**/*.fixture.json"]  # extra noise exclusions
    ignore_lockfiles: true     # skip Cargo.lock, package-lock.json, etc.
    max_diff_bytes: 131072     # per-shard diff budget (default 128 KiB)
    max_files_per_shard: 8     # file-count cap per shard
    max_splits: 3              # bisect depth on incomplete retries
    context_lines: 20          # --unified context per hunk
    concurrency: 1             # max concurrent shards (default 1; env CLAUSURA_SHARD_CONCURRENCY)
    on_shard_incomplete: bisect   # bisect | fail | pass
    pr_context: true           # inject fenced <untrusted_pr_context> PR brief
    blast_radius:              # 1-hop unchanged caller discovery via git grep
      enabled: true
      max_symbols_per_shard: 12
      max_callers_per_symbol: 5
    contract_summary:          # Pass-1 cross-shard factual contract deltas
      enabled: true            # runs automatically when shards >= 2 (fail-open)
      # model: gpt-5.4-mini    # optional lighter model for Pass-1
      timeout_secs: 60
    cache_dir: .clausura-cache/shards  # or --shard-cache-dir / CLAUSURA_SHARD_CACHE_DIR
    per_shard:                 # budget overrides for each shard run
      token_budget: 300000
      max_total_tokens: 300000
      max_iterations: 12
      timeout_secs: 300
    risk_patterns:             # optional extra pre-scan patterns (tag: regex)
      internal-endpoint: "/internal/[a-z]+"
```

See [`examples/sharded-security-audit.yaml`](../../examples/sharded-security-audit.yaml)
for a complete security-audit configuration.

A starting point for shard sizing:

- 50–150 KB of diff per shard
- 100k–300k token budget per shard
- 8–15 iterations
- 2–5 minutes timeout

For large PRs with DeepSeek Flash, try `task.max_output_tokens: 49152`
and `sharding.per_shard.timeout_secs: 600`. In a large Rust PR review, five
of six retried shards needed more than 16,384 tokens for their final response.
The longest used 41,746. If a response ends with `length`, compare its output
usage with the configured limit and check the remaining model context.
`token_budget` controls conversation compaction and `max_total_tokens` caps
cumulative usage across a shard's turns.

For [USD budgets](configuration.md#usd-budgets), `task.max_cost_usd` and
`task.sharding.max_total_cost_usd` both apply across workers. A shard whose
prompt is too expensive can be bisected while it has credit. Its children
share the original `per_shard.max_cost_usd` allowance. Exhausted shards
skip further paid requests. See [the example](../../examples/usd-budget.yaml).

Use `clausura run --dry-run` to see the planned shard count for your PR
before spending tokens. `--dry-run` also warns when a *non-sharded* task
configures `token_budget >= 1M` or `max_iterations >= 40` — the shape that
lets an agent burn budget reading instead of reviewing.

## Shard manifest

Each shard's initial message starts with a manifest the agent (and you, in
the archives) can read at a glance:

```text
SHARD: 2 file(s), 30412 diff bytes total
FILE: packages/server/src/services/data-manager.ts
CHANGED_LINES: 461-520
DIFF_BYTES: 18420
RISK_TAGS: filesystem, sql
CANDIDATE HOTSPOTS (deterministic pre-scan of added lines — start here):
- services/data-manager.ts:472 [filesystem] fs.writeFile(path, data)
- services/data-manager.ts:498 [sql] const q = "SELECT * FROM items WHERE ...
```

## Exit semantics: findings vs. infrastructure

The sharded run keeps security findings and audit-infrastructure failures
separate:

| Outcome | Exit | Summary JSON |
|---|---|---|
| Gate violation with every shard complete | 1 | `status: complete` |
| All shards complete, no violation | 0 | `status: complete` |
| Gate violation with an incomplete shard (`bisect`/`pass`) | 1 | `status: incomplete`, `reason: shard_incomplete` |
| Some shard never completed, no gate violation | 2 | `status: incomplete`, `reason: shard_incomplete` |
| Any incomplete shard under `on_shard_incomplete: fail` | 2 | `status: incomplete`, `reason: shard_incomplete` |

When a USD budget stops a review, the summary gives the more specific
`cost_cap` or `cost_unknown` reason. The same exit rules apply.

A gate violation never hides incomplete status. Strict `fail` also takes
precedence over the gate's exit code, and all outcomes write SARIF and the
summary.

A sharded run always writes a summary JSON next to the SARIF output
(`<output>.summary.json`, or `--summary <path>`) with per-shard statuses:

```json
{
  "task_id": "task-security-audit",
  "status": "incomplete",
  "reason": "shard_incomplete",
  "findings_count": 4,
  "exit_code": 2,
  "shards": [
    { "shard": 1, "files": ["src/a.ts", "src/b.ts"], "status": "complete",
      "findings": 3, "tokens": 41200, "attempts": 1 },
    { "shard": 2, "files": ["src/big.ts"], "status": "incomplete",
      "reason": "context_limit", "findings": 1, "tokens": 298000, "attempts": 4 }
  ]
}
```

Typical CI policy:

- `exit_code == 1` → block the PR (real findings, gate decided)
- `exit_code == 2` with `status == incomplete` → audit did not finish; mark
  the check as "audit incomplete" (infrastructure), re-run or investigate
  the failing shard listed in the summary
- `exit_code == 0` → pass

### `on_shard_incomplete` policies

- `bisect` (default) — split the failing shard and retry the halves, up to
  `max_splits`; shards that still fail are recorded as incomplete.
- `fail` — the first incomplete shard fails the whole run immediately with
  exit 2. The summary marks interrupted workers as `cancelled` and queued
  shards as `skipped`, with reason `peer_incomplete`.
- `pass` — keep the shard's partial findings and continue; the run is still
  marked incomplete (exit 2 when no gate fails).

## Resuming sharded runs and MCP tools

The summary counts usage from every acknowledged review response, including
turns before a failure, cancellation or split. The overall total also includes
contract extraction and the saved usage of completed shards reused on resume.
A request interrupted before the provider returns usage has no reported count.

- **Shard checkpoints (`--resume`)** — Each completed shard appends its record,
  findings, and token usage to
  `.clausura/archives/shard-checkpoint-<task_id>.jsonl`. Re-running with
  `--resume` skips already-completed shards and reuses their saved findings
  without re-billing them. Fresh runs clear stale checkpoints; exit-0 runs
  clean up the checkpoint file unless archives are preserved.
- **Persistent MCP tools** — Configured `mcp_servers` are started once per
  sharded run in the workspace directory and shared across all shards (no
  per-call cold restarts).

## Limitations

- The pre-scan and 1-hop blast-radius discovery are regex/`git grep`-based by
  design. Pair with MCP `preflight` checks (Semgrep, CodeQL, LSP) when deep
  cross-module type or taint analysis is needed.
- Each shard attempt starts with a fresh findings ledger; previous ledgers
  are retained for audit.
