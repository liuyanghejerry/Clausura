# Configuration Reference

Clausura is configured via `.clausura.yaml` (or `.clausura.yml`) in your project root, with CLI flags and environment variables providing overrides.

## Loading Priority

Configuration is loaded in three layers, with later layers overriding earlier ones:

```
YAML file  <  CLI flags  <  Environment variables
```

For example, `task.model` from the YAML file is overridden by `--model` on the CLI, which is in turn overridden by `CLAUSURA_MODEL` in the environment.

Empty `CLAUSURA_MODEL`, `CLAUSURA_VENDOR`, and `CLAUSURA_API_KEY` values do not overwrite lower-priority configuration. For API keys, a nonempty `vendor.api_key_env` value takes precedence over `CLAUSURA_API_KEY`, then `--api-key`.

## Complete Schema

```yaml
version: "1"                         # Required. Schema version (currently "1").

task:
  # ── Identity ──────────────────────────────────────
  name: my-task                      # Required. Task name, used in logs and SARIF.

  # ── LLM Provider ──────────────────────────────────
  model: gpt-5.4-mini                      # Required (or set CLAUSURA_MODEL).
  vendor: openai                     # Shorthand: openai, anthropic, google/gemini, deepseek, openrouter, groq, ollama.
  # Or full config:
  vendor:
    type: openai_compatible          # openai_compatible | anthropic_compatible | custom
    base_url: "https://api.deepseek.com/v1"  # Optional. Override API endpoint.
    auth_header: "X-API-Key"         # Optional. Custom auth header (default: Authorization).
    api_key_env: "MY_SECRET_KEY"     # Optional. Env var for API key (default: CLAUSURA_API_KEY).

  # ── Prompt ────────────────────────────────────────
  prompt_template: |                 # The agent's system prompt. Can use {{template_vars}}.
    Review the diff for security issues.
  skill_prompts: []                  # Optional. Reuse community skill files (local paths
                                     # or named references).

  # ── Limits ────────────────────────────────────────
  token_budget: 32000                # Context-window budget. Drives message truncation.
  max_total_tokens: 200000           # Optional. Cumulative token cap across all LLM calls.
                                     # Unset = no cap. When reached, run stops (incomplete).
  max_output_tokens: 16384           # Optional. Per-response output token cap (Anthropic
                                     # defaults to 16384; unset uses provider default for others).
  temperature: 0.0                   # Optional. Sampling temperature in 0.0..=2.0.
  prompt_caching: true               # Enable Anthropic prompt caching on system + tools.
  auto_compact: false                # Optional. Summarize dropped context with an LLM call
                                     # instead of a bare truncation hint.
  max_compactions: 3                 # Per-run cap on auto-compact calls. 0 disables.
  findings_ledger: true              # Persist interim and `report_finding` findings to a disk
                                     # ledger and merge them back before the final answer.
  timeout_secs: 300                  # Max wall-clock time for the entire run.
  max_iterations: 10                 # Max agent loop iterations (tool calls + LLM turns).
  shell_timeout_secs: 120            # Per-command timeout for shell_exec.

  # ── Shell Sandbox ─────────────────────────────────
  tool_allowlist:                    # Optional. Allowed shell_exec commands as argv prefixes.
    - git status                     # "git status" allows that subcommand tree only.
    - cargo test                     # Bare name (e.g. "git") allows all subcommands.
  shell_env_passthrough: []          # Optional. Extra env vars forwarded to shell_exec.

  # ── Safety ────────────────────────────────────────
  ambiguity_policy: fail_closed      # "fail_closed" or "proceed_with_caution".
  on_incomplete: fail                # "fail" (exit 2) or "pass" (continue with partial results).

  # ── Sharding (large PRs) ──────────────────────────
  # Setting `base` enables the sharded audit path: per-file diffs grouped
  # into bounded shards, one bounded agent run per shard, bisect-and-retry
  # on incomplete shards, aggregated gating. See docs/guide/sharding.md.
  sharding:
    base: origin/main                # Required. Diff base (resolved via merge-base).
    paths: []                        # Optional path filters.
    max_diff_bytes: 131072           # Per-shard diff byte budget (default 128 KiB).
    max_files_per_shard: 8           # File-count cap per shard.
    max_splits: 3                    # Bisect depth on incomplete retries.
    context_lines: 20                # --unified context per hunk in per-file diffs.
    concurrency: 1                   # Max shards executed concurrently (default 1 = serial).
    on_shard_incomplete: bisect      # bisect | fail | pass.
    per_shard:                       # Budget overrides for each shard run.
      token_budget: 300000
      max_total_tokens: 300000
      max_iterations: 12
      timeout_secs: 300
    risk_patterns: {}                # Optional extra pre-scan patterns (tag: regex).

  # ── Gating Rules ──────────────────────────────────
  gating:                            # Optional. Evaluated in declaration order.
    - rule: sql-injection            # Exact rule ID or `*` wildcard (e.g. `lsp-*`, `*`).
      description: "No SQL injection"
      min_severity: error            # hint | info | warning | error
      max_findings: 0                # Maximum allowed findings at this severity or above.
      action: fail                   # fail | warn | ignore
      paths: []                      # Optional include globs (e.g. ["src/**"]).
      exclude_paths: []              # Optional exclude globs (e.g. ["tests/**"]).
    - rule: hardcoded-secret
      description: "No hardcoded credentials"
      min_severity: error
      max_findings: 0
      action: fail
    - rule: missing-validation
      description: "Warning on excessive missing validation"
      min_severity: warning
      max_findings: 5
      action: warn

  # ── Findings Verification (optional) ──────────────
  # Fail-open pre-gating filter: TypeSafe Jev (`provider: jev`) or LLM-as-a-Judge
  # (`provider: llm`) scores each finding and drops those below `threshold`.
  # See docs/guide/findings-verification.md.
  verify:
    enabled: false                   # Master switch (or CLAUSURA_VERIFY=1).
    provider: jev                    # `jev` or `llm`.
    threshold: 0.5                   # Keep-threshold on P(finding is genuine).
    model: jev-latest                # Decision/judge model id.
    context_lines: 15                # Surrounding source lines sent to `provider: llm`.
    base_url: "https://api.typesafe.ai"  # `/v1/systemone` is appended for `jev`.
    api_key_env: TYPESAFE_API_KEY    # Env var holding the decision API key.
    timeout_secs: 30                 # Per-request timeout.
    max_findings: 100                # Cost guard; excess findings pass unverified.
```

## Field Reference

### `task.name`

**Required.** A human-readable name for this task. Appears in log output and the SARIF report.

```yaml
task:
  name: security-review
```

### `task.model`

**Required** (or set `CLAUSURA_MODEL`). The LLM model identifier.

```yaml
task:
  model: gpt-5.4-mini
```

### `task.vendor`

**Required** (or set `CLAUSURA_VENDOR`). Specifies which LLM provider to use.

Short form:

```yaml
vendor: openai      # Maps to built-in preset
vendor: anthropic   # (or `claude`)
vendor: gemini      # (or `google`)
vendor: deepseek
vendor: openrouter
vendor: groq
vendor: ollama
```

Full form:

```yaml
vendor:
  type: custom
  base_url: "https://llm.internal/v1"
  auth_header: "X-API-Key"
  api_key_env: "INTERNAL_LLM_KEY"
```

→ [Complete LLM provider guide](llm-providers.md)

### `task.prompt_template`

The system prompt sent to the LLM. This is where you define **what** the agent should look for.

```yaml
task:
  prompt_template: |
    Review the git diff for the following security issues:

    1. SQL injection — any string concatenation in SQL queries
       rule_id: "sql-injection", severity: "error"
    2. Hardcoded credentials — API keys, passwords, tokens in source
       rule_id: "hardcoded-secret", severity: "error"
    3. Missing input validation — API endpoints without type/range checks
       rule_id: "missing-validation", severity: "warning"

    Output your findings as a JSON array of objects with rule_id, severity, message, and evidence fields.
```

**Template variables.** Clausura injects CI context as template variables:

| Variable | Value |
|----------|-------|
| `{{task_name}}` | The task name |
| `{{repo}}` | Repository name (from CI detection) |
| `{{branch}}` | Current branch |
| `{{commit_sha}}` | Current commit SHA |
| `{{pr_number}}` | Pull request number |
| `{{ci_platform}}` | Detected CI platform (github_actions, gitlab_ci, etc.) |

### `task.skill_prompts`

References to reusable skill files. Only a catalog (name + description) is inlined into the system prompt; full bodies are loaded on demand by the `read_skill` tool (progressive disclosure).

```yaml
task:
  skill_prompts:
    - ./skills/security-review.md      # Local file (relative or absolute)
    - team/vue-best-practices          # Named reference (looked up in .clausura/skills/ and ~/.clausura/skills/)
    - community/i18n-check
  prompt_template: |                   # Your additions go after the skill catalog
    Also check: no console.log in production code.
```

→ [Skills guide](skills.md)

### `task.token_budget`

**Default: 32000.** The context-window budget. Clausura monotonically calibrates its token estimator (`>= 1.0`) whenever the provider's reported `usage.input_tokens` exceeds the uncalibrated heuristic estimate, so dense code or JSON prompts do not silently under-count (cached-token splits never reduce the multiplier below `1.0`). When the conversation approaches `token_budget`, older non-skill tool outputs are pruned in place first (keeping provenance-verified `read_skill` instructions intact), oversized single-turn tool batches are proportionally trimmed with head/tail previews and spill locators, and only when needed are older messages archived to `.clausura/archives/` with a bounded-read hint.

This is separate from `max_total_tokens`:

- `token_budget` — how large the **active conversation** can be
- `max_total_tokens` — total **billed tokens** across all LLM calls in the run

### `task.max_total_tokens`

**Default: None (no cap).** Hard limit on cumulative billed tokens. When total usage across all LLM calls reaches this value, the agent loop stops and the run is marked incomplete. Use this for cost control — it has no effect on context truncation.

```yaml
task:
  token_budget: 32000        # context window budget
  max_total_tokens: 200000   # stop after 200,000 billed tokens
```

### USD budgets

For a supported endpoint and model, add one field to your existing task.

```yaml
version: "1"
task:
  name: budgeted-review
  vendor: openai
  model: gpt-5.4-mini
  max_cost_usd: 0.50
```

To try it on an existing configuration without changing YAML, set
`CLAUSURA_MAX_COST_USD=0.50`. It overrides `task.max_cost_usd`.
Check the resolved model IDs and rates offline with `clausura run --dry-run`.
For an example using a separate configuration file, run the following commands
from the repository root.

```bash
clausura pricing
clausura pricing --vendor openai
clausura pricing --vendor gemini
clausura run --config examples/usd-budget.yaml --dry-run
clausura run --config examples/gemini-verified-review.yaml --dry-run
```

#### How rates are selected

1. An exact model ID in `task.pricing` takes precedence across providers.
   This flat rate applies to every input token, including cached input and
   writes. It also overrides OpenRouter routing limits and cost accounting.
   Use conservative rates if your deployment has several price tiers.
2. Otherwise Clausura matches the effective API endpoint and full model ID
   against its [Models.dev](https://github.com/anomalyco/models.dev) snapshot.
   No price service is contacted during builds or reviews. Each distinct
   review, contract summary and LLM verification model needs a match.
3. If any price is missing, validation fails before the first request. A
   custom URL or a gateway alias needs an explicit price even if its model
   shares a name with a public model. An uncapped task needs no price table.

For example, to override the price of an internal endpoint, supply both
USD rates per million tokens. These example rates are illustrative.

```yaml
task:
  name: internal-review
  vendor:
    type: openai_compatible
    base_url: https://gateway.example.com/v1
  model: team/review
  max_cost_usd: 0.50
  pricing:
    team/review:
      input_per_million: 1.00
      output_per_million: 4.00
```

Use positive, finite values. USD limits have 12 decimal places of precision
and per-million rates have six. Finer limits round down and finer rates
round up. Invalid environment overrides fail validation.

#### What the budget covers

- `task.max_cost_usd` covers the whole invocation, including compaction,
  JSON correction and LLM verification. Every invocation, including
  `--resume`, starts a new budget. Reused results are free. New model calls
  still count. External tools, MCP servers and the Jev API are outside it.
- `task.sharding.max_total_cost_usd` adds a second ceiling. The lower run
  limit wins. The LLM verifier runs after shard aggregation, so use a run
  limit to bound that step.
- `task.sharding.per_shard.max_cost_usd` covers one original shard, its
  contract summary, retries and split children. `mode: auto` treats a small
  review as one shard. `mode: off` ignores both sharding limits.

#### How calls are priced

The bundled rates assume standard global text inference. Special contracts,
regional premiums and nonstandard service tiers may change your bill.
Clausura selects the context tier from each request's reported input,
including cached tokens. It uses separate read and write rates when those
counters and prices are available. For example, at $0.75 per million input
tokens and $4.50 per million output tokens, 100,000 uncached input tokens
and 10,000 output tokens cost $0.12. A $0.50 task would have $0.38 left.

[DeepSeek](https://api-docs.deepseek.com/quick_start/pricing/) peak rates
use the dispatch time in UTC and the published Chinese holiday schedules
for [2026](https://www.beijing.gov.cn/fwcj/calendar/shts/690abd58091e1a7398401381.html)
and [2027](https://gaj.wuhan.gov.cn/jmzx/gwyxx/202611/t20261106_2875651.html).
Outside these years weekday peaks may overestimate costs on holidays.

For OpenRouter, include the full ID such as `openai/gpt-5.4-mini`. The
snapshot sets [maximum endpoint rates](https://openrouter.ai/docs/guides/routing/provider-selection#max-price)
and disallows fixed request fees. Routing can fail if no endpoint fits.
Clausura charges the [reported `usage.cost`](https://openrouter.ai/docs/cookbook/administration/usage-accounting)
on ordinary credit-funded requests. A missing or invalid charge or a BYOK
response yields `cost_unknown`. Configure an explicit rate before using
BYOK because the upstream provider may bill you separately.

Before sending a request, Clausura reserves credit for a conservative input
estimate based on serialized bytes, tool definitions and message overhead.
It limits the response to what fits, up to `max_output_tokens` (default
16,384 with a USD budget). Workers share reservations. Each reply releases
unused credit and is charged using the reported input and output tokens.
A clean final reply may use the exact balance. A request may be declined
with money left if its estimated input would consume the balance.

`--summary` records `cost_usd` for reported usage in this invocation. Hidden
tokens, provider pricing rules and in-flight calls can make the actual bill
exceed the estimate. Use a provider-side spending limit for a hard ceiling.
An unaffordable request or an overrun gives `cost_cap`. Missing usage or a
lost response gives `cost_unknown` and stops new model calls. In that case
`cost_usd` only covers calls with known usage. The usual incomplete-run
policy applies.

### `task.max_output_tokens`

**Default: unset (16384 for Anthropic; provider default for others).** Per-response output token cap forwarded as `max_tokens` or, for budgeted OpenAI requests, `max_completion_tokens`. Useful for large multi-finding JSON responses where lower defaults risk truncation (`FinishReason::Length`).

Env override: `CLAUSURA_MAX_OUTPUT_TOKENS`.

### `task.temperature`

**Default: unset (provider default).** Optional sampling temperature in `0.0..=2.0`. Set to `0.0` for more deterministic CI reviews.

Env override: `CLAUSURA_TEMPERATURE`.

### `task.prompt_caching`

**Default: true.** Enables Anthropic prompt caching (`cache_control: {"type": "ephemeral"}`) on the system prompt and the final tool definition so multi-turn agent loops reuse cached prefixes. Ignored by non-Anthropic providers.

Env override: `CLAUSURA_PROMPT_CACHING=false`.

### `task.auto_compact`

**Default: false.** When the conversation exceeds `token_budget`, Clausura truncates older messages and injects a bare "context trimmed" hint. With `auto_compact: true`, the dropped messages are instead **summarized with one extra LLM call** and the summary is injected at the truncation boundary — the agent keeps remembering earlier findings, files examined, and decisions across truncation instead of relying on the `read_file`-the-archive hint.

Auto-compact never changes the run's pass/fail semantics:

- The summary call is billed and counts toward `max_total_tokens`, but is **skipped** when the remaining quota is too small to afford it (bare hint is used instead).
- If the summary call fails or times out, Clausura falls back to the bare hint silently.
- Summaries are sized to the headroom the retained context leaves under the truncation threshold (capped at 10% of `token_budget`); oversized output is trimmed to fit. A compacted context always stays within budget, so a successful compaction can never push the run into "incomplete".
- `max_compactions` (default 3) bounds summary calls per run; set it to `0` to disable compaction even with `auto_compact: true`.

```yaml
task:
  auto_compact: true       # summarize dropped context (adds one LLM call per compaction)
  max_compactions: 3       # at most 3 summary calls per run
```

Env override: `CLAUSURA_AUTO_COMPACT=true`, `CLAUSURA_MAX_COMPACTIONS=5`.

### `task.findings_ledger`

**Default: true.** Whenever the agent emits findings in a response, Clausura appends them to `{workspace}/.clausura/archives/findings-ledger-{task_id}.jsonl` (one JSON object per line). When the run finishes, the final findings are merged with the ledger:

- The final response wins on conflicts (same `rule_id` + location + message).
- Findings from iterations that were truncated out of context are appended back — so context truncation/compaction can never silently drop an already-discovered finding.
- The merge is deterministic (plain deduplication, no LLM call) and zero-cost.

This is the **lossless complement to auto-compact**: compaction preserves continuity (summary in context), the ledger preserves completeness (findings on disk). It also applies when `auto_compact` is off — bare truncation drops just as much.

```yaml
task:
  findings_ledger: true   # default; set false to disable
```

Env override: `CLAUSURA_FINDINGS_LEDGER=false`.

Fresh runs archive an existing ledger as `previous-findings-{task_id}-{uuid}.jsonl` and start empty. `--resume` retains the active ledger; old archived ledgers remain available for audit but are never merged into a new run. Shard attempts likewise start with a fresh ledger.

### `task.timeout_secs`

**Default: 300.** Maximum wall-clock time for the entire run, including MCP startup/preflight, model retries and backoff, compaction, tool calls, shard retries, and findings verification. Per-shard timeouts may be shorter, but cannot extend the overall deadline. If exceeded, the run terminates with exit code 2 and incomplete reports.

```yaml
task:
  timeout_secs: 120   # Fail after 2 minutes
```

### `task.max_iterations`

**Default: 10.** Maximum number of agent loop iterations. Each iteration is one LLM call + tool execution round. After this many turns, the loop stops. If the agent hasn't produced a clean `Stop` response, the run is marked incomplete.

Typical runs complete in 1–3 iterations. Setting this too high risks long-running loops; too low risks incomplete reviews.

### `task.shell_timeout_secs`

**Default: 120.** Per-command timeout for `shell_exec`. Each individual command is killed after this duration.

### `task.tool_allowlist`

**Default: `[]` (empty = shell_exec disabled).** Commands the agent is allowed to execute via `shell_exec`. Each entry is an argv prefix:

```yaml
task:
  tool_allowlist:
    - git status      # Allows: ["git", "status"], ["git", "status", "--short"]
                      # Denies: ["git", "log"], ["git", "push"]
    - cargo test      # Allows: ["cargo", "test"], ["cargo", "test", "--lib"]
                      # Denies: ["cargo", "build"]
    - git             # Allows: ALL git subcommands (bare name = length-1 prefix)
```

Matching rules:
- Tokens are compared literally. `"git status"` matches `["git", "status"]`.
- The first token also matches by basename: `["/usr/bin/git", "status"]` matches a `"git status"` rule.
- Known-dangerous flags (`git -c`, `tar --checkpoint-action`, etc.) are rejected regardless of the allowlist.

→ See the [allowlist hardening research](../allowlist-hardening.md) for the full threat model.

### `task.shell_env_passthrough`

**Default: `[]`.** Extra environment variables forwarded to `shell_exec` commands. By default, commands run with a minimal environment (only `PATH`, `HOME`, `TERM`, `LANG`, `TMPDIR`, `CI`). Secret-shaped names (`*_KEY`, `*_TOKEN`, `*_SECRET`, `*_PASSWORD`) are refused even if listed.

```yaml
task:
  shell_env_passthrough:
    - HTTP_PROXY       # OK: forwarded
    - NODE_ENV         # OK: forwarded
    # - AWS_SECRET_KEY # REJECTED: secret-shaped name
```

### `task.ambiguity_policy`

**Default: `fail_closed`.** Controls behavior when the agent's output is ambiguous or malformed.

| Value | Behavior |
|-------|----------|
| `fail_closed` | Fail on ambiguity. Invalid JSON findings → error. Schema mismatch → error. |
| `proceed_with_caution` | Try best-effort extraction. Log a warning but continue. |

`fail_closed` is the safe default for CI — an unparseable answer should block the pipeline, not pass silently.

### `task.on_incomplete`

**Default: `fail`.** Controls what happens when the agent loop ends without a clean `Stop` (context exhausted, iteration limit reached, or `max_total_tokens` hit):

| Value | Behavior |
|-------|----------|
| `fail` | Exit code 2 (error). An incomplete review with zero findings must not pass gates. |
| `pass` | Evaluate what we have. Warning is logged. SARIF output is annotated with `incomplete: true`. |

The incomplete reason is always reported machine-readably: SARIF
`invocations[0].properties.incompleteReason` (e.g. `context_limit`,
`iteration_limit`, `token_cap`, `cost_cap`, `cost_unknown`, `timeout`, `malformed_json`) and, with
`--summary <path>`, a standalone summary JSON. A final answer that never
becomes parseable JSON no longer discards the run: ledger-persisted findings
are kept and the run is reported `incomplete_reason=malformed_json`.

### `task.sharding`

**Default: absent (single-task path).** Setting `base` enables the sharded
audit path for large PRs. Each shard runs in its own bounded agent loop with
the `per_shard` budget overrides; incomplete shards are bisected and retried
(`on_shard_incomplete: bisect`), and the aggregated findings go through the
normal gating rules.

| Field | Default | Description |
|-------|---------|-------------|
| `base` | (required) | Git ref to diff against (resolved via merge-base). |
| `paths` | `[]` | Optional path filters passed to `git diff --`. |
| `max_diff_bytes` | `131072` | Per-shard diff byte budget. |
| `max_files_per_shard` | `8` | File-count cap per shard. |
| `max_splits` | `3` | Bisect depth for incomplete shards. |
| `context_lines` | `20` | `--unified` context per hunk (max 100). |
| `concurrency` | `1` | Max shards executed concurrently (`CLAUSURA_SHARD_CONCURRENCY` overrides). |
| `on_shard_incomplete` | `bisect` | `bisect`, `fail`, or `pass`. |
| `max_total_cost_usd` | unset | Additional USD ceiling for all shards and LLM verification. |
| `per_shard` | (all unset) | Per-shard `token_budget`, `max_total_tokens`, `max_cost_usd`, `max_iterations` and `timeout_secs`. |
| `risk_patterns` | `{}` | Extra deterministic pre-scan patterns (tag → regex on added lines). |

Sharded runs always write SARIF and a summary JSON (`<output>.summary.json`,
or `--summary`) listing per-shard statuses. A shard that never completes marks
the run `status: incomplete` with `reason: shard_incomplete`, `cost_cap` or
`cost_unknown`, even when partial findings also violate a gate. Under `on_shard_incomplete: fail`, exit 2 takes
precedence over a gate violation.

→ [Sharded audits deep dive](sharding.md)

### `task.gating`

An array of gating rules, evaluated in order. Each rule:

| Field | Type | Description |
|-------|------|-------------|
| `rule` | string | Rule ID or `*` wildcard pattern (e.g. `sql-injection`, `lsp-*`, `*`). Matches `finding.rule_id`. |
| `description` | string | Human-readable description. |
| `min_severity` | string | Severity threshold: `hint`, `info`, `warning`, `error`. |
| `max_findings` | number | Maximum allowed findings at or above this severity. |
| `action` | string | What to do when exceeded: `fail` (exit 1), `warn` (log only), `ignore` (skip). |
| `paths` | string[] | Optional include path globs (e.g. `["src/**"]`). Empty matches all files. |
| `exclude_paths` | string[] | Optional exclude path globs (e.g. `["tests/**", "**/*_test.rs"]`). |

**Inline suppression & baselines:**
- Add `clausura-ignore: <rule_id[,rule_id]|*> -- <reason>` as a trailing comment on the flagged line or as a standalone comment on the line immediately above it to suppress specific findings.
- Use `clausura run --write-baseline .clausura-baseline.json` to snapshot accepted legacy findings, then pass `--baseline .clausura-baseline.json` in CI to gate only newly introduced findings.

→ [Gating rules deep dive](gating.md)

### `task.verify`

**Default: disabled.** Optional fail-open filter that runs before gating:
each agent-produced finding is scored by a System One decision model (TypeSafe Jev) with a
yes/no question — *is this finding genuine and supported by its evidence?* —
and findings below `threshold` are excluded from gating, SARIF, and the
report (audited under `verification.filtered_findings` in the run summary).
Deterministic `preflight` findings bypass probabilistic verification and always
proceed to gating. Request errors keep the finding; a missing API key skips
verification with a warning.

| Field | Default | Description |
|-------|---------|-------------|
| `enabled` | `false` | Master switch. `CLAUSURA_VERIFY=1` overrides. |
| `provider` | `jev` | Backend: `jev` (TypeSafe System One) or `llm` (LLM-as-a-Judge with surrounding source code context). |
| `threshold` | `0.5` | Keep-threshold on P(genuine), clamped to [0, 1]. |
| `model` | `jev-latest` | Decision or judge model id. With `provider: llm` and no `verify.vendor`, reuses the main task provider/model. |
| `vendor` | (none) | Optional separate vendor config when `provider: llm` uses a dedicated judge model. |
| `context_lines` | `15` | Lines before and after `finding.location` sent to `provider: llm`. |
| `base_url` | `https://api.typesafe.ai` | API base URL for `jev`; `/v1/systemone` is appended. |
| `api_key_env` | `TYPESAFE_API_KEY` | Env var holding the decision API key. |
| `timeout_secs` | `30` | Per-request timeout. |
| `max_findings` | `100` | Cost guard; excess findings pass through unverified. |

→ [Findings verification deep dive](findings-verification.md)

## CLI Flags

```
clausura init [--workspace <PATH>] [--with-workflow] [--force]

clausura run [OPTIONS]

  -c, --config <PATH>       Config file path              [default: .clausura.yaml]
      --model <MODEL>       Override LLM model
      --vendor <VENDOR>     Override LLM vendor
      --api-key <KEY>       API key
      --token-budget <N>    Token budget override
      --timeout <SECS>      Timeout override
      --max-iterations <N>  Max agent loop iterations      [default: 10]
      --shell-timeout <SECS> Per-command shell_exec timeout [default: 120]
      --base <REF>          Review merge-base(REF, HEAD)..HEAD (also overrides sharding.base)
      --workspace <PATH>    Workspace root                 [default: cwd]
      --output <PATH>       SARIF output path              [default: clausura-output.sarif]
      --summary <PATH>      Write a machine-readable run summary JSON
      --markdown <PATH>     Write a developer-friendly Markdown review report
      --baseline <PATH>     Filter out legacy findings matching a saved baseline JSON
      --write-baseline <P>  Write current findings as a baseline JSON file
      --shard-cache-dir <P> Content-addressed shard cache directory across commits
      --publish-review      Publish inline PR/MR review threads and update overview comment
      --review-platform <P> Platform for --publish-review: auto (default), github, gitlab
      --review-event <POL>  GitHub PR review event: comment (default), auto, request-changes, approve
      --github-token <TOK>  Auth token override for --publish-review (prefer GITHUB_TOKEN / GITLAB_TOKEN env)
      --resume              Resume from last checkpoint
      --log-format <FMT>    Log format (json|pretty)        [default: json]
      --dry-run             Validate config and print execution plan
      --validate-config     Validate config and exit

clausura check [OPTIONS]

  -c, --config <PATH>       Config file path              [default: .clausura.yaml]
      --staged              Review staged index changes only (`git diff --cached`)
      --base <REF>          Review merge-base(REF, HEAD)..HEAD (conflicts with --staged)
      --model <MODEL>       Override LLM model
      --vendor <VENDOR>     Override LLM vendor
      --api-key <KEY>       API key
      --token-budget <N>    Token budget override
      --timeout <SECS>      Timeout override
      --max-iterations <N>  Max agent loop iterations
      --workspace <PATH>    Workspace root                 [default: cwd]
      --baseline <PATH>     Filter out legacy findings matching a saved baseline JSON
      --output <PATH>       Optional SARIF output path (omitted by default to keep worktree clean)
      --format <FMT>        Output format: text (default), markdown, json
  -v, --verbose             Show detailed agent loop progress logs

clausura publish [OPTIONS]

      --sarif <PATH>              SARIF v2.1.0 report path
      --summary <PATH>            Run summary JSON path
      --platform <PLATFORM>       Target platform: auto (default), github, gitlab
      --repo <REPO>               owner/repo (GitHub) or project ID / namespace/project (GitLab)
      --pr <NUMBER>               Pull request number or merge request IID
      --token <TOKEN>             Auth token (defaults to GITHUB_TOKEN / GH_TOKEN or GITLAB_TOKEN / GL_TOKEN)
      --api-url <URL>             Base API URL override (GitHub Enterprise / self-hosted GitLab)
      --commit <SHA>              Head commit SHA override
      --base <REF>                Base ref/SHA for local git diff fallback
      --workspace <PATH>          Workspace root [default: cwd]
      --task-name <NAME>          Task display name in the overview comment header
      --review-event <POLICY>     GitHub review event: comment (default), auto, request-changes, approve
      --max-inline-comments <N>   Maximum new inline diff comments per run [default: 30]
      --dry-run                   Preview classification and render overview Markdown without HTTP calls
```

### Snapshot management

```
clausura snapshot list [--thread <ID>] [--limit <N>]     List checkpoints
clausura snapshot show [--thread <ID>]                   Show latest checkpoint
clausura snapshot show --id <UUID> [--thread <ID>]      Show specific checkpoint
clausura snapshot delete --thread <ID>                   Delete all checkpoints for a thread
```

## Environment Variables

| Variable | Overrides | Example |
|----------|-----------|---------|
| `CLAUSURA_API_KEY` | API key (required) | `sk-...` |
| `CLAUSURA_MODEL` | `task.model` | `gpt-5.4-mini` |
| `CLAUSURA_VENDOR` | `task.vendor` | `openai` |
| `CLAUSURA_BASE_URL` | Provider base URL — points any OpenAI-compatible endpoint (e.g. `https://open.bigmodel.cn/api/paas/v4`) at any vendor shorthand | `https://api.deepseek.com/v1` |
| `CLAUSURA_AMBIGUITY_POLICY` | `task.ambiguity_policy` | `fail_closed` |
| `CLAUSURA_ON_INCOMPLETE` | `task.on_incomplete` | `fail` |
| `CLAUSURA_TOKEN_BUDGET` | `task.token_budget` | `32000` |
| `CLAUSURA_MAX_TOTAL_TOKENS` | `task.max_total_tokens` | `200000` |
| `CLAUSURA_MAX_COST_USD` | `task.max_cost_usd` | `2.50` |
| `CLAUSURA_MAX_OUTPUT_TOKENS` | `task.max_output_tokens` | `16384` |
| `CLAUSURA_TEMPERATURE` | `task.temperature` | `0.0` |
| `CLAUSURA_PROMPT_CACHING` | `task.prompt_caching` | `false` |
| `CLAUSURA_AUTO_COMPACT` | `task.auto_compact` | `true` |
| `CLAUSURA_MAX_COMPACTIONS` | `task.max_compactions` | `3` |
| `CLAUSURA_FINDINGS_LEDGER` | `task.findings_ledger` | `false` |
| `CLAUSURA_SHARD_CONCURRENCY` | `task.sharding.concurrency` | `4` |
| `CLAUSURA_TIMEOUT` | `task.timeout_secs` | `300` |
| `CLAUSURA_SHELL_TIMEOUT` | `task.shell_timeout_secs` | `120` |
| `CLAUSURA_MAX_ITERATIONS` | `task.max_iterations` | `10` |
| `CLAUSURA_VERIFY` | `task.verify.enabled` | `1` |
| `CLAUSURA_REVIEW_EVENT` | `--review-event` policy (`comment`, `auto`, `request-changes`, `approve`) | `comment` |
| `GITHUB_TOKEN` / `GH_TOKEN` | GitHub auth token for `--publish-review` / `clausura publish` | `ghs_...` |
| `GITLAB_TOKEN` / `GL_TOKEN` | GitLab auth token (`api` scope) for `--publish-review` / `clausura publish` | `glpat-...` |
| `TYPESAFE_API_KEY` | Decision-model key for findings verification (see `task.verify`) | `apikey_...` |

## Next

→ [Design your gating rules](gating.md)
→ [Filter false positives with findings verification](findings-verification.md)
→ [See common scenarios](scenarios.md)
