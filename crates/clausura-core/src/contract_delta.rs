//! Pass-1 objective contract-delta extraction for multi-shard reviews.
//!
//! When a PR is split across 2+ shards, each reviewer shard needs to know what
//! *other* shards changed (e.g., a renamed parameter, a removed tenant check,
//! a new nullable return type) without reading the entire diff. This module
//! runs a fast, single-turn, no-tool LLM extraction pass over production shards
//! to produce a strictly factual JSON list of contract deltas.
//!
//! Key safety properties:
//! - Strictly objective: the prompt forbids safety/security verdicts ("safe",
//!   "sanitized", "no bug") so Pass-1 can never poison Pass-2 with false
//!   reassurance.
//! - Fail-open: any timeout, provider error, or malformed JSON degrades
//!   gracefully to an empty delta list for that shard without failing CI.

use crate::provider::Provider;
use crate::shard::{is_test_or_doc_path, Shard};
use crate::types::{Message, Role, Usage};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tracing::{debug, warn};

/// One objective contract change extracted from a shard diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContractDelta {
    pub file: String,
    pub symbol: String,
    #[serde(default)]
    pub signature_change: Option<String>,
    pub behavior_change: String,
}

const PASS1_SYSTEM_PROMPT: &str = "\
You are a factual code-change indexer. Given a unified diff from one shard of a pull request, \
extract ONLY objective cross-file contract deltas (exported/shared function signatures, \
parameters, return types, error/nullability changes, removed or added auth/validation/tenant \
checks, schema/route changes, or state mutations).\n\
STRICT RULES:\n\
1. Output ONLY a JSON array of objects with fields: \
{\"file\": string, \"symbol\": string, \"signature_change\": string|null, \"behavior_change\": string}.\n\
2. NEVER make safety, security, or correctness judgments (never write 'safe', 'sanitized', \
'properly validated', 'secure', or 'no issue'). State only observable code facts.\n\
3. Keep each behavior_change under 160 characters. Output at most 15 items. \
If no cross-file contract changed, output [].\n\
4. Do not wrap in prose; return valid JSON only.";

/// Extract objective contract deltas across all production shards when
/// `shards.len() >= 2`. Returns `(deltas, aggregated_usage)`.
pub async fn extract_contract_deltas(
    provider: Arc<dyn Provider>,
    shards: &[Shard],
    max_concurrency: usize,
    timeout_secs: u64,
) -> (Vec<ContractDelta>, Usage) {
    extract_with_budget(provider, shards, max_concurrency, timeout_secs, None).await
}

pub(crate) async fn extract_with_budget(
    provider: Arc<dyn Provider>,
    shards: &[Shard],
    max_concurrency: usize,
    timeout_secs: u64,
    budget: Option<&crate::cost::Budget>,
) -> (Vec<ContractDelta>, Usage) {
    if shards.len() < 2 {
        return (Vec::new(), Usage::default());
    }

    let sem = Arc::new(Semaphore::new(max_concurrency.max(1)));
    let timeout = Duration::from_secs(timeout_secs.max(5));
    let mut workers = tokio::task::JoinSet::new();

    for (idx, shard) in shards.iter().enumerate() {
        // Skip shards that only touch tests or documentation.
        if shard.files.iter().all(|f| is_test_or_doc_path(&f.path)) {
            continue;
        }
        let diff_payload = build_pass1_user_prompt(shard);
        let provider: Arc<dyn Provider> = match budget {
            Some(b) => Arc::new(crate::provider::MeteredProvider::new(
                provider.clone(),
                b.shard(idx),
            )),
            None => provider.clone(),
        };
        let sem = Arc::clone(&sem);

        workers.spawn(async move {
            let _permit = match sem.acquire_owned().await {
                Ok(p) => p,
                Err(_) => return (idx, Vec::new(), Usage::default()),
            };
            let messages = vec![
                Message::new(Role::System, PASS1_SYSTEM_PROMPT),
                Message::new(Role::User, diff_payload),
            ];
            let resp = match tokio::time::timeout(timeout, provider.chat(&messages)).await {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    warn!(shard = idx, error = %e, "Pass-1 contract delta extraction failed (fail-open)");
                    return (idx, Vec::new(), Usage::default());
                }
                Err(_) => {
                    warn!(shard = idx, timeout_secs, "Pass-1 contract delta extraction timed out (fail-open)");
                    return (idx, Vec::new(), Usage::default());
                }
            };
            let usage = resp.usage.clone();
            let text = resp.message.content.as_str();
            match parse_contract_deltas_json(text) {
                Ok(deltas) => {
                    debug!(shard = idx, count = deltas.len(), "Pass-1 extracted contract deltas");
                    (idx, deltas, usage)
                }
                Err(e) => {
                    warn!(shard = idx, error = %e, "Pass-1 returned unparseable JSON (fail-open)");
                    (idx, Vec::new(), usage)
                }
            }
        });
    }

    let mut per_shard: Vec<(usize, Vec<ContractDelta>)> = Vec::new();
    let mut total_usage = Usage::default();

    while let Some(joined) = workers.join_next().await {
        if let Ok((idx, deltas, usage)) = joined {
            total_usage.accumulate(&usage);
            per_shard.push((idx, deltas));
        }
    }
    // Keep deterministic shard order so shared `messages[1]` stays stable for
    // prompt caching and content-addressed shard cache keys.
    per_shard.sort_by_key(|(idx, _)| *idx);

    let mut all_deltas = Vec::new();
    for (_, deltas) in per_shard {
        all_deltas.extend(deltas);
    }
    (all_deltas, total_usage)
}

fn build_pass1_user_prompt(shard: &Shard) -> String {
    use std::fmt::Write;
    let mut out = String::from("Extract objective contract deltas from these unified diffs:\n\n");
    const MAX_PASS1_BYTES: usize = 48 * 1024;
    for f in &shard.files {
        if is_test_or_doc_path(&f.path) {
            continue;
        }
        let _ = writeln!(out, "--- FILE: {} ---", f.path);
        let remaining = MAX_PASS1_BYTES.saturating_sub(out.len());
        if remaining == 0 {
            break;
        }
        if f.diff.len() <= remaining {
            out.push_str(&f.diff);
        } else {
            let cut = f.diff.floor_char_boundary(remaining);
            out.push_str(&f.diff[..cut]);
            out.push_str("\n...[truncated for Pass-1]\n");
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

/// Parse a JSON array of [`ContractDelta`] from model output, tolerating
/// optional markdown code fences.
pub fn parse_contract_deltas_json(raw: &str) -> Result<Vec<ContractDelta>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    // Direct parse first.
    if let Ok(v) = serde_json::from_str::<Vec<ContractDelta>>(trimmed) {
        return Ok(v);
    }
    // Strip markdown fence or extract outermost `[...]`.
    let start = trimmed.find('[').ok_or("no JSON array '[' found")?;
    let end = trimmed.rfind(']').ok_or("no JSON array ']' found")?;
    if end < start {
        return Err("malformed JSON array bounds".into());
    }
    serde_json::from_str::<Vec<ContractDelta>>(&trimmed[start..=end])
        .map_err(|e| format!("JSON parse error: {e}"))
}

/// Format extracted contract deltas into a compact cross-shard summary block
/// suitable for shared `messages[1]`. Returns `None` when `deltas` is empty.
pub fn format_contract_deltas(deltas: &[ContractDelta]) -> Option<String> {
    if deltas.is_empty() {
        return None;
    }
    use std::fmt::Write;
    const MAX_ITEMS: usize = 60;
    let mut out = String::new();
    out.push_str(
        "CROSS-SHARD CONTRACT DELTAS (Pass-1 factual index of changes across shards — verify against code; NOT a safety endorsement):\n",
    );
    for d in deltas.iter().take(MAX_ITEMS) {
        let sig = d
            .signature_change
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match sig {
            Some(s) => {
                let _ = writeln!(
                    out,
                    "- {} :: `{}` [sig: {}] — {}",
                    d.file, d.symbol, s, d.behavior_change
                );
            }
            None => {
                let _ = writeln!(
                    out,
                    "- {} :: `{}` — {}",
                    d.file, d.symbol, d.behavior_change
                );
            }
        }
    }
    if deltas.len() > MAX_ITEMS {
        let _ = writeln!(
            out,
            "- ... (+{} more contract delta(s))",
            deltas.len() - MAX_ITEMS
        );
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shard::FileDiff;
    use crate::types::{ChatResponse, FinishReason, ProviderError, ToolDef};
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct StubProvider {
        responses: Vec<Result<String, String>>,
        calls: AtomicUsize,
    }

    impl StubProvider {
        fn new(responses: Vec<Result<String, String>>) -> Arc<Self> {
            Arc::new(Self {
                responses,
                calls: AtomicUsize::new(0),
            })
        }
    }

    #[async_trait]
    impl Provider for StubProvider {
        async fn chat(&self, _messages: &[Message]) -> Result<ChatResponse, ProviderError> {
            let idx = self.calls.fetch_add(1, Ordering::SeqCst);
            match self.responses.get(idx) {
                Some(Ok(body)) => Ok(ChatResponse {
                    message: Message::new(Role::Assistant, body.clone()),
                    tool_calls: None,
                    usage: Usage {
                        input_tokens: 100,
                        output_tokens: 20,
                        total_tokens: 120,
                    },
                    finish_reason: FinishReason::Stop,
                }),
                Some(Err(msg)) => Err(ProviderError::ServerError(msg.clone())),
                None => Ok(ChatResponse {
                    message: Message::new(Role::Assistant, "[]"),
                    tool_calls: None,
                    usage: Usage::default(),
                    finish_reason: FinishReason::Stop,
                }),
            }
        }

        async fn chat_with_tools(
            &self,
            _messages: &[Message],
            _tools: &[ToolDef],
        ) -> Result<ChatResponse, ProviderError> {
            unreachable!()
        }

        fn count_tokens(&self, text: &str) -> u64 {
            text.len() as u64 / 4
        }

        fn model(&self) -> &str {
            "stub"
        }

        fn vendor(&self) -> &str {
            "stub"
        }
    }

    fn shard_of(path: &str) -> Shard {
        Shard {
            files: vec![FileDiff::new(
                path,
                format!("diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1,1 +1,1 @@\n-old\n+new\n"),
            )],
        }
    }

    #[tokio::test]
    async fn test_single_shard_skips_pass1() {
        let prov = StubProvider::new(vec![Ok("[]".into())]);
        let (deltas, usage) =
            extract_contract_deltas(prov.clone(), &[shard_of("src/a.rs")], 2, 10).await;
        assert!(deltas.is_empty());
        assert_eq!(usage.total_tokens, 0);
        assert_eq!(prov.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_multi_shard_extracts_and_skips_test_shards() {
        let prov = StubProvider::new(vec![
            Ok("```json\n[{\"file\":\"src/auth.rs\",\"symbol\":\"check_tenant\",\"signature_change\":\"(uid, tid) -> (uid)\",\"behavior_change\":\"Removed tenant_id parameter and equality check\"}]\n```".into()),
            Ok("[]".into()),
        ]);
        let shards = vec![
            shard_of("src/auth.rs"),
            shard_of("src/billing.rs"),
            shard_of("tests/auth_test.rs"),
        ];
        let (deltas, usage) = extract_contract_deltas(prov.clone(), &shards, 1, 10).await;
        // Test shard is skipped -> only 2 LLM calls.
        assert_eq!(prov.calls.load(Ordering::SeqCst), 2);
        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].symbol, "check_tenant");
        assert_eq!(usage.total_tokens, 240);

        let formatted = format_contract_deltas(&deltas).expect("non-empty");
        assert!(formatted.contains("CROSS-SHARD CONTRACT DELTAS"));
        assert!(formatted.contains("src/auth.rs :: `check_tenant`"));
    }

    #[tokio::test]
    async fn test_pass1_fail_open_on_error_and_bad_json() {
        let prov = StubProvider::new(vec![
            Err("provider 500".into()),
            Ok("not valid json at all".into()),
        ]);
        let shards = vec![shard_of("src/a.rs"), shard_of("src/b.rs")];
        let (deltas, _usage) = extract_contract_deltas(prov, &shards, 2, 10).await;
        assert!(deltas.is_empty(), "must fail open without error");
    }
}
