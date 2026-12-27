---
name: security-and-reliability
description: Audit changes for SQL injection, hardcoded secrets, XSS, and panicking unwraps
---

# Security & Reliability Review

Start by inspecting the changes with `git_diff` (`{"base": "HEAD~1"}`) and read full source files when needed to verify data flow before reporting any finding.

## Rules

- `sql-injection` (`error`): SQL queries constructed by interpolating untrusted user strings instead of bind parameters or closed compile-time whitelists.
- `hardcoded-secret` (`error`): Real credentials, tokens, or private keys embedded in production code (do NOT flag obvious `EXAMPLE`/`PLACEHOLDER` constants that are explicitly rejected at runtime).
- `xss` (`error`): User-controlled text interpolated into HTML/DOM output without proper HTML entity escaping.
- `panic-unwrap` (`warning`): `.unwrap()` or `.expect()` in production code paths that can panic on runtime input.

Report ONLY verified, real defects. When all patterns are properly parameterized, escaped, and error-handled, return `{"findings": []}`.
