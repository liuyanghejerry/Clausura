use crate::cost::{Budget, ACTIVE_REQUEST};
use crate::types::{
    ChatResponse, FinishReason, Message, ProviderError, Role, ToolCall, ToolDef, Usage,
    VendorConfig, VendorType,
};
use async_trait::async_trait;
use reqwest::Client;
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ---------------------------------------------------------------------------
// Provider trait
// ---------------------------------------------------------------------------

/// All LLM providers implement this trait.
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait Provider: Send + Sync {
    /// Send a chat completion request (non-streaming).
    async fn chat(&self, messages: &[Message]) -> Result<ChatResponse, ProviderError>;

    /// Send a chat completion with tool definitions.
    async fn chat_with_tools(
        &self,
        messages: &[Message],
        tools: &[ToolDef],
    ) -> Result<ChatResponse, ProviderError>;

    /// Send a chat completion while forbidding tool invocations on this turn
    /// (used for final-iteration wrap-up and corrective JSON recovery when
    /// earlier messages already contain tool history).
    async fn chat_without_tool_calls(
        &self,
        messages: &[Message],
        tools: &[ToolDef],
    ) -> Result<ChatResponse, ProviderError> {
        let _ = tools;
        self.chat_with_tools(messages, &[]).await
    }

    /// Send a chat completion requesting structured JSON output matching
    /// `schema` while forbidding tool invocations on this turn.
    ///
    /// Providers supporting native `response_format` (`json_schema` or
    /// `json_object`) attach the constraint and fall back transparently if an
    /// endpoint/model rejects `response_format` with a non-overflow HTTP 400.
    async fn chat_structured_json(
        &self,
        messages: &[Message],
        tools: &[ToolDef],
        schema_name: &str,
        schema: &serde_json::Value,
    ) -> Result<ChatResponse, ProviderError> {
        let _ = (schema_name, schema);
        if tools.is_empty() {
            self.chat(messages).await
        } else {
            self.chat_without_tool_calls(messages, tools).await
        }
    }

    /// Count tokens in text using the provider-specific tokenizer.
    fn count_tokens(&self, text: &str) -> u64;

    /// Get the model name.
    fn model(&self) -> &str;

    /// Get the vendor name (e.g. "openai", "anthropic").
    fn vendor(&self) -> &str;
}

#[derive(Clone, Debug)]
pub(crate) struct RecordedCallUsage {
    pub(crate) endpoint: Option<&'static str>,
    pub(crate) has_vendor_override: bool,
    pub(crate) model: String,
    pub(crate) usage: Usage,
}

#[derive(Default)]
struct UsageState {
    total: Usage,
    calls: Vec<RecordedCallUsage>,
    unattributed: Usage,
}

/// Keep acknowledged usage outside the lifetime of a cancellable review.
#[derive(Clone, Default)]
pub(crate) struct UsageCounter(Arc<Mutex<UsageState>>);

impl UsageCounter {
    pub(crate) fn add(&self, usage: &Usage) {
        let mut state = self.0.lock().unwrap();
        state.total.accumulate(usage);
        state.unattributed.accumulate(usage);
    }

    fn record_call(&self, vendor: Option<&VendorConfig>, model: &str, usage: &Usage) {
        let mut state = self.0.lock().unwrap();
        state.total.accumulate(usage);
        state.calls.push(RecordedCallUsage {
            endpoint: vendor.and_then(crate::pricing::endpoint),
            has_vendor_override: vendor.is_some(),
            model: model.to_string(),
            usage: usage.clone(),
        });
    }

    pub(crate) fn snapshot(&self) -> Usage {
        self.0.lock().unwrap().total.clone()
    }

    pub(crate) fn estimate_cost(&self, task: &crate::types::TaskContract) -> Option<f64> {
        let state = self.0.lock().unwrap();
        crate::pricing::estimate_recorded_calls_cost(task, &state.calls, &state.unattributed)
    }

    pub(crate) fn track(&self, inner: Arc<dyn Provider>) -> Arc<dyn Provider> {
        self.track_vendor_cost(inner, None, None)
    }

    #[allow(dead_code)]
    pub(crate) fn track_cost(
        &self,
        inner: Arc<dyn Provider>,
        budget: Option<&Budget>,
    ) -> Arc<dyn Provider> {
        self.track_vendor_cost(inner, None, budget)
    }

    pub(crate) fn track_vendor_cost(
        &self,
        inner: Arc<dyn Provider>,
        vendor: Option<&VendorConfig>,
        budget: Option<&Budget>,
    ) -> Arc<dyn Provider> {
        Arc::new(MeteredProvider {
            inner,
            counter: Some(self.clone()),
            vendor: vendor.cloned(),
            budget: budget.cloned(),
        })
    }
}

pub(crate) struct MeteredProvider<P> {
    inner: P,
    counter: Option<UsageCounter>,
    vendor: Option<VendorConfig>,
    budget: Option<Budget>,
}

impl<P> MeteredProvider<P> {
    pub(crate) fn new(inner: P, budget: Budget) -> Self {
        Self {
            inner,
            budget: Some(budget),
            vendor: None,
            counter: None,
        }
    }
}

impl<P: std::ops::Deref> MeteredProvider<P>
where
    P::Target: Provider,
{
    async fn record(
        &self,
        messages: &[Message],
        tools: &[ToolDef],
        request: impl std::future::Future<Output = Result<ChatResponse, ProviderError>>,
    ) -> Result<ChatResponse, ProviderError> {
        let response = match &self.budget {
            Some(budget) => {
                budget
                    .call(self.inner.model(), messages, tools, request)
                    .await?
            }
            None => request.await?,
        };
        if let Some(counter) = &self.counter {
            counter.record_call(self.vendor.as_ref(), self.inner.model(), &response.usage);
        }
        Ok(response)
    }
}

#[async_trait]
impl<P: std::ops::Deref + Send + Sync> Provider for MeteredProvider<P>
where
    P::Target: Provider,
{
    async fn chat(&self, messages: &[Message]) -> Result<ChatResponse, ProviderError> {
        self.record(messages, &[], self.inner.chat(messages)).await
    }

    async fn chat_with_tools(
        &self,
        messages: &[Message],
        tools: &[ToolDef],
    ) -> Result<ChatResponse, ProviderError> {
        self.record(messages, tools, self.inner.chat_with_tools(messages, tools))
            .await
    }

    async fn chat_without_tool_calls(
        &self,
        messages: &[Message],
        tools: &[ToolDef],
    ) -> Result<ChatResponse, ProviderError> {
        self.record(
            messages,
            tools,
            self.inner.chat_without_tool_calls(messages, tools),
        )
        .await
    }

    async fn chat_structured_json(
        &self,
        messages: &[Message],
        tools: &[ToolDef],
        schema_name: &str,
        schema: &serde_json::Value,
    ) -> Result<ChatResponse, ProviderError> {
        self.record(
            messages,
            tools,
            self.inner
                .chat_structured_json(messages, tools, schema_name, schema),
        )
        .await
    }

    fn count_tokens(&self, text: &str) -> u64 {
        self.inner.count_tokens(text)
    }
    fn model(&self) -> &str {
        self.inner.model()
    }
    fn vendor(&self) -> &str {
        self.inner.vendor()
    }
}

/// True when a provider error looks like a context-window overflow (the
/// request exceeded the model's input length limit).
///
/// Providers surface this as HTTP 400 with a descriptive body; there is no
/// standardized error code, so we match the well-known phrasings from the
/// OpenAI-compatible and Anthropic APIs. Used by the agent loop to trigger a
/// reactive compaction (truncate + retry once) instead of failing the run.
pub fn is_context_overflow_err(err: &ProviderError) -> bool {
    let text = match err {
        ProviderError::BadRequest(text) => text,
        _ => return false,
    };
    let lower = text.to_lowercase();
    [
        "context length",
        "context_length_exceeded",
        "maximum context",
        "context window",
        "too many tokens",
        "input length",
        "input is too long",
        "prompt is too long",
        "reduce the length",
        "token limit",
        "exceeds the limit",
        "maximum token",
        "max_tokens",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

// ---------------------------------------------------------------------------
// Retry helpers
// ---------------------------------------------------------------------------

/// Parse the `Retry-After` response header as integer seconds.
/// Missing or unparseable values are ignored.
fn retry_after_secs(resp: &reqwest::Response) -> Option<u64> {
    resp.headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

/// Delay before the next retry attempt: exponential backoff (1s, 2s, 4s, ...)
/// with jitter, raised to at least the server-provided `Retry-After` hint.
fn retry_delay(attempt: u32, retry_after: Option<u64>) -> Duration {
    // Tests use a short fixed backoff to keep the suite fast.
    #[cfg(not(test))]
    let backoff = {
        let base = Duration::from_secs(1 << (attempt - 1));
        base + Duration::from_millis(rand::random::<u64>() % 500)
    };
    #[cfg(test)]
    let backoff = Duration::from_millis(10 * (1 << (attempt - 1)));

    match retry_after {
        Some(secs) => backoff.max(Duration::from_secs(secs)),
        None => backoff,
    }
}

/// Log a failed attempt that will be retried.
fn log_retry(attempt: u32, max_retries: u32, reason: &str) {
    tracing::warn!(
        attempt = attempt + 1,
        max_retries,
        reason = %reason,
        "LLM request failed, retrying"
    );
}

/// Log when all retry attempts are exhausted.
fn log_retries_exhausted(max_retries: u32, err: &ProviderError) {
    tracing::warn!(
        max_retries,
        reason = %err,
        "LLM request failed, retries exhausted"
    );
}

// A capped call needs both counters. Preserve the existing tolerant parsing
// for uncapped providers, including gateways that omit usage entirely.
fn response_usage(data: &serde_json::Value, anthropic: bool) -> Result<Usage, ProviderError> {
    let u = &data["usage"];
    let capped = ACTIVE_REQUEST.try_with(|_| ()).is_ok();
    let read = |key: &str| match u[key].as_u64() {
        Some(n) => Ok(n),
        None if capped => Err(ProviderError::CostUnknown),
        None => Ok(0),
    };
    let (mut input, output) = if anthropic {
        (read("input_tokens")?, read("output_tokens")?)
    } else {
        (read("prompt_tokens")?, read("completion_tokens")?)
    };
    if anthropic && capped {
        // Anthropic separates cached input from ordinary input. The OpenAI
        // prompt token count already includes its cached subset.
        for key in ["cache_creation_input_tokens", "cache_read_input_tokens"] {
            if u.get(key).is_some() {
                input = input
                    .checked_add(read(key)?)
                    .ok_or(ProviderError::CostUnknown)?;
            }
        }
    }
    let total = if capped {
        let n = input
            .checked_add(output)
            .filter(|n| *n > 0)
            .ok_or(ProviderError::CostUnknown)?;
        if !anthropic && u.get("total_tokens").is_some() && read("total_tokens")? != n {
            return Err(ProviderError::CostUnknown);
        }
        n
    } else if anthropic {
        input.saturating_add(output)
    } else {
        u["total_tokens"].as_u64().unwrap_or(0)
    };
    let usage = Usage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: total,
    };
    if let Ok(result) = ACTIVE_REQUEST.try_with(|req| req.record(&usage, u)) {
        result?;
    }
    Ok(usage)
}

fn malformed_response(message: &str) -> ProviderError {
    if ACTIVE_REQUEST.try_with(|_| ()).is_ok() {
        ProviderError::CostUnknown
    } else {
        ProviderError::BadRequest(message.into())
    }
}

/// Shared HTTP POST + exponential-backoff retry loop used by all LLM providers.
///
/// Retries on HTTP 429, 5xx (honoring `Retry-After` on 429/503), and transient
/// transport errors, including interrupted success bodies. Fails immediately
/// on auth errors, 4xx bad requests and malformed non-truncated JSON.
async fn send_json_with_retry(
    client: &Client,
    url: &str,
    headers: &[(&str, &str)],
    mut body: serde_json::Value,
    max_retries: u32,
    treat_403_as_auth: bool,
) -> Result<serde_json::Value, ProviderError> {
    // A reply lost after dispatch may already have incurred charges. Under
    // a USD cap retry only explicit rejections, never an ambiguous attempt.
    let mut last_error = None;
    let mut retry_after = None;
    for attempt in 0..=max_retries {
        if attempt > 0 {
            tokio::time::sleep(retry_delay(attempt, retry_after.take())).await;
        }
        let limited = crate::cost::prepare_dispatch(&mut body)?;

        let mut req = client.post(url).header("Content-Type", "application/json");
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        let response = req.json(&body).send().await;

        match response {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    let err = match resp.bytes().await {
                        Ok(bytes) => match serde_json::from_slice(&bytes) {
                            Ok(value) => return Ok(value),
                            Err(e) if e.is_eof() => ProviderError::JsonError(e),
                            Err(e) => return Err(ProviderError::JsonError(e)),
                        },
                        Err(e) if e.is_timeout() => {
                            ProviderError::Timeout("Response body timed out".into())
                        }
                        Err(e) => ProviderError::NetworkError(e),
                    };
                    if limited {
                        return Err(ProviderError::CostUnknown);
                    }
                    if attempt < max_retries {
                        log_retry(attempt, max_retries, &err.to_string());
                    }
                    last_error = Some(err);
                    continue;
                } else if limited && status.as_u16() == 408 {
                    return Err(ProviderError::CostUnknown);
                } else if status.as_u16() == 429 {
                    retry_after = retry_after_secs(&resp);
                    log_retry(
                        attempt,
                        max_retries,
                        &format!("rate limited (HTTP {status})"),
                    );
                    last_error = Some(ProviderError::RateLimited("Rate limited".into()));
                    continue;
                } else if status.is_server_error() {
                    if limited {
                        return Err(ProviderError::CostUnknown);
                    }
                    if status.as_u16() == 503 {
                        retry_after = retry_after_secs(&resp);
                    }
                    log_retry(
                        attempt,
                        max_retries,
                        &format!("server error (HTTP {status})"),
                    );
                    last_error = Some(ProviderError::ServerError(format!("HTTP {}", status)));
                    continue;
                } else if status.as_u16() == 401 || (treat_403_as_auth && status.as_u16() == 403) {
                    let detail = resp.text().await.unwrap_or_default();
                    let detail = detail.trim();
                    let msg = if detail.is_empty() {
                        "Invalid API key".to_string()
                    } else {
                        let snippet: String = detail.chars().take(300).collect();
                        format!("Invalid API key ({snippet})")
                    };
                    return Err(ProviderError::AuthError(msg));
                } else {
                    let text = resp.text().await.unwrap_or_default();
                    return Err(ProviderError::BadRequest(format!(
                        "HTTP {}: {}",
                        status, text
                    )));
                }
            }
            Err(e) => {
                if limited && !e.is_connect() {
                    return Err(ProviderError::CostUnknown);
                }
                if e.is_timeout() {
                    log_retry(attempt, max_retries, "request timed out");
                    last_error = Some(ProviderError::Timeout("Request timed out".into()));
                    continue;
                } else if e.is_connect() {
                    log_retry(attempt, max_retries, "connection error");
                    last_error = Some(ProviderError::NetworkError(e));
                    continue;
                } else {
                    return Err(ProviderError::NetworkError(e));
                }
            }
        }
    }

    let err =
        last_error.unwrap_or_else(|| ProviderError::ServerError("Max retries exceeded".into()));
    log_retries_exhausted(max_retries, &err);
    Err(err)
}

// ---------------------------------------------------------------------------
// OpenAI-compatible provider
// ---------------------------------------------------------------------------

/// Configuration for [`OpenAICompatibleProvider`].
#[derive(Debug, Clone)]
pub struct OpenAIProviderConfig {
    pub model: String,
    pub api_key: String,
    pub base_url: String,
    pub max_retries: u32,
    pub timeout_secs: u64,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
}

impl Default for OpenAIProviderConfig {
    fn default() -> Self {
        Self {
            model: "gpt-4o".to_string(),
            api_key: String::new(),
            base_url: "https://api.openai.com/v1".to_string(),
            max_retries: 3,
            timeout_secs: 120,
            max_tokens: None,
            temperature: None,
        }
    }
}

/// Build the OpenAI-compatible `response_format` payload appropriate for the
/// target endpoint and model.
///
/// DeepSeek (`api.deepseek.com` or `deepseek` models) and local Ollama accept
/// `{"type": "json_object"}` rather than OpenAI's strict `json_schema`; all
/// other OpenAI-compatible endpoints (OpenAI, Google Gemini `/v1beta/openai`,
/// OpenRouter, xAI, Mistral, etc.) receive strict `json_schema` and fall back
/// automatically on HTTP 400 if an upstream model does not support it.
pub(crate) fn structured_response_format(
    base_url: &str,
    model: &str,
    schema_name: &str,
    schema: &serde_json::Value,
) -> serde_json::Value {
    let url_lower = base_url.to_lowercase();
    let model_lower = model.to_lowercase();
    if url_lower.contains("api.deepseek.com")
        || model_lower.contains("deepseek")
        || url_lower.contains("localhost:11434")
        || url_lower.contains("127.0.0.1:11434")
    {
        serde_json::json!({ "type": "json_object" })
    } else {
        serde_json::json!({
            "type": "json_schema",
            "json_schema": {
                "name": schema_name,
                "strict": true,
                "schema": schema,
            }
        })
    }
}

fn should_fallback_from_structured_output(err: &ProviderError) -> bool {
    let ProviderError::BadRequest(text) = err else {
        return false;
    };
    if is_context_overflow_err(err) {
        return false;
    }
    // Only retry genuine HTTP 400 / 422 request-validation rejections — never
    // malformed HTTP 200 bodies (`malformed_response`), HTTP 404/413, or
    // Anthropic thinking-signature errors.
    if !text.starts_with("HTTP 400") && !text.starts_with("HTTP 422") {
        return false;
    }
    let lower = text.to_lowercase();
    if lower.contains("thinking") && lower.contains("signature") {
        return false;
    }
    // Require explicit evidence that the rejected field/constraint is the
    // structured-output format, so unrelated 400s (bad temperature, invalid
    // tool definitions, etc.) do not trigger a redundant retry.
    let explicit_format_cue = [
        "response_format",
        "json_schema",
        "json_object",
        "structured_output",
        "structured output",
    ]
    .iter()
    .any(|cue| lower.contains(cue));
    let schema_constraint_cue = (lower.contains("schema")
        || lower.contains("additionalproperties"))
        && (lower.contains("format") || lower.contains("strict") || lower.contains("output"));
    explicit_format_cue || schema_constraint_cue
}

/// Serialize messages in OpenAI-compatible format, including tool_call_id and tool_calls.
pub(crate) fn serialize_messages_openai(messages: &[Message]) -> Vec<serde_json::Value> {
    messages
        .iter()
        .map(|m| {
            let mut obj = serde_json::json!({
                "role": serde_json::to_value(&m.role).unwrap_or_default(),
            });
            if m.role == Role::Assistant {
                if let Some(ref reasoning) = m.reasoning_content {
                    obj["reasoning_content"] = serde_json::json!(reasoning);
                }
                if let Some(ref details) = m.reasoning_details {
                    obj["reasoning_details"] = details.clone();
                }
                if let Some(ref tc_vec) = m.tool_calls {
                    obj["content"] = if m.content.is_empty() {
                        serde_json::Value::Null
                    } else {
                        serde_json::json!(m.content)
                    };
                    let tool_calls_json: Vec<serde_json::Value> = tc_vec
                        .iter()
                        .map(|tc| {
                            let mut tc_obj = serde_json::json!({
                                "id": tc.id,
                                "type": "function",
                                "function": {
                                    "name": tc.name,
                                    "arguments": serde_json::to_string(&tc.arguments).unwrap_or_default(),
                                }
                            });
                            if let Some(ref extra) = tc.extra_content {
                                tc_obj["extra_content"] = extra.clone();
                            }
                            tc_obj
                        })
                        .collect();
                    obj["tool_calls"] = serde_json::json!(tool_calls_json);
                } else {
                    obj["content"] = serde_json::json!(m.content);
                }
            } else {
                obj["content"] = serde_json::json!(m.content);
            }
            if m.role == Role::Tool {
                if let Some(ref tcid) = m.tool_call_id {
                    obj["tool_call_id"] = serde_json::json!(tcid);
                }
            }
            obj
        })
        .collect()
}

/// Serialize tool definitions in OpenAI function-calling format.
pub(crate) fn serialize_tool_defs(tools: &[ToolDef]) -> serde_json::Value {
    serde_json::json!(tools
        .iter()
        .map(|t| serde_json::json!({
            "type": "function",
            "function": {
                "name": t.name,
                "description": t.description,
                "parameters": t.parameters,
            }
        }))
        .collect::<Vec<_>>())
}

/// Provider that calls any OpenAI-compatible chat completions API.
///
/// Works with OpenAI, DeepSeek, Groq, Ollama (via openai proxy), etc.
pub struct OpenAICompatibleProvider {
    config: OpenAIProviderConfig,
    client: Client,
}

impl OpenAICompatibleProvider {
    pub fn new(config: OpenAIProviderConfig) -> Result<Self, ProviderError> {
        let client = Client::builder()
            .timeout(Duration::from_secs(config.timeout_secs))
            .build()
            .map_err(ProviderError::NetworkError)?;
        Ok(Self { config, client })
    }
    #[cfg(test)]
    fn build_request_body(
        &self,
        messages: &[Message],
        tools: Option<&[ToolDef]>,
    ) -> serde_json::Value {
        self.build_request_body_with_choice(messages, tools, false)
    }

    fn build_request_body_with_choice(
        &self,
        messages: &[Message],
        tools: Option<&[ToolDef]>,
        disable_tool_calls: bool,
    ) -> serde_json::Value {
        let mut body = serde_json::json!({
            "model": self.config.model,
            "messages": serialize_messages_openai(messages),
        });

        if let Some(max_tokens) = self.config.max_tokens {
            body["max_tokens"] = serde_json::json!(max_tokens);
        }
        if let Some(temp) = self.config.temperature {
            body["temperature"] = serde_json::json!(temp);
        }
        if let Some(tools) = tools {
            if !tools.is_empty() {
                body["tools"] = serialize_tool_defs(tools);
                if disable_tool_calls {
                    body["tool_choice"] = serde_json::json!("none");
                }
            }
        }

        body
    }

    /// Send a chat request with optional tools and automatic retry logic.
    async fn send_chat_request(
        &self,
        messages: &[Message],
        tools: Option<&[ToolDef]>,
    ) -> Result<ChatResponse, ProviderError> {
        self.send_chat_request_with_choice(messages, tools, false)
            .await
    }

    async fn send_chat_request_with_choice(
        &self,
        messages: &[Message],
        tools: Option<&[ToolDef]>,
        disable_tool_calls: bool,
    ) -> Result<ChatResponse, ProviderError> {
        self.send_chat_request_with_options(messages, tools, disable_tool_calls, None)
            .await
    }

    async fn send_chat_request_with_options(
        &self,
        messages: &[Message],
        tools: Option<&[ToolDef]>,
        disable_tool_calls: bool,
        response_format: Option<serde_json::Value>,
    ) -> Result<ChatResponse, ProviderError> {
        let url = format!(
            "{}/chat/completions",
            self.config.base_url.trim_end_matches('/')
        );
        let mut body = self.build_request_body_with_choice(messages, tools, disable_tool_calls);
        if let Some(rf) = response_format {
            body["response_format"] = rf;
        }
        let auth = format!("Bearer {}", self.config.api_key);
        let data = send_json_with_retry(
            &self.client,
            &url,
            &[("Authorization", auth.as_str())],
            body,
            self.config.max_retries,
            false,
        )
        .await?;
        Self::parse_response(data)
    }

    /// Parse the OpenAI-style JSON response into our `ChatResponse`.
    pub(crate) fn parse_response(
        response: serde_json::Value,
    ) -> Result<ChatResponse, ProviderError> {
        let choice = &response["choices"][0];
        if !choice.is_object() {
            return Err(malformed_response("Missing choices[0]"));
        }
        let message = &choice["message"];
        if !message.is_object() {
            return Err(malformed_response("Missing message"));
        }

        let content = message["content"].as_str().unwrap_or_default().to_string();
        let role_str = message["role"].as_str().unwrap_or("assistant");

        let role = match role_str {
            "assistant" => Role::Assistant,
            "user" => Role::User,
            "system" => Role::System,
            "tool" => Role::Tool,
            _ => Role::Assistant,
        };

        let finish_reason_str = choice["finish_reason"].as_str().unwrap_or("stop");
        let finish_reason = match finish_reason_str {
            "stop" => FinishReason::Stop,
            "length" => FinishReason::Length,
            "tool_calls" => FinishReason::ToolCalls,
            "content_filter" => FinishReason::ContentFilter,
            other => FinishReason::Other(other.to_string()),
        };

        let tool_calls = message.get("tool_calls").map(|tc| {
            tc.as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|t| {
                            Some(ToolCall {
                                id: t["id"].as_str()?.to_string(),
                                name: t["function"]["name"].as_str()?.to_string(),
                                arguments: t["function"]["arguments"]
                                    .as_str()
                                    .and_then(|s| serde_json::from_str(s).ok())
                                    .unwrap_or(serde_json::Value::Null),
                                extra_content: t
                                    .get("extra_content")
                                    .filter(|v| !v.is_null())
                                    .cloned(),
                            })
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        });

        let usage = response_usage(&response, false)?;

        let mut parsed_message = Message::new(role, content);
        parsed_message.reasoning_details = message
            .get("reasoning_details")
            .filter(|v| !v.is_null())
            .cloned();
        parsed_message.reasoning_content = message
            .get("reasoning_content")
            .and_then(|value| value.as_str())
            .map(str::to_owned)
            .or_else(|| {
                if parsed_message.reasoning_details.is_none() {
                    message
                        .get("reasoning")
                        .and_then(|value| value.as_str())
                        .map(str::to_owned)
                } else {
                    None
                }
            });

        Ok(ChatResponse {
            message: parsed_message,
            usage,
            finish_reason,
            tool_calls,
        })
    }
}

#[async_trait]
impl Provider for OpenAICompatibleProvider {
    async fn chat(&self, messages: &[Message]) -> Result<ChatResponse, ProviderError> {
        self.send_chat_request(messages, None).await
    }

    async fn chat_with_tools(
        &self,
        messages: &[Message],
        tools: &[ToolDef],
    ) -> Result<ChatResponse, ProviderError> {
        self.send_chat_request(messages, Some(tools)).await
    }

    async fn chat_without_tool_calls(
        &self,
        messages: &[Message],
        tools: &[ToolDef],
    ) -> Result<ChatResponse, ProviderError> {
        self.send_chat_request_with_choice(messages, Some(tools), true)
            .await
    }

    async fn chat_structured_json(
        &self,
        messages: &[Message],
        tools: &[ToolDef],
        schema_name: &str,
        schema: &serde_json::Value,
    ) -> Result<ChatResponse, ProviderError> {
        let rf = structured_response_format(
            &self.config.base_url,
            &self.config.model,
            schema_name,
            schema,
        );
        let tools_opt = (!tools.is_empty()).then_some(tools);
        match self
            .send_chat_request_with_options(messages, tools_opt, !tools.is_empty(), Some(rf))
            .await
        {
            Ok(resp) => Ok(resp),
            Err(err) if should_fallback_from_structured_output(&err) => {
                tracing::debug!(
                    model = %self.config.model,
                    reason = %err,
                    "provider rejected response_format; retrying without structured output constraint"
                );
                self.send_chat_request_with_options(messages, tools_opt, !tools.is_empty(), None)
                    .await
            }
            Err(err) => Err(err),
        }
    }

    fn count_tokens(&self, text: &str) -> u64 {
        // Use character-based heuristic (~3 chars/token for mixed text).
        // tiktoken (cl100k_base) is only accurate for OpenAI models;
        // other OpenAI-compatible providers (DeepSeek, Groq, Ollama) use
        // different tokenizers, making cl100k unreliable for budget enforcement.
        ((text.len() as f64 / 3.0).ceil() as u64).max(1)
    }

    fn model(&self) -> &str {
        &self.config.model
    }

    fn vendor(&self) -> &str {
        "openai"
    }
}

// =========================================================================
// Anthropic-compatible provider
// =========================================================================

/// Anthropic Messages API provider.
pub struct AnthropicProvider {
    config: AnthropicProviderConfig,
    client: Client,
}

#[derive(Debug, Clone)]
pub struct AnthropicProviderConfig {
    pub model: String,
    pub api_key: String,
    pub base_url: String,
    pub max_retries: u32,
    pub timeout_secs: u64,
    pub max_tokens: u32,
    pub temperature: Option<f64>,
    pub prompt_caching: bool,
}

/// Default Anthropic max output tokens — high enough to accommodate large
/// multi-finding JSON payloads without prematurely hitting `max_tokens`.
pub const DEFAULT_ANTHROPIC_MAX_TOKENS: u32 = 16384;

impl Default for AnthropicProviderConfig {
    fn default() -> Self {
        Self {
            model: "claude-sonnet-4-20250514".to_string(),
            api_key: String::new(),
            base_url: "https://api.anthropic.com".to_string(),
            max_retries: 3,
            timeout_secs: 120,
            max_tokens: DEFAULT_ANTHROPIC_MAX_TOKENS,
            temperature: None,
            prompt_caching: false,
        }
    }
}

impl AnthropicProvider {
    pub fn new(config: AnthropicProviderConfig) -> Result<Self, ProviderError> {
        let client = Client::builder()
            .timeout(Duration::from_secs(config.timeout_secs))
            .build()
            .map_err(ProviderError::NetworkError)?;
        Ok(Self { config, client })
    }

    fn convert_tools_to_anthropic(tools: &[ToolDef]) -> Vec<serde_json::Value> {
        tools
            .iter()
            .map(|t| {
                serde_json::json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.parameters,
                })
            })
            .collect()
    }

    /// Convert internal messages to Anthropic Messages API format, merging any
    /// adjacent messages that map to the same Anthropic role (`user` or
    /// `assistant`) so the strict alternating-role API contract is never
    /// violated (e.g. a `tool_result` followed by a repeat-call reminder or
    /// consecutive initial user prompts).
    fn convert_messages_to_anthropic(messages: &[Message]) -> Vec<serde_json::Value> {
        let mut raw: Vec<(&'static str, serde_json::Value)> = Vec::new();
        let mut index = 0;
        while index < messages.len() {
            let msg = &messages[index];
            match msg.role {
                Role::System => {}
                Role::User => {
                    raw.push(("user", serde_json::json!(msg.content)));
                }
                Role::Assistant => {
                    if let Some(blocks) = msg
                        .reasoning_details
                        .as_ref()
                        .and_then(|d| d.get("anthropic_content"))
                        .and_then(|v| v.as_array())
                    {
                        let raw_tool_ids: Vec<&str> = blocks
                            .iter()
                            .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("tool_use"))
                            .filter_map(|b| b.get("id").and_then(|id| id.as_str()))
                            .collect();
                        let attached_tool_ids: Vec<&str> = msg
                            .tool_calls
                            .as_ref()
                            .map(|tcs| tcs.iter().map(|tc| tc.id.as_str()).collect())
                            .unwrap_or_default();
                        if raw_tool_ids == attached_tool_ids {
                            // Echo the exact original Anthropic content block array
                            // verbatim so interleaved `[thinking, text, tool_use, ...]`
                            // order and block boundaries are never altered.
                            raw.push(("assistant", serde_json::Value::Array(blocks.clone())));
                            index += 1;
                            continue;
                        }
                        // If tool execution was skipped (e.g. cost cap stopped
                        // before running tools), strip unexecuted `tool_use`
                        // blocks so resumed conversations never send dangling
                        // `tool_use` blocks without `tool_result`.
                        let mut filtered: Vec<serde_json::Value> = blocks
                            .iter()
                            .filter(|b| b.get("type").and_then(|t| t.as_str()) != Some("tool_use"))
                            .cloned()
                            .collect();
                        if let Some(tool_calls) = &msg.tool_calls {
                            filtered.extend(tool_calls.iter().map(|tc| {
                                serde_json::json!({
                                    "type": "tool_use",
                                    "id": tc.id,
                                    "name": tc.name,
                                    "input": tc.arguments,
                                })
                            }));
                        }
                        raw.push(("assistant", serde_json::Value::Array(filtered)));
                        index += 1;
                        continue;
                    }

                    let mut content_blocks = Vec::new();
                    if let Some(serde_json::Value::Array(thinking_blocks)) = &msg.reasoning_details
                    {
                        for block in thinking_blocks {
                            if matches!(
                                block.get("type").and_then(|t| t.as_str()),
                                Some("thinking" | "redacted_thinking")
                            ) {
                                content_blocks.push(block.clone());
                            }
                        }
                    }
                    if !msg.content.is_empty() {
                        content_blocks.push(serde_json::json!({
                            "type": "text",
                            "text": msg.content,
                        }));
                    }
                    if let Some(tool_calls) = &msg.tool_calls {
                        content_blocks.extend(tool_calls.iter().map(|tc| {
                            serde_json::json!({
                                "type": "tool_use",
                                "id": tc.id,
                                "name": tc.name,
                                "input": tc.arguments,
                            })
                        }));
                    }
                    raw.push(("assistant", serde_json::json!(content_blocks)));
                }
                Role::Tool => {
                    let mut content_blocks = Vec::new();
                    while index < messages.len() && messages[index].role == Role::Tool {
                        let tool_msg = &messages[index];
                        content_blocks.push(serde_json::json!({
                            "type": "tool_result",
                            "tool_use_id": tool_msg.tool_call_id,
                            "content": tool_msg.content,
                        }));
                        index += 1;
                    }
                    raw.push(("user", serde_json::json!(content_blocks)));
                    continue;
                }
            }
            index += 1;
        }

        let to_blocks = |v: serde_json::Value| -> Vec<serde_json::Value> {
            match v {
                serde_json::Value::Array(arr) => arr,
                serde_json::Value::String(s) => {
                    if s.is_empty() {
                        Vec::new()
                    } else {
                        vec![serde_json::json!({ "type": "text", "text": s })]
                    }
                }
                other => vec![other],
            }
        };

        let mut merged: Vec<(&'static str, serde_json::Value)> = Vec::with_capacity(raw.len());
        for (role, content) in raw {
            if let Some((last_role, last_content)) = merged.last_mut() {
                if *last_role == role {
                    let mut blocks = to_blocks(std::mem::take(last_content));
                    blocks.extend(to_blocks(content));
                    *last_content = serde_json::Value::Array(blocks);
                    continue;
                }
            }
            merged.push((role, content));
        }

        merged
            .into_iter()
            .map(|(role, content)| {
                serde_json::json!({
                    "role": role,
                    "content": content,
                })
            })
            .collect()
    }

    fn build_request_body(
        &self,
        messages: &[Message],
        tools: Option<&[ToolDef]>,
    ) -> serde_json::Value {
        // Extract system message
        let system = messages
            .iter()
            .find(|m| m.role == Role::System)
            .map(|m| m.content.clone())
            .unwrap_or_default();

        let anthropic_messages = Self::convert_messages_to_anthropic(messages);

        let system_value = if self.config.prompt_caching && !system.is_empty() {
            serde_json::json!([{
                "type": "text",
                "text": system,
                "cache_control": { "type": "ephemeral" }
            }])
        } else {
            serde_json::json!(system)
        };

        let mut body = serde_json::json!({
            "model": self.config.model,
            "max_tokens": self.config.max_tokens,
            "messages": anthropic_messages,
            "system": system_value,
        });

        if let Some(temp) = self.config.temperature {
            body["temperature"] = serde_json::json!(temp);
        }

        if let Some(tools) = tools {
            let mut anthropic_tools = Self::convert_tools_to_anthropic(tools);
            if self.config.prompt_caching {
                if let Some(last) = anthropic_tools.last_mut() {
                    last["cache_control"] = serde_json::json!({ "type": "ephemeral" });
                }
            }
            body["tools"] = serde_json::json!(anthropic_tools);
        }

        body
    }

    async fn send_chat_request(
        &self,
        messages: &[Message],
        tools: Option<&[ToolDef]>,
    ) -> Result<ChatResponse, ProviderError> {
        let url = format!("{}/v1/messages", self.config.base_url.trim_end_matches('/'));
        let body = self.build_request_body(messages, tools);
        let data = send_json_with_retry(
            &self.client,
            &url,
            &[
                ("x-api-key", self.config.api_key.as_str()),
                ("anthropic-version", "2023-06-01"),
            ],
            body,
            self.config.max_retries,
            true,
        )
        .await?;
        Self::parse_response(&data)
    }

    fn parse_response(data: &serde_json::Value) -> Result<ChatResponse, ProviderError> {
        // Extract thinking blocks, text content, and tool calls from Anthropic response
        let content_blocks = data["content"]
            .as_array()
            .ok_or_else(|| malformed_response("Missing content array"))?;

        let mut has_thinking = false;
        let mut text_parts = Vec::new();
        let mut tool_calls = Vec::new();

        for block in content_blocks {
            match block["type"].as_str() {
                Some("thinking" | "redacted_thinking") => {
                    has_thinking = true;
                }
                Some("text") => {
                    if let Some(text) = block["text"].as_str() {
                        text_parts.push(text.to_string());
                    }
                }
                Some("tool_use") => {
                    tool_calls.push(ToolCall {
                        id: block["id"].as_str().unwrap_or("").to_string(),
                        name: block["name"].as_str().unwrap_or("").to_string(),
                        arguments: block["input"].clone(),
                        extra_content: None,
                    });
                }
                _ => {}
            }
        }

        let content = text_parts.join("\n");
        let finish_reason = match data["stop_reason"].as_str() {
            Some("end_turn") => FinishReason::Stop,
            Some("tool_use") => FinishReason::ToolCalls,
            Some("max_tokens") => FinishReason::Length,
            Some(other) => FinishReason::Other(other.to_string()),
            None => FinishReason::Stop,
        };

        let mut parsed_msg = Message::new(Role::Assistant, content);
        if has_thinking {
            parsed_msg.reasoning_details = Some(serde_json::json!({
                "anthropic_content": content_blocks
            }));
        }

        Ok(ChatResponse {
            message: parsed_msg,
            usage: response_usage(data, true)?,
            finish_reason,
            tool_calls: if tool_calls.is_empty() {
                None
            } else {
                Some(tool_calls)
            },
        })
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
    async fn chat(&self, messages: &[Message]) -> Result<ChatResponse, ProviderError> {
        self.send_chat_request(messages, None).await
    }

    async fn chat_with_tools(
        &self,
        messages: &[Message],
        tools: &[ToolDef],
    ) -> Result<ChatResponse, ProviderError> {
        self.send_chat_request(messages, Some(tools)).await
    }

    fn count_tokens(&self, text: &str) -> u64 {
        // Anthropic models use ~3.5 chars per token for English
        (text.len() as f64 / 3.5).ceil().max(1.0) as u64
    }

    fn model(&self) -> &str {
        &self.config.model
    }

    fn vendor(&self) -> &str {
        "anthropic"
    }
}

// =========================================================================
// Custom provider (user-defined enterprise LLM)
// =========================================================================

/// Custom provider for enterprise LLMs with configurable auth.
/// Uses OpenAI-compatible API format with custom base URL and auth header.
pub struct CustomProvider {
    config: CustomProviderConfig,
    client: Client,
}

#[derive(Debug, Clone)]
pub struct CustomProviderConfig {
    pub model: String,
    pub api_key: String,
    pub base_url: String,
    pub auth_header: String,
    pub max_retries: u32,
    pub timeout_secs: u64,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
}

impl Default for CustomProviderConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            api_key: String::new(),
            base_url: String::new(),
            auth_header: "Authorization".to_string(),
            max_retries: 3,
            timeout_secs: 120,
            max_tokens: None,
            temperature: None,
        }
    }
}

impl CustomProvider {
    pub fn new(config: CustomProviderConfig) -> Result<Self, ProviderError> {
        let client = Client::builder()
            .timeout(Duration::from_secs(config.timeout_secs))
            .build()
            .map_err(ProviderError::NetworkError)?;
        Ok(Self { config, client })
    }

    async fn send_chat_with_choice(
        &self,
        messages: &[Message],
        tools: &[ToolDef],
        disable_tool_calls: bool,
    ) -> Result<ChatResponse, ProviderError> {
        self.send_chat_with_options(messages, tools, disable_tool_calls, None)
            .await
    }

    async fn send_chat_with_options(
        &self,
        messages: &[Message],
        tools: &[ToolDef],
        disable_tool_calls: bool,
        response_format: Option<serde_json::Value>,
    ) -> Result<ChatResponse, ProviderError> {
        let url = format!(
            "{}/chat/completions",
            self.config.base_url.trim_end_matches('/')
        );

        let mut body = serde_json::json!({
            "model": self.config.model,
            "messages": serialize_messages_openai(messages),
        });

        if let Some(max_tokens) = self.config.max_tokens {
            body["max_tokens"] = serde_json::json!(max_tokens);
        }
        if let Some(temp) = self.config.temperature {
            body["temperature"] = serde_json::json!(temp);
        }
        if !tools.is_empty() {
            body["tools"] = serialize_tool_defs(tools);
            if disable_tool_calls {
                body["tool_choice"] = serde_json::json!("none");
            }
        }
        if let Some(rf) = response_format {
            body["response_format"] = rf;
        }

        let auth_val = if self.config.auth_header.to_lowercase() == "authorization" {
            format!("Bearer {}", self.config.api_key)
        } else {
            self.config.api_key.clone()
        };
        let data = send_json_with_retry(
            &self.client,
            &url,
            &[(self.config.auth_header.as_str(), auth_val.as_str())],
            body,
            self.config.max_retries,
            true,
        )
        .await?;
        OpenAICompatibleProvider::parse_response(data)
    }
}

// Re-use the OpenAI-compatible request/response logic
// The CustomProvider delegates to the same OpenAI API format

#[async_trait]
impl Provider for CustomProvider {
    async fn chat(&self, messages: &[Message]) -> Result<ChatResponse, ProviderError> {
        self.send_chat_with_choice(messages, &[], false).await
    }

    async fn chat_with_tools(
        &self,
        messages: &[Message],
        tools: &[ToolDef],
    ) -> Result<ChatResponse, ProviderError> {
        self.send_chat_with_choice(messages, tools, false).await
    }

    async fn chat_without_tool_calls(
        &self,
        messages: &[Message],
        tools: &[ToolDef],
    ) -> Result<ChatResponse, ProviderError> {
        self.send_chat_with_choice(messages, tools, true).await
    }

    async fn chat_structured_json(
        &self,
        messages: &[Message],
        tools: &[ToolDef],
        schema_name: &str,
        schema: &serde_json::Value,
    ) -> Result<ChatResponse, ProviderError> {
        let rf = structured_response_format(
            &self.config.base_url,
            &self.config.model,
            schema_name,
            schema,
        );
        match self
            .send_chat_with_options(messages, tools, !tools.is_empty(), Some(rf))
            .await
        {
            Ok(resp) => Ok(resp),
            Err(err) if should_fallback_from_structured_output(&err) => {
                tracing::debug!(
                    model = %self.config.model,
                    reason = %err,
                    "custom provider rejected response_format; retrying without structured output constraint"
                );
                self.send_chat_with_options(messages, tools, !tools.is_empty(), None)
                    .await
            }
            Err(err) => Err(err),
        }
    }

    fn count_tokens(&self, text: &str) -> u64 {
        (text.len() / 4).max(1) as u64
    }

    fn model(&self) -> &str {
        &self.config.model
    }

    fn vendor(&self) -> &str {
        "custom"
    }
}

// =========================================================================
// Provider factory
// =========================================================================

/// Optional provider tuning parameters forwarded from [`TaskContract`].
#[derive(Debug, Clone, Default)]
pub struct ProviderOptions {
    pub max_output_tokens: Option<u32>,
    pub temperature: Option<f64>,
    pub prompt_caching: bool,
}

/// Create the right provider based on vendor configuration.
pub fn create_provider(
    vendor: &VendorConfig,
    model: &str,
    api_key: &str,
    timeout_secs: u64,
) -> Result<Box<dyn Provider>, ProviderError> {
    create_provider_with_options(
        vendor,
        model,
        api_key,
        timeout_secs,
        &ProviderOptions::default(),
    )
}

/// Create the right provider based on vendor configuration and tuning options.
pub fn create_provider_with_options(
    vendor: &VendorConfig,
    model: &str,
    api_key: &str,
    timeout_secs: u64,
    options: &ProviderOptions,
) -> Result<Box<dyn Provider>, ProviderError> {
    match vendor.vendor_type {
        VendorType::OpenAiCompatible => {
            let provider = OpenAICompatibleProvider::new(OpenAIProviderConfig {
                model: model.to_string(),
                api_key: api_key.to_string(),
                base_url: vendor.effective_base_url().to_string(),
                timeout_secs,
                max_tokens: options.max_output_tokens,
                temperature: options.temperature,
                ..Default::default()
            })?;
            Ok(Box::new(provider))
        }
        VendorType::AnthropicCompatible => {
            let provider = AnthropicProvider::new(AnthropicProviderConfig {
                model: model.to_string(),
                api_key: api_key.to_string(),
                base_url: vendor.effective_base_url().to_string(),
                timeout_secs,
                max_tokens: options
                    .max_output_tokens
                    .unwrap_or(DEFAULT_ANTHROPIC_MAX_TOKENS),
                temperature: options.temperature,
                prompt_caching: options.prompt_caching,
                ..Default::default()
            })?;
            Ok(Box::new(provider))
        }
        VendorType::Custom => {
            let provider = CustomProvider::new(CustomProviderConfig {
                model: model.to_string(),
                api_key: api_key.to_string(),
                base_url: vendor.effective_base_url().to_string(),
                auth_header: vendor.auth_header_name().to_string(),
                timeout_secs,
                max_tokens: options.max_output_tokens,
                temperature: options.temperature,
                ..Default::default()
            })?;
            Ok(Box::new(provider))
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
pub mod tests {
    use super::*;
    use wiremock::{matchers, Mock, MockServer, ResponseTemplate};

    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    #[test]
    fn test_is_context_overflow_err_matches_known_phrasings() {
        let cases = [
            "This model's maximum context length is 8192 tokens.",
            "invalid_request_error: context_length_exceeded",
            "Requested token count exceeds the maximum context window of 128k",
            "input is too long, reduce the length of the prompt",
            "prompt is too long",
            "this request exceeds the limit: too many tokens",
            "maximum token limit exceeded",
        ];
        for (i, text) in cases.iter().enumerate() {
            let err = ProviderError::BadRequest((*text).to_string());
            assert!(
                is_context_overflow_err(&err),
                "case {i} should match: {text}"
            );
        }
        // Non-overflow errors must not match.
        assert!(!is_context_overflow_err(&ProviderError::BadRequest(
            "Invalid model name".into()
        )));
        assert!(!is_context_overflow_err(&ProviderError::RateLimited(
            "slow down".into()
        )));
        assert!(!is_context_overflow_err(&ProviderError::Timeout(
            "took too long".into()
        )));
    }

    /// Mock provider for testing agent loop
    pub struct MockProvider {
        model: String,
        responses: Arc<Mutex<VecDeque<Result<ChatResponse, ProviderError>>>>,
        summary_responses: Arc<Mutex<VecDeque<Result<String, ProviderError>>>>,
        slow_responses: Arc<Mutex<VecDeque<Duration>>>,
    }

    impl MockProvider {
        pub fn new(model: &str) -> Self {
            Self {
                model: model.to_string(),
                responses: Arc::new(Mutex::new(VecDeque::new())),
                summary_responses: Arc::new(Mutex::new(VecDeque::new())),
                slow_responses: Arc::new(Mutex::new(VecDeque::new())),
            }
        }

        pub fn add_response(&mut self, response: ChatResponse) {
            self.responses.lock().unwrap().push_back(Ok(response));
        }

        /// Queue a provider error for the next `chat_with_tools` call.
        pub fn add_error_response(&mut self, err: ProviderError) {
            self.responses.lock().unwrap().push_back(Err(err));
        }

        /// Queue a response for a no-tool `chat` call (auto-compact summary).
        pub fn add_summary_response(&mut self, summary: Result<String, ProviderError>) {
            self.summary_responses.lock().unwrap().push_back(summary);
        }

        pub fn add_slow_response(&mut self, delay: Duration) {
            self.slow_responses.lock().unwrap().push_back(delay);
        }
    }

    #[async_trait]
    impl Provider for MockProvider {
        async fn chat(&self, _messages: &[Message]) -> Result<ChatResponse, ProviderError> {
            let delay = { self.slow_responses.lock().unwrap().pop_front() };
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
                return Err(ProviderError::Timeout("Simulated timeout".into()));
            }
            match self.summary_responses.lock().unwrap().pop_front() {
                Some(Ok(text)) => Ok(ChatResponse {
                    message: Message::new(Role::Assistant, text),
                    usage: Usage {
                        input_tokens: 100,
                        output_tokens: 50,
                        total_tokens: 150,
                    },
                    finish_reason: FinishReason::Stop,
                    tool_calls: None,
                }),
                Some(Err(e)) => Err(e),
                None => Err(ProviderError::ServerError(
                    "No more mock summary responses".into(),
                )),
            }
        }

        async fn chat_with_tools(
            &self,
            _messages: &[Message],
            _tools: &[ToolDef],
        ) -> Result<ChatResponse, ProviderError> {
            let delay = { self.slow_responses.lock().unwrap().pop_front() };
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
                return Err(ProviderError::Timeout("Simulated timeout".into()));
            }
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Err(ProviderError::ServerError(
                    "No more mock responses".into(),
                )))
        }

        fn count_tokens(&self, text: &str) -> u64 {
            (text.len() / 4).max(1) as u64
        }

        fn model(&self) -> &str {
            &self.model
        }

        fn vendor(&self) -> &str {
            "mock"
        }
    }

    #[tokio::test]
    async fn cost_cap_counts_anthropic_cache_tokens_once() {
        let data = serde_json::json!({"usage":{
            "input_tokens":11, "cache_read_input_tokens":7,
            "cache_creation_input_tokens":2, "output_tokens":5
        }});
        assert_eq!(response_usage(&data, true).unwrap().total_tokens, 16);
        ACTIVE_REQUEST.scope(crate::cost::test_request(crate::cost::test_budget(None)), async {
            let usage = response_usage(&data, true).unwrap();
            assert_eq!(usage.input_tokens, 20);
            assert_eq!(usage.total_tokens, 25);
            let openai = serde_json::json!({"usage":{
                "prompt_tokens":20, "completion_tokens":5, "prompt_tokens_details":{"cached_tokens":7}
            }});
            assert_eq!(response_usage(&openai, false).unwrap(), usage);
        }).await;
    }

    fn priced_task(vendor: &str, model: &str) -> crate::types::TaskContract {
        serde_json::from_value(serde_json::json!({
            "id": "test", "name": "review", "vendor":vendor, "model": model,
            "prompt_template": "Review", "token_budget": 8000, "max_cost_usd": 0.5,
            "timeout_secs": 30, "max_iterations": 4, "gating_rules": []
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn pricing_http_limits_and_settlement_use_the_right_provider() {
        for (vendor, model) in [
            ("openai", "gpt-5.4-mini"),
            ("openrouter", "openai/gpt-5.4-mini"),
        ] {
            let task = priced_task(vendor, model);
            let budget = Budget::new(&task).unwrap().unwrap();
            let server = MockServer::start().await;
            Mock::given(matchers::method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "choices": [{"message":{"content":"ok"},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":100000,"completion_tokens":10000,
                        "prompt_tokens_details":{"cached_tokens":40000},
                        "cost":0.55,"is_byok":false}
                })))
                .expect(1)
                .mount(&server)
                .await;
            // Keep the actual transport local while exercising the resolved pricing policy.
            let provider = OpenAICompatibleProvider::new(OpenAIProviderConfig {
                model: model.into(),
                base_url: server.uri(),
                max_tokens: Some(1024),
                ..Default::default()
            })
            .unwrap();
            let metered = MeteredProvider::new(&provider, budget.clone());
            metered
                .chat(&[Message::new(Role::User, "review")])
                .await
                .unwrap();
            let body: serde_json::Value = server.received_requests().await.unwrap()[0]
                .body_json()
                .unwrap();
            if vendor == "openai" {
                assert_eq!(body["max_completion_tokens"], 1024);
                assert!(body.get("max_tokens").is_none());
                assert!(body.get("provider").is_none());
                // 60k at 0.75 + 40k at 0.075 + 10k at 4.50, per million.
                assert_eq!(budget.spent(), 0.093);
                assert_eq!(budget.stopped(), None);
            } else {
                assert_eq!(body["max_tokens"], 1024);
                assert_eq!(
                    body["provider"]["max_price"],
                    serde_json::json!({
                        "prompt":0.75, "completion":4.5, "request":0
                    })
                );
                assert_eq!(budget.spent(), 0.55);
                assert!(matches!(
                    metered.chat(&[]).await,
                    Err(ProviderError::CostCap)
                ));
            }
        }
    }

    #[tokio::test]
    async fn pricing_requires_a_known_openrouter_charge_unless_manually_priced() {
        let model = "openai/gpt-5.4-mini";
        let mut task = priced_task("openrouter", model);
        let reply = |cost: serde_json::Value, byok: bool| async move {
            OpenAICompatibleProvider::parse_response(serde_json::json!({
                "choices":[{"message":{"content":"ok"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":100000,"completion_tokens":10000,
                    "cost":cost,"is_byok":byok}
            }))
        };
        for (cost, byok) in [
            (serde_json::Value::Null, false),
            (serde_json::json!(-1), false),
            (serde_json::json!("0.01"), false),
            (serde_json::json!(0.01), true),
        ] {
            let budget = Budget::new(&task).unwrap().unwrap();
            assert!(matches!(
                budget.call(model, &[], &[], reply(cost, byok)).await,
                Err(ProviderError::CostUnknown)
            ));
            assert_eq!(
                budget.stopped(),
                Some(crate::types::IncompleteReason::CostUnknown)
            );
        }
        task.pricing.insert(
            model.into(),
            crate::types::ModelPrice {
                input_per_million: 1.0,
                output_per_million: 2.0,
            },
        );
        let budget = Budget::new(&task).unwrap().unwrap();
        budget
            .call(model, &[], &[], reply(serde_json::json!(0.99), true))
            .await
            .unwrap();
        assert_eq!(budget.spent(), 0.12);
    }

    #[tokio::test]
    async fn pricing_anthropic_uses_the_combined_prompt_for_tiers_and_splits_cache_writes() {
        let model = "claude-haiku-5-5";
        let task = priced_task("anthropic", model);
        let budget = Budget::new(&task).unwrap().unwrap();
        let reply = |input| async move {
            AnthropicProvider::parse_response(&serde_json::json!({
                "content":[{"type":"text","text":"ok"}],
                "usage":{"input_tokens":input, "output_tokens":1000,
                    "cache_read_input_tokens":50000,"cache_creation_input_tokens":30000,
                    "cache_creation":{"ephemeral_5m_input_tokens":20000,"ephemeral_1h_input_tokens":10000}}
            }))
        };
        let response = budget.call(model, &[], &[], reply(20000)).await.unwrap();
        assert_eq!(response.usage.input_tokens, 100000);
        // 20k ordinary + 50k read + 20k short + 10k long + 1k output.
        assert_eq!(budget.spent(), 0.0075);
        budget.call(model, &[], &[], reply(20001)).await.unwrap();
        assert_eq!(budget.spent(), 0.0450005);
    }

    #[tokio::test]
    async fn pricing_rejects_bad_cache_totals_and_keeps_parallel_charges_separate() {
        let task = priced_task("openai", "gpt-5.4-mini");
        let budget = Budget::new(&task).unwrap().unwrap();
        let other = budget.for_vendor(&VendorConfig::from_name("openrouter"));
        let reply = |read| async move {
            tokio::task::yield_now().await;
            OpenAICompatibleProvider::parse_response(serde_json::json!({
                "choices":[{"message":{"content":"ok"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":100000,"completion_tokens":10000, "cost":0.01,
                    "prompt_tokens_details":{"cached_tokens":read}}
            }))
        };
        let (direct, routed) = tokio::join!(
            budget.call(&task.model, &[], &[], reply(0)),
            other.call("openai/gpt-5.4-mini", &[], &[], reply(0)),
        );
        direct.unwrap();
        routed.unwrap();
        assert_eq!(budget.spent(), 0.13);
        assert!(matches!(
            budget.call(&task.model, &[], &[], reply(100001)).await,
            Err(ProviderError::CostUnknown)
        ));
        assert_eq!(budget.spent(), 0.13);
    }

    #[tokio::test]
    async fn test_simple_chat() {
        let mock_server = MockServer::start().await;

        Mock::given(matchers::method("POST"))
            .and(matchers::path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "chatcmpl-123",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": "Hello! How can I help?"
                    },
                    "finish_reason": "stop"
                }],
                "usage": {
                    "prompt_tokens": 10,
                    "completion_tokens": 5,
                    "total_tokens": 15
                }
            })))
            .mount(&mock_server)
            .await;

        let provider = OpenAICompatibleProvider::new(OpenAIProviderConfig {
            base_url: mock_server.uri(),
            api_key: "sk-test".into(),
            model: "gpt-4o".into(),
            ..Default::default()
        })
        .unwrap();

        let response = provider
            .chat(&[Message::new(Role::User, "Hi")])
            .await
            .unwrap();

        assert_eq!(response.message.content, "Hello! How can I help?");
        assert_eq!(response.finish_reason, FinishReason::Stop);
        assert_eq!(response.usage.input_tokens, 10);
    }

    #[tokio::test]
    async fn test_tool_calling() {
        let mock_server = MockServer::start().await;

        Mock::given(matchers::method("POST"))
            .and(matchers::path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "chatcmpl-456",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call_abc123",
                            "type": "function",
                            "function": {
                                "name": "git_diff",
                                "arguments": "{\"base\": \"HEAD~1\"}"
                            }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }],
                "usage": {
                    "prompt_tokens": 50,
                    "completion_tokens": 10,
                    "total_tokens": 60
                }
            })))
            .mount(&mock_server)
            .await;

        let provider = OpenAICompatibleProvider::new(OpenAIProviderConfig {
            base_url: mock_server.uri(),
            api_key: "sk-test".into(),
            ..Default::default()
        })
        .unwrap();

        let tools = vec![ToolDef {
            name: "git_diff".into(),
            description: "Get git diff".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "base": {"type": "string"}
                }
            }),
        }];

        let response = provider
            .chat_with_tools(&[Message::new(Role::User, "Review diff")], &tools)
            .await
            .unwrap();

        assert_eq!(response.finish_reason, FinishReason::ToolCalls);
        let calls = response.tool_calls.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "git_diff");
    }

    #[tokio::test]
    async fn test_retry_on_429() {
        let mock_server = MockServer::start().await;

        // First call: 429, subsequent calls: 200
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/chat/completions"))
            .respond_with(ResponseTemplate::new(429))
            .up_to_n_times(2)
            .mount(&mock_server)
            .await;

        Mock::given(matchers::method("POST"))
            .and(matchers::path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "OK after retry"},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            })))
            .mount(&mock_server)
            .await;

        let provider = OpenAICompatibleProvider::new(OpenAIProviderConfig {
            base_url: mock_server.uri(),
            api_key: "sk-test".into(),
            max_retries: 3,
            ..Default::default()
        })
        .unwrap();

        let response = provider
            .chat(&[Message::new(Role::User, "Hi")])
            .await
            .unwrap();

        assert_eq!(response.message.content, "OK after retry");
    }

    #[tokio::test]
    async fn test_retry_on_500_then_success() {
        let mock_server = MockServer::start().await;

        // First call: 500, subsequent calls: 200
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/chat/completions"))
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(1)
            .mount(&mock_server)
            .await;

        Mock::given(matchers::method("POST"))
            .and(matchers::path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "OK after server error"},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            })))
            .mount(&mock_server)
            .await;

        let provider = OpenAICompatibleProvider::new(OpenAIProviderConfig {
            base_url: mock_server.uri(),
            api_key: "sk-test".into(),
            ..Default::default()
        })
        .unwrap();

        let response = provider
            .chat(&[Message::new(Role::User, "Hi")])
            .await
            .unwrap();

        assert_eq!(response.message.content, "OK after server error");
    }

    #[tokio::test]
    async fn retry_interrupted_success_body_and_truncated_json() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            // First the socket closes mid-body. The second body is delivered
            // in full over HTTP but ends in the middle of a JSON document.
            for (length, body) in [(100, b"{".as_slice()), (1, b"{"), (2, b"{}")] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n{}") {
                    let mut buf = [0; 1024];
                    let n = socket.read(&mut buf).await.unwrap();
                    assert!(n > 0);
                    request.extend_from_slice(&buf[..n]);
                }
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
                );
                socket.write_all(header.as_bytes()).await.unwrap();
                socket.write_all(body).await.unwrap();
                socket.shutdown().await.unwrap();
            }
        });
        let result =
            send_json_with_retry(&Client::new(), &url, &[], serde_json::json!({}), 2, false)
                .await
                .unwrap();
        assert_eq!(result, serde_json::json!({}));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn retry_only_truncated_json_within_configured_limit() {
        for (body, expected_requests) in [("{", 3), ("{!}", 1)] {
            let server = MockServer::start().await;
            Mock::given(matchers::method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .expect(expected_requests)
                .mount(&server)
                .await;
            let err = send_json_with_retry(
                &Client::new(),
                &server.uri(),
                &[],
                serde_json::json!({}),
                2,
                false,
            )
            .await
            .unwrap_err();
            assert!(matches!(err, ProviderError::JsonError(_)));
            server.verify().await;
        }
    }

    #[tokio::test]
    async fn test_retry_429_exhausted() {
        let mock_server = MockServer::start().await;

        // Always 429: 1 initial request + 2 retries = 3 requests total.
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/chat/completions"))
            .respond_with(ResponseTemplate::new(429))
            .expect(3)
            .mount(&mock_server)
            .await;

        let provider = OpenAICompatibleProvider::new(OpenAIProviderConfig {
            base_url: mock_server.uri(),
            api_key: "sk-test".into(),
            max_retries: 2,
            ..Default::default()
        })
        .unwrap();

        let result = provider.chat(&[Message::new(Role::User, "Hi")]).await;

        assert!(matches!(result, Err(ProviderError::RateLimited(_))));
    }

    #[tokio::test]
    async fn test_no_retry_on_400() {
        let mock_server = MockServer::start().await;

        // 400 is not retryable: exactly one request.
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/chat/completions"))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad request"))
            .expect(1)
            .mount(&mock_server)
            .await;

        let provider = OpenAICompatibleProvider::new(OpenAIProviderConfig {
            base_url: mock_server.uri(),
            api_key: "sk-test".into(),
            ..Default::default()
        })
        .unwrap();

        let result = provider.chat(&[Message::new(Role::User, "Hi")]).await;

        assert!(matches!(result, Err(ProviderError::BadRequest(_))));
    }

    #[tokio::test]
    async fn test_retry_after_header_still_succeeds() {
        let mock_server = MockServer::start().await;

        // First call: 429 with a Retry-After hint, subsequent calls: 200
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/chat/completions"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
            .up_to_n_times(1)
            .mount(&mock_server)
            .await;

        Mock::given(matchers::method("POST"))
            .and(matchers::path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "OK after retry-after"},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            })))
            .mount(&mock_server)
            .await;

        let provider = OpenAICompatibleProvider::new(OpenAIProviderConfig {
            base_url: mock_server.uri(),
            api_key: "sk-test".into(),
            ..Default::default()
        })
        .unwrap();

        let response = provider
            .chat(&[Message::new(Role::User, "Hi")])
            .await
            .unwrap();

        assert_eq!(response.message.content, "OK after retry-after");
    }

    #[tokio::test]
    async fn test_no_retry_on_401() {
        let mock_server = MockServer::start().await;

        Mock::given(matchers::method("POST"))
            .and(matchers::path("/chat/completions"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&mock_server)
            .await;

        let provider = OpenAICompatibleProvider::new(OpenAIProviderConfig {
            base_url: mock_server.uri(),
            api_key: "sk-wrong".into(),
            ..Default::default()
        })
        .unwrap();

        let result = provider.chat(&[Message::new(Role::User, "Hi")]).await;

        assert!(matches!(result, Err(ProviderError::AuthError(_))));
    }

    #[test]
    fn test_count_tokens() {
        let provider = OpenAICompatibleProvider::new(OpenAIProviderConfig {
            api_key: "sk-test".into(),
            ..Default::default()
        })
        .unwrap();

        let count = provider.count_tokens("Hello, world!");
        assert!(count > 0, "Token count should be > 0");
    }

    #[tokio::test]
    async fn test_anthropic_simple_chat() {
        let mock_server = MockServer::start().await;

        Mock::given(matchers::method("POST"))
            .and(matchers::path("/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "msg_123",
                "type": "message",
                "role": "assistant",
                "content": [
                    {"type": "text", "text": "Hello! How can I help?"}
                ],
                "model": "claude-sonnet-4-20250514",
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 10, "output_tokens": 5}
            })))
            .mount(&mock_server)
            .await;

        let provider = AnthropicProvider::new(AnthropicProviderConfig {
            base_url: mock_server.uri(),
            api_key: "sk-ant-test".into(),
            model: "claude-sonnet-4-20250514".into(),
            ..Default::default()
        })
        .unwrap();

        let response = provider
            .chat(&[Message::new(Role::User, "Hi")])
            .await
            .unwrap();

        assert_eq!(response.message.content, "Hello! How can I help?");
        assert_eq!(response.finish_reason, FinishReason::Stop);
    }

    #[tokio::test]
    async fn test_anthropic_tool_use() {
        let mock_server = MockServer::start().await;

        Mock::given(matchers::method("POST"))
            .and(matchers::path("/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "msg_456",
                "type": "message",
                "role": "assistant",
                "content": [
                    {
                        "type": "tool_use",
                        "id": "toolu_01",
                        "name": "read_file",
                        "input": {"path": "src/main.rs"}
                    }
                ],
                "model": "claude-sonnet-4-20250514",
                "stop_reason": "tool_use",
                "usage": {"input_tokens": 50, "output_tokens": 20}
            })))
            .mount(&mock_server)
            .await;

        let provider = AnthropicProvider::new(AnthropicProviderConfig {
            base_url: mock_server.uri(),
            api_key: "sk-ant-test".into(),
            ..Default::default()
        })
        .unwrap();

        let tools = vec![ToolDef {
            name: "read_file".into(),
            description: "Read a file".into(),
            parameters: serde_json::json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        }];

        let response = provider
            .chat_with_tools(&[Message::new(Role::User, "Read main.rs")], &tools)
            .await
            .unwrap();

        assert_eq!(response.finish_reason, FinishReason::ToolCalls);
        let calls = response.tool_calls.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "read_file");
    }

    #[test]
    fn test_anthropic_tool_round_trip_uses_structured_calls_and_result_ids() {
        let messages = vec![
            Message::new(Role::System, "Review the code"),
            Message::new(Role::User, "Inspect two files"),
            Message {
                role: Role::Assistant,
                content: "Checking both files".into(),
                reasoning_content: None,
                reasoning_details: None,
                tool_call_id: None,
                tool_calls: Some(vec![
                    ToolCall::new("toolu_a", "read_file", serde_json::json!({"path": "a.rs"})),
                    ToolCall::new("toolu_b", "read_file", serde_json::json!({"path": "b.rs"})),
                ]),
            },
            Message::with_tool_call(Role::Tool, "contents of a", "toolu_a".into()),
            Message::with_tool_call(Role::Tool, "contents of b", "toolu_b".into()),
        ];

        let converted = AnthropicProvider::convert_messages_to_anthropic(&messages);
        assert_eq!(converted.len(), 3);
        assert_eq!(converted[1]["content"][0]["text"], "Checking both files");
        assert_eq!(converted[1]["content"][1]["id"], "toolu_a");
        assert_eq!(converted[1]["content"][1]["type"], "tool_use");
        assert_eq!(converted[1]["content"][2]["id"], "toolu_b");

        let results = converted[2]["content"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["tool_use_id"], "toolu_a");
        assert_eq!(results[1]["tool_use_id"], "toolu_b");
        assert_eq!(results[0]["content"], "contents of a");
        assert_eq!(results[1]["content"], "contents of b");
    }

    #[tokio::test]
    async fn test_anthropic_tool_follow_up_request_matches_api_contract() {
        let mock_server = MockServer::start().await;
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/v1/messages"))
            .and(matchers::body_json(serde_json::json!({
                "model": "claude-sonnet-5-5",
                "max_tokens": DEFAULT_ANTHROPIC_MAX_TOKENS,
                "system": "Review the code",
                "messages": [
                    {"role": "user", "content": "Inspect a.rs"},
                    {"role": "assistant", "content": [
                        {"type": "text", "text": "Checking the file"},
                        {"type": "tool_use", "id": "toolu_a", "name": "read_file",
                         "input": {"path": "a.rs"}}
                    ]},
                    {"role": "user", "content": [{
                        "type": "tool_result", "tool_use_id": "toolu_a",
                        "content": "contents of a"
                    }]}
                ],
                "tools": []
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "content": [{"type": "text", "text": "{\"findings\":[]}"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 20, "output_tokens": 4}
            })))
            .mount(&mock_server)
            .await;

        let provider = AnthropicProvider::new(AnthropicProviderConfig {
            base_url: mock_server.uri(),
            api_key: "sk-ant-test".into(),
            model: "claude-sonnet-5-5".into(),
            ..Default::default()
        })
        .unwrap();
        let messages = vec![
            Message::new(Role::System, "Review the code"),
            Message::new(Role::User, "Inspect a.rs"),
            Message {
                role: Role::Assistant,
                content: "Checking the file".into(),
                reasoning_content: None,
                reasoning_details: None,
                tool_call_id: None,
                tool_calls: Some(vec![ToolCall::new(
                    "toolu_a",
                    "read_file",
                    serde_json::json!({"path": "a.rs"}),
                )]),
            },
            Message::with_tool_call(Role::Tool, "contents of a", "toolu_a".into()),
        ];

        let response = provider.chat_with_tools(&messages, &[]).await.unwrap();
        assert_eq!(response.finish_reason, FinishReason::Stop);
        assert_eq!(response.message.content, "{\"findings\":[]}");
    }

    #[test]
    fn test_create_provider_openai() {
        let vendor = VendorConfig::openai();
        let provider = create_provider(&vendor, "gpt-4o", "sk-test", 60).unwrap();
        assert_eq!(provider.model(), "gpt-4o");
        assert_eq!(provider.vendor(), "openai");
    }

    #[test]
    fn test_create_provider_anthropic() {
        let vendor = VendorConfig::anthropic();
        let provider =
            create_provider(&vendor, "claude-sonnet-4-20250514", "sk-ant-test", 60).unwrap();
        assert_eq!(provider.model(), "claude-sonnet-4-20250514");
        assert_eq!(provider.vendor(), "anthropic");
    }

    #[test]
    fn test_create_provider_custom() {
        let vendor = VendorConfig {
            vendor_type: VendorType::Custom,
            base_url: Some("https://llm.internal/v1".into()),
            auth_header: Some("X-API-Key".into()),
            api_key_env: None,
        };
        let provider = create_provider(&vendor, "internal-model", "my-key", 60).unwrap();
        assert_eq!(provider.model(), "internal-model");
        assert_eq!(provider.vendor(), "custom");
    }

    // --- build_request_body tests ---

    fn make_provider() -> OpenAICompatibleProvider {
        OpenAICompatibleProvider::new(OpenAIProviderConfig {
            base_url: "https://api.example.com/v1".into(),
            api_key: "sk-test".into(),
            ..Default::default()
        })
        .unwrap()
    }

    #[test]
    fn test_build_body_includes_tool_call_id_for_tool_messages() {
        let provider = make_provider();
        let messages = vec![
            Message::new(Role::User, "run the tool"),
            Message::new(Role::Assistant, "calling tool"),
            Message::with_tool_call(Role::Tool, "tool result", "call_abc123".into()),
        ];
        let body = provider.build_request_body(&messages, None);
        let body_str = serde_json::to_string(&body).unwrap();
        assert!(
            body_str.contains("call_abc123"),
            "tool_call_id should be in request: {body_str}"
        );
        assert!(
            body_str.contains("tool_call_id"),
            "missing tool_call_id field"
        );
    }

    #[test]
    fn test_build_body_omits_tool_call_id_for_non_tool_messages() {
        let provider = make_provider();
        let messages = vec![
            Message::new(Role::System, "You are a helpful assistant."),
            Message::new(Role::User, "Hello"),
        ];
        let body = provider.build_request_body(&messages, None);
        let body_str = serde_json::to_string(&body).unwrap();
        assert!(
            !body_str.contains("tool_call_id"),
            "non-tool messages should not have tool_call_id"
        );
    }

    #[test]
    fn test_build_body_multi_turn_tool_call_round_trip() {
        let provider = make_provider();
        let messages = vec![
            Message::new(Role::System, "You have tools."),
            Message::new(Role::User, "Check the code"),
            Message::new(Role::Assistant, "Let me check"),
            Message::with_tool_call(Role::Tool, "diff output here", "call_1".into()),
            Message::new(Role::Assistant, "I see changes"),
            Message::with_tool_call(Role::Tool, "grep results", "call_2".into()),
            Message::new(Role::Assistant, "All done"),
        ];
        let body = provider.build_request_body(&messages, None);
        let body_str = serde_json::to_string(&body).unwrap();

        let parsed: serde_json::Value = serde_json::from_str(&body_str).unwrap();
        let msgs = parsed["messages"].as_array().unwrap();

        // Check tool messages have tool_call_id
        let tool_msg_1 = &msgs[3];
        assert_eq!(tool_msg_1["tool_call_id"], "call_1");
        assert_eq!(tool_msg_1["role"], "tool");

        let tool_msg_2 = &msgs[5];
        assert_eq!(tool_msg_2["tool_call_id"], "call_2");
        assert_eq!(tool_msg_2["role"], "tool");

        // Check non-tool messages do NOT have tool_call_id
        let user_msg = &msgs[1];
        assert_eq!(user_msg["role"], "user");
        assert!(user_msg.get("tool_call_id").is_none());
    }

    #[test]
    fn test_anthropic_merges_consecutive_user_and_tool_messages() {
        let messages = vec![
            Message::new(Role::System, "sys"),
            Message::new(Role::User, "preflight summary"),
            Message::new(Role::User, "review prompt"),
            Message {
                role: Role::Assistant,
                content: String::new(),
                reasoning_content: None,
                reasoning_details: None,
                tool_call_id: None,
                tool_calls: Some(vec![ToolCall::new(
                    "toolu_1",
                    "grep",
                    serde_json::json!({"pattern": "foo"}),
                )]),
            },
            Message::with_tool_call(Role::Tool, "match line 1", "toolu_1".into()),
            Message::new(Role::User, "repeat reminder"),
        ];

        let converted = AnthropicProvider::convert_messages_to_anthropic(&messages);
        assert_eq!(converted.len(), 3);
        assert_eq!(converted[0]["role"], "user");
        let first_blocks = converted[0]["content"].as_array().unwrap();
        assert_eq!(first_blocks.len(), 2);
        assert_eq!(first_blocks[0]["text"], "preflight summary");
        assert_eq!(first_blocks[1]["text"], "review prompt");

        assert_eq!(converted[1]["role"], "assistant");

        assert_eq!(converted[2]["role"], "user");
        let last_blocks = converted[2]["content"].as_array().unwrap();
        assert_eq!(last_blocks.len(), 2);
        assert_eq!(last_blocks[0]["type"], "tool_result");
        assert_eq!(last_blocks[0]["tool_use_id"], "toolu_1");
        assert_eq!(last_blocks[1]["type"], "text");
        assert_eq!(last_blocks[1]["text"], "repeat reminder");
    }

    #[test]
    fn test_openai_build_body_forwards_max_tokens_and_temperature() {
        let provider = OpenAICompatibleProvider::new(OpenAIProviderConfig {
            base_url: "https://api.example.com/v1".into(),
            api_key: "sk-test".into(),
            max_tokens: Some(8192),
            temperature: Some(0.0),
            ..Default::default()
        })
        .unwrap();
        let body = provider.build_request_body(&[Message::new(Role::User, "hi")], None);
        assert_eq!(body["max_tokens"], 8192);
        assert_eq!(body["temperature"], 0.0);
    }

    #[test]
    fn test_openai_serialize_preserves_assistant_content_with_tool_calls() {
        let messages = vec![
            Message {
                role: Role::Assistant,
                content: "Inspecting suspicious SQL query".into(),
                reasoning_content: None,
                reasoning_details: None,
                tool_call_id: None,
                tool_calls: Some(vec![ToolCall::new(
                    "call_1",
                    "read_file",
                    serde_json::json!({"path": "db.rs"}),
                )]),
            },
            Message {
                role: Role::Assistant,
                content: String::new(),
                reasoning_content: None,
                reasoning_details: None,
                tool_call_id: None,
                tool_calls: Some(vec![ToolCall::new(
                    "call_2",
                    "grep",
                    serde_json::json!({"pattern": "SELECT"}),
                )]),
            },
        ];
        let serialized = serialize_messages_openai(&messages);
        assert_eq!(serialized[0]["content"], "Inspecting suspicious SQL query");
        assert!(serialized[1]["content"].is_null());
    }

    #[test]
    fn test_anthropic_prompt_caching_marks_system_and_last_tool() {
        let provider = AnthropicProvider::new(AnthropicProviderConfig {
            base_url: "https://api.anthropic.com".into(),
            api_key: "sk-ant-test".into(),
            prompt_caching: true,
            ..Default::default()
        })
        .unwrap();

        let tools = vec![
            ToolDef {
                name: "read_file".into(),
                description: "Read file".into(),
                parameters: serde_json::json!({"type": "object"}),
            },
            ToolDef {
                name: "grep".into(),
                description: "Search".into(),
                parameters: serde_json::json!({"type": "object"}),
            },
        ];
        let body = provider.build_request_body(
            &[
                Message::new(Role::System, "You are a reviewer."),
                Message::new(Role::User, "Review"),
            ],
            Some(&tools),
        );

        let sys_blocks = body["system"].as_array().unwrap();
        assert_eq!(sys_blocks.len(), 1);
        assert_eq!(sys_blocks[0]["type"], "text");
        assert_eq!(sys_blocks[0]["cache_control"]["type"], "ephemeral");

        let tool_defs = body["tools"].as_array().unwrap();
        assert_eq!(tool_defs.len(), 2);
        assert!(tool_defs[0].get("cache_control").is_none());
        assert_eq!(tool_defs[1]["cache_control"]["type"], "ephemeral");
    }

    #[test]
    fn test_openai_build_body_with_choice_disables_tool_calls_safely() {
        let provider = make_provider();
        let tools = vec![ToolDef {
            name: "read_file".into(),
            description: "Read file".into(),
            parameters: serde_json::json!({"type": "object"}),
        }];
        let with_tools = provider.build_request_body_with_choice(
            &[Message::new(Role::User, "wrap up")],
            Some(&tools),
            true,
        );
        assert_eq!(with_tools["tool_choice"], "none");
        assert_eq!(with_tools["tools"].as_array().unwrap().len(), 1);

        // When no tools exist, neither `tools` nor `tool_choice` is emitted
        // (OpenAI rejects `tool_choice` when `tools` is absent).
        let without_tools = provider.build_request_body_with_choice(
            &[Message::new(Role::User, "wrap up")],
            Some(&[]),
            true,
        );
        assert!(without_tools.get("tools").is_none());
        assert!(without_tools.get("tool_choice").is_none());
    }

    #[test]
    fn test_reasoning_content_round_trip_with_tool_calls() {
        let mut response = OpenAICompatibleProvider::parse_response(serde_json::json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Checking the selected file.",
                    "reasoning_content": "Synthetic provider state for the next tool turn.",
                    "tool_calls": [{
                        "id": "read-1", "type": "function",
                        "function": {"name": "read_file", "arguments": "{\"path\":\"fixture.ts\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }))
        .unwrap();
        response.message.tool_calls = response.tool_calls;
        let messages = serialize_messages_openai(&[response.message]);
        assert_eq!(
            messages[0]["reasoning_content"],
            "Synthetic provider state for the next tool turn."
        );
        assert_eq!(messages[0]["content"], "Checking the selected file.");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "read-1");
    }

    #[test]
    fn test_openrouter_reasoning_details_and_gemini_extra_content_round_trip() {
        let details = serde_json::json!([
            {
                "type": "reasoning.text",
                "text": "Let me inspect src/auth.rs.",
                "index": 0
            },
            {
                "type": "reasoning.encrypted",
                "data": "encrypted_thought_sig_abc",
                "format": "google-gemini-v1",
                "index": 0
            }
        ]);
        let extra = serde_json::json!({
            "google": { "thought_signature": "direct_gemini_thought_sig_xyz" }
        });
        let mut response = OpenAICompatibleProvider::parse_response(serde_json::json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "reasoning": "Let me inspect src/auth.rs.",
                    "reasoning_details": details,
                    "tool_calls": [{
                        "id": "call_gem_1",
                        "type": "function",
                        "function": {
                            "name": "read_file",
                            "arguments": "{\"path\":\"src/auth.rs\"}"
                        },
                        "extra_content": extra
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 30, "completion_tokens": 12, "total_tokens": 42}
        }))
        .unwrap();

        assert_eq!(response.message.reasoning_details, Some(details.clone()));
        assert!(
            response.message.reasoning_content.is_none(),
            "when reasoning_details is present without reasoning_content, avoid duplicating plain reasoning"
        );
        assert_eq!(
            response.tool_calls.as_ref().unwrap()[0].extra_content,
            Some(extra.clone())
        );

        response.message.tool_calls = response.tool_calls;
        let serialized = serialize_messages_openai(&[response.message]);
        assert_eq!(serialized[0]["reasoning_details"], details);
        assert!(serialized[0].get("reasoning_content").is_none());
        assert_eq!(
            serialized[0]["tool_calls"][0]["extra_content"], extra,
            "direct Gemini thought_signature on tool_calls must survive round-trip"
        );
    }

    #[test]
    fn test_anthropic_thinking_and_redacted_thinking_blocks_round_trip() {
        let raw_response = serde_json::json!({
            "content": [
                {
                    "type": "thinking",
                    "thinking": "Checking SQL parameter binding...",
                    "signature": "anth_sig_001"
                },
                {
                    "type": "redacted_thinking",
                    "data": "redacted_blob_002"
                },
                {
                    "type": "text",
                    "text": "Reading src/db.rs"
                },
                {
                    "type": "tool_use",
                    "id": "toolu_think_1",
                    "name": "read_file",
                    "input": {"path": "src/db.rs"}
                }
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 40, "output_tokens": 25}
        });

        let mut parsed = AnthropicProvider::parse_response(&raw_response).unwrap();
        parsed.message.tool_calls = parsed.tool_calls;

        let messages = vec![
            Message::new(Role::User, "Audit src/db.rs"),
            parsed.message,
            Message::with_tool_call(Role::Tool, "fn ok() {}", "toolu_think_1".into()),
        ];
        let converted = AnthropicProvider::convert_messages_to_anthropic(&messages);
        let assistant_blocks = converted[1]["content"].as_array().unwrap();
        assert_eq!(assistant_blocks.len(), 4);
        assert_eq!(assistant_blocks[0]["type"], "thinking");
        assert_eq!(assistant_blocks[0]["signature"], "anth_sig_001");
        assert_eq!(assistant_blocks[1]["type"], "redacted_thinking");
        assert_eq!(assistant_blocks[1]["data"], "redacted_blob_002");
        assert_eq!(assistant_blocks[2]["type"], "text");
        assert_eq!(assistant_blocks[3]["type"], "tool_use");
    }

    #[test]
    fn test_structured_response_format_selects_schema_or_json_object() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {"findings": {"type": "array"}},
            "required": ["findings"],
            "additionalProperties": false
        });
        let openai_rf = structured_response_format(
            "https://api.openai.com/v1",
            "gpt-5.4-mini",
            "clausura_findings",
            &schema,
        );
        assert_eq!(openai_rf["type"], "json_schema");
        assert_eq!(openai_rf["json_schema"]["name"], "clausura_findings");
        assert_eq!(openai_rf["json_schema"]["strict"], true);

        let gemini_rf = structured_response_format(
            "https://generativelanguage.googleapis.com/v1beta/openai",
            "gemini-3.8-flash",
            "clausura_findings",
            &schema,
        );
        assert_eq!(gemini_rf["type"], "json_schema");

        let deepseek_rf = structured_response_format(
            "https://api.deepseek.com/v1",
            "deepseek-flash",
            "clausura_findings",
            &schema,
        );
        assert_eq!(deepseek_rf, serde_json::json!({"type": "json_object"}));

        let openrouter_ds_rf = structured_response_format(
            "https://openrouter.ai/api/v1",
            "deepseek/deepseek-v4-pro",
            "clausura_findings",
            &schema,
        );
        assert_eq!(openrouter_ds_rf, serde_json::json!({"type": "json_object"}));
    }

    #[tokio::test]
    async fn test_chat_structured_json_falls_back_on_http_400_including_under_budget() {
        let server = MockServer::start().await;
        // Reject requests carrying `response_format` with HTTP 400.
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/chat/completions"))
            .and(matchers::body_string_contains("\"response_format\""))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": {"message": "response_format json_schema is not supported by this model"}
            })))
            .expect(1)
            .mount(&server)
            .await;

        // Succeed on the automatic fallback without `response_format`.
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{
                    "message": {"role": "assistant", "content": "{\"findings\":[]}"},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 120, "completion_tokens": 8, "total_tokens": 128}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let inner = OpenAICompatibleProvider::new(OpenAIProviderConfig {
            base_url: server.uri(),
            api_key: "sk-test".into(),
            model: "gpt-5.4-mini".into(),
            ..Default::default()
        })
        .unwrap();

        let mut task = priced_task("openai", "gpt-5.4-mini");
        task.pricing.insert(
            "gpt-5.4-mini".into(),
            crate::types::ModelPrice {
                input_per_million: 1.0,
                output_per_million: 2.0,
            },
        );
        let budget = Budget::new(&task).unwrap().unwrap();
        let metered = MeteredProvider::new(&inner, budget.clone());

        let schema = serde_json::json!({
            "type": "object",
            "properties": {"findings": {"type": "array"}},
            "required": ["findings"],
            "additionalProperties": false
        });
        let resp = metered
            .chat_structured_json(
                &[Message::new(Role::User, "Return JSON findings")],
                &[],
                "clausura_findings",
                &schema,
            )
            .await
            .unwrap();
        assert_eq!(resp.message.content, "{\"findings\":[]}");
        assert!(budget.stopped().is_none());
        assert!(budget.spent() > 0.0);
    }

    #[test]
    fn test_anthropic_interleaved_thinking_preserves_exact_block_order() {
        let raw_response = serde_json::json!({
            "content": [
                {"type": "thinking", "thinking": "first thought", "signature": "sig_1"},
                {"type": "text", "text": "Checking file A"},
                {"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {"path": "a.rs"}},
                {"type": "thinking", "thinking": "second thought", "signature": "sig_2"},
                {"type": "tool_use", "id": "toolu_2", "name": "read_file", "input": {"path": "b.rs"}}
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 30, "output_tokens": 20}
        });
        let mut parsed = AnthropicProvider::parse_response(&raw_response).unwrap();
        // Before attaching `tool_calls` (e.g. cost-capped stop before tool execution),
        // unexecuted `tool_use` blocks must NOT be replayed on resume.
        let unexecuted = AnthropicProvider::convert_messages_to_anthropic(&[
            Message::new(Role::User, "Audit"),
            parsed.message.clone(),
        ]);
        let unexec_blocks = unexecuted[1]["content"].as_array().unwrap();
        assert_eq!(unexec_blocks.len(), 3);
        assert!(unexec_blocks.iter().all(|b| b["type"] != "tool_use"));

        parsed.message.tool_calls = parsed.tool_calls;

        let converted = AnthropicProvider::convert_messages_to_anthropic(&[
            Message::new(Role::User, "Audit"),
            parsed.message,
        ]);
        let blocks = converted[1]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 5);
        assert_eq!(blocks[0]["type"], "thinking");
        assert_eq!(blocks[1]["type"], "text");
        assert_eq!(blocks[2]["type"], "tool_use");
        assert_eq!(blocks[3]["type"], "thinking");
        assert_eq!(blocks[3]["signature"], "sig_2");
        assert_eq!(blocks[4]["type"], "tool_use");
    }

    #[test]
    fn test_should_fallback_from_structured_output_rejects_malformed_200_and_404() {
        assert!(should_fallback_from_structured_output(
            &ProviderError::BadRequest(
                "HTTP 400 Bad Request: response_format json_schema is not supported".into()
            )
        ));
        assert!(!should_fallback_from_structured_output(
            &ProviderError::BadRequest("Missing choices[0]".into())
        ));
        assert!(!should_fallback_from_structured_output(
            &ProviderError::BadRequest("HTTP 404 Not Found: model not found".into())
        ));
        assert!(!should_fallback_from_structured_output(
            &ProviderError::BadRequest(
                "HTTP 400 Bad Request: Invalid signature in thinking block".into()
            )
        ));
        assert!(!should_fallback_from_structured_output(
            &ProviderError::BadRequest(
                "HTTP 400 Bad Request: invalid_request_error: temperature 2.5 is unsupported"
                    .into()
            )
        ));
    }
}
