#!/usr/bin/env bash
# Capture the verdict without failing this step, so report upload runs first.
set -euo pipefail

report_dir="$(mktemp -d "$RUNNER_TEMP/clausura-report.XXXXXX")"
printf 'report-dir=%s\n' "$report_dir" >> "$GITHUB_OUTPUT"
args=(run --config "$INPUT_CONFIG" --output "$report_dir/output.sarif" --summary "$report_dir/summary.json" --markdown "$report_dir/summary.md")
if [[ -n "${INPUT_BASE:-}" ]]; then args+=(--base "$INPUT_BASE"); fi
if [[ -n "${INPUT_BASELINE:-}" ]]; then args+=(--baseline "$INPUT_BASELINE"); fi
if [[ -n "${INPUT_SHARD_CACHE_DIR:-}" ]]; then args+=(--shard-cache-dir "$INPUT_SHARD_CACHE_DIR"); fi
if [[ "${INPUT_POST_PR_COMMENT:-false}" == "true" ]]; then
  args+=(--publish-review --review-event "${INPUT_REVIEW_EVENT:-comment}")
  if [[ -n "${INPUT_GITHUB_TOKEN:-}" ]]; then
    export GITHUB_TOKEN="$INPUT_GITHUB_TOKEN"
  fi
fi
# Omitted Action inputs must not mask the caller's YAML or environment values.
if [[ -n "${INPUT_API_KEY:-}" ]]; then export CLAUSURA_API_KEY="$INPUT_API_KEY"; fi
if [[ -n "${INPUT_MODEL:-}" ]]; then export CLAUSURA_MODEL="$INPUT_MODEL"; fi
if [[ -n "${INPUT_VENDOR:-}" ]]; then export CLAUSURA_VENDOR="$INPUT_VENDOR"; fi
if [[ -n "${INPUT_TOKEN_BUDGET:-}" ]]; then export CLAUSURA_TOKEN_BUDGET="$INPUT_TOKEN_BUDGET"; fi
if [[ -n "${INPUT_TIMEOUT:-}" ]]; then export CLAUSURA_TIMEOUT="$INPUT_TIMEOUT"; fi
if [[ -n "${INPUT_MAX_ITERATIONS:-}" ]]; then export CLAUSURA_MAX_ITERATIONS="$INPUT_MAX_ITERATIONS"; fi

set +e
clausura "${args[@]}" 2>&1 | tee "$report_dir/run.log"
review_exit=${PIPESTATUS[0]}
set -e
printf '%s\n' "$review_exit" > "$report_dir/exit-code.txt"
printf 'exit-code=%s\n' "$review_exit" >> "$GITHUB_OUTPUT"
if [[ -f "$report_dir/output.sarif" ]]; then
  printf 'sarif-exists=true\n' >> "$GITHUB_OUTPUT"
fi

case "$review_exit" in
  0) verdict='Passed' ;;
  1) verdict='Gate violated' ;;
  2) verdict='Review incomplete or runtime error' ;;
  3) verdict='Invalid configuration' ;;
  *) verdict='Execution failed' ;;
esac

if [[ -s "$report_dir/summary.md" ]]; then
  cat "$report_dir/summary.md" >> "$GITHUB_STEP_SUMMARY"
else
  {
    printf '### Clausura review\n\n'
    printf '**%s** (exit code %s).\n\n' "$verdict" "$review_exit"
    printf 'Reports are available in the workflow artifacts when upload is enabled. '
    printf 'The JSON summary contains findings count, token usage and completion status. '
    printf 'Setup/configuration errors may only produce an execution log and exit code.\n'
  } >> "$GITHUB_STEP_SUMMARY"
fi
