#!/usr/bin/env bash
# Example local Git hook using `clausura check`.
#
# Install as a pre-commit hook (reviews staged index changes only):
#   cp examples/local-pre-commit-hook.sh .git/hooks/pre-commit
#   chmod +x .git/hooks/pre-commit
#
# Or use `clausura check --base origin/main` in `.git/hooks/pre-push` to review
# all committed branch changes before pushing to remote.
#
# Behavior:
# - Fast-passes with zero LLM calls when nothing is staged (`git diff --cached` is empty)
# - Does not write `clausura-output.sarif` into your working tree
# - Prints colored findings and `- / +` suggested-fix diff previews to the terminal
# - Exits non-zero on gating violations (blocking the commit unless `--no-verify` is passed)

set -euo pipefail

if [[ -z "${CLAUSURA_API_KEY:-}" ]]; then
  echo "Skipping Clausura pre-commit check (CLAUSURA_API_KEY is not set)." >&2
  exit 0
fi

exec clausura check --staged
