# LLM Providers

Clausura works with any LLM that exposes a chat completions API. Three vendor categories are supported out of the box, plus a custom option for enterprise endpoints.

## Configuration: The `vendor` Field

The `vendor` field in `.clausura.yaml` accepts two forms:

**Shorthand (string):**

```yaml
vendor: openai
```

**Full config (object):**

```yaml
vendor:
  type: openai_compatible
  base_url: "https://api.mistral.ai/v1"
  auth_header: "Authorization"
  api_key_env: "MY_CUSTOM_KEY"
```

The shorthand maps to built-in presets. The object form gives you full control.
The public Chat Completions presets include `openai`, `deepseek`, `groq`,
`openrouter`, `google` (or alias `gemini`), `mistral`, `moonshotai`, `xai` and `zai`.
Use `anthropic` (or alias `claude`) for the native Messages API.
Run `clausura pricing --vendor openrouter` or `clausura pricing --vendor gemini` to see exact priced model IDs.
Some IDs remain listed after deprecation, so check provider availability.

## Provider Presets

### 1. OpenAI

```yaml
task:
  model: gpt-5.5
  vendor: openai
```

Uses `https://api.openai.com/v1` with `Authorization: Bearer` header.

| Model | Recommended for |
|-------|-----------------|
| `gpt-5.5` | General-purpose code review |
| `gpt-5.4-mini` | Faster, cheaper, good for lint-like checks |
| `gpt-5.3-codex` | Reasoning-heavy, code-specialized analysis |

Model ids below were refreshed for November 2026; confirm against your
provider's model list, and prefix with `openai/` when routing through
OpenRouter.

Set the API key:

```bash
export CLAUSURA_API_KEY=sk-proj-...
```

### 2. Anthropic (Claude)

```yaml
task:
  model: claude-sonnet-5-5
  vendor: anthropic
```

Uses Anthropic's native [Messages API](https://docs.anthropic.com/en/api/messages) at `https://api.anthropic.com` with `x-api-key` header and `anthropic-version: 2023-06-01`.

| Model | Recommended for |
|-------|-----------------|
| `claude-sonnet-5-5` | Balanced speed and quality |
| `claude-opus-5-5` | Complex analysis, large diffs |
| `claude-haiku-5-5` | Fast, cheap, simple checks |

Native API ids use hyphens (`claude-sonnet-5-5`); the same models are
routed through OpenRouter as `anthropic/claude-sonnet-5.5`.

The shorthand `claude` is an alias for `anthropic`:

```yaml
vendor: claude  # same as vendor: anthropic
```

Set the API key:

```bash
export CLAUSURA_API_KEY=sk-ant-...
```

### 3. DeepSeek

```yaml
task:
  model: deepseek-flash
  vendor: deepseek
  max_output_tokens: 49152  # starting point for a large PR
```

The preset uses DeepSeek's official endpoint at `https://api.deepseek.com/v1`.
Flash supports a 1M-token context window and up to 384K output tokens per
response. `task.max_output_tokens` sets the limit for each response, including
reasoning tokens. Leaving it unset uses the endpoint's default, currently
64K in the default thinking mode.
[Model specifications](https://api-docs.deepseek.com/quick_start/pricing/) ·
[Chat completions API](https://api-docs.deepseek.com/api/create-chat-completion/)

Set the API key:

```bash
export CLAUSURA_API_KEY=sk-...
```

To read an existing `DEEPSEEK_API_KEY`, use the object form of the preset:

```yaml
vendor:
  type: openai_compatible
  base_url: https://api.deepseek.com/v1
  api_key_env: DEEPSEEK_API_KEY
```

### 4. Groq

```yaml
task:
  model: llama-3.3-70b-versatile
  vendor: groq
```

Uses Groq's OpenAI-compatible endpoint at `https://api.groq.com/openai/v1`. Groq is known for very fast inference.

Set the API key:

```bash
export CLAUSURA_API_KEY=gsk_...
```

### 5. Ollama (Local)

```yaml
task:
  model: llama3.2
  vendor: ollama
```

Uses your local Ollama instance at `http://localhost:11434/v1`. No API key required — set a dummy value:

```bash
export CLAUSURA_API_KEY=ollama
```

Ollama must be running locally:

```bash
ollama serve
ollama pull llama3.2
```

### 6. OpenRouter (multi-model gateway)

```yaml
task:
  model: deepseek/deepseek-v4.1-flash
  vendor: openrouter
```

Uses `https://openrouter.ai/api/v1` with `Authorization: Bearer`. One API key
reaches hundreds of models, addressed as `<provider>/<model>` — convenient
for comparing models without provisioning each vendor separately. Verified
ids (November 2026) include:

| Model id | Tier |
|----------|------|
| `anthropic/claude-sonnet-5.5` | Flagship reference |
| `openai/gpt-5.5` | Flagship |
| `openai/gpt-5.4-mini` | Mid |
| `deepseek/deepseek-v4-pro` | Mid |
| `deepseek/deepseek-v4.1-flash` | Budget |
| `anthropic/claude-haiku-5.5` | Budget |
| `qwen/qwen3.8-flash` | Budget |

To benchmark several of these on the same seeded scenarios, use the model
matrix: `clausura eval --models eval/models.yaml --variant default` (see
[`eval/`](../../eval/)).

### 7. Google Gemini (`google` / `gemini`)

```yaml
task:
  model: gemini-3.8-flash
  vendor: gemini   # alias for `vendor: google`
```

Uses Google's official OpenAI-compatible Chat Completions endpoint at
`https://generativelanguage.googleapis.com/v1beta/openai` with
`Authorization: Bearer` authentication, bundled offline Models.dev pricing
(`clausura pricing --vendor gemini`), strict `json_schema` structured outputs,
and full round-trip preservation of Gemini `extra_content.google.thought_signature`
across multi-turn tool calls.

To read an existing `GEMINI_API_KEY` environment variable directly:

```yaml
vendor:
  type: openai_compatible
  base_url: "https://generativelanguage.googleapis.com/v1beta/openai"
  api_key_env: "GEMINI_API_KEY"
```

See [`examples/gemini-verified-review.yaml`](../../examples/gemini-verified-review.yaml)
for a complete configuration combining Gemini, `max_cost_usd`, and
`verify.provider: llm`.

## Multi-Turn Reasoning & Structured JSON Output

Clausura preserves provider-native reasoning state and enforces native
structured JSON schemas automatically — no extra YAML flags required:

1. **Multi-turn reasoning fidelity**:
   - **DeepSeek (`deepseek`)**: echoes `reasoning_content` across tool-calling turns.
   - **OpenRouter (`openrouter`)**: echoes structured `reasoning_details` blocks (including encrypted Gemini/Anthropic thought signatures).
   - **Google Gemini (`google` / `gemini`)**: echoes per-tool-call `extra_content` (`google.thought_signature`) required by Gemini 2.5 / 3.x thinking models.
   - **Anthropic (`anthropic` / `claude`)**: echoes `thinking` (with `signature`) and `redacted_thinking` content blocks in assistant tool-use turns, and persists them across `--resume` SQLite MessagePack checkpoints.
2. **Native structured JSON output (`response_format`)**:
   - On final-iteration synthesis turns, corrective JSON recovery turns, and `verify.provider: llm` judge calls, OpenAI-compatible providers automatically attach strict `{"type": "json_schema"}` (OpenAI, Gemini, non-DeepSeek OpenRouter models, xAI, Mistral) or `{"type": "json_object"}` (DeepSeek models — both direct and via OpenRouter — and local Ollama).
   - If a custom proxy or upstream model rejects `response_format` with a non-overflow HTTP 400/422 validation error, Clausura transparently retries once without `response_format`.

## Custom Providers

Any endpoint that speaks the OpenAI chat completions API format can be used:

```yaml
task:
  model: my-model
  vendor:
    type: custom
    base_url: "https://llm.internal.company.com/v1"
    auth_header: "X-API-Key"
    api_key_env: "INTERNAL_LLM_KEY"
```

| Field | Default | Description |
|-------|---------|-------------|
| `type` | — | Must be `custom` |
| `base_url` | — | Your endpoint's base URL (required) |
| `auth_header` | `Authorization` | Custom auth header name |
| `api_key_env` | `CLAUSURA_API_KEY` | Env var to read the key from |

For `type: openai_compatible`, you can also override the base URL while keeping `Authorization: Bearer` auth:

```yaml
vendor:
  type: openai_compatible
  base_url: "https://api.mistral.ai/v1"
```

This is useful for Mistral, Together AI, Fireworks, vLLM, and any other OpenAI-compatible provider.

## API Key

The API key is **never** read from the YAML config file. It must come from one of:

1. `CLAUSURA_API_KEY` environment variable (default)
2. `--api-key` CLI flag
3. A custom env var specified via `api_key_env` in the vendor config

```bash
# Environment variable (recommended for CI)
export CLAUSURA_API_KEY=sk-...

# CLI flag
clausura run --api-key sk-...

# Custom env var (with vendor.api_key_env: "LLM_KEY")
export LLM_KEY=sk-...
clausura run
```

## Model Selection Tips

### For Code Review Tasks

Code review is the primary use case. Key considerations:

| Priority | Concern | Recommendation |
|----------|---------|----------------|
| Quality | False negatives (missed issues) | Use a strong model: `gpt-5.5`, `claude-sonnet-5-5` |
| Speed | CI pipeline latency | `gpt-5.4-mini` or `claude-haiku-5-5` for lint-like checks |
| Cost | API spend per PR | Smaller models + low `token_budget`; skip large diffs |

### For Classification Tasks

If your task is classification rather than reasoning (e.g., "does this file use Options API or Composition API?"), cheaper models like `gpt-5.4-mini` or `claude-haiku-5-5` work well. To choose with data instead of defaults, run the [model matrix](../../eval/) and compare recall and tokens per scenario.

### Conditional Model Selection

Clausura uses a single model per run. For different review dimensions that benefit from different models, run multiple `clausura run` commands with different configs in parallel CI jobs.

## Retry Behavior

Clausura retries failed LLM requests with exponential backoff:

- Retries on: HTTP 429 (rate limit), 5xx (server error), network errors
- No retry on: HTTP 4xx (bad request, auth failure) — these fail immediately
- Backoff: 1s, 2s, 4s with jitter
- Honors `Retry-After` response header when present
- Maximum 3 retry attempts per request

## Token Budget vs. Cumulative Token Cap

For limits in dollars, configure [USD budgets](configuration.md#usd-budgets).
Use `task.pricing` for custom endpoints or negotiated prices.

Two separate limits control token usage:

| Field | Purpose | Default |
|-------|---------|---------|
| `token_budget` | Context window limit — drives message truncation | 32,000 |
| `max_total_tokens` | Cumulative spend cap across all LLM calls in a run | None (no cap) |

`token_budget` keeps the conversation from exceeding the model's context window. Clausura monotonically calibrates its token estimator (`>= 1.0`) whenever the provider's reported `usage.input_tokens` exceeds the raw heuristic estimate (preventing dense source code and JSON payloads from under-counting, while cached-token splits never lower the multiplier), protects provenance-verified `read_skill` instructions from pass-1 tool pruning, and trims oversized single-turn tool batches proportionally before falling back to message archiving. `max_total_tokens` stops the run entirely when cumulative billed tokens reach the cap — useful for cost control.

```yaml
task:
  token_budget: 32000       # trim conversation at 32K tokens
  max_total_tokens: 200000  # stop entire run at 200K tokens billed
```

## Next

→ [Understand the full configuration](configuration.md)
