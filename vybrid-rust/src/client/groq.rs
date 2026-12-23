#![allow(dead_code)]

use anyhow::{Context, Result};
use futures::StreamExt;
use reqwest::header::HeaderMap;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Shorten repetitive Groq tool-schema validation messages for the terminal.
fn simplify_tool_validation_message(msg: &str) -> String {
    if !msg.contains("did not match schema")
        && !msg.contains("tool call validation")
        && !msg.contains("failed_generation")
        && !msg.contains("Failed to call a function")
    {
        return msg.to_string();
    }
    // Groq sometimes echoes the same phrase twice and lists every failed schema branch.
    let one_line: String = msg.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.len() <= 280 {
        return one_line;
    }
    if one_line.contains("failed_generation") || one_line.contains("Failed to call a function") {
        return "Failed to call a function. See 'failed_generation' for more details.".to_string();
    }
    if let Some(idx) = one_line.find("parameters for tool") {
        let tail: String = one_line[idx..].chars().take(140).collect();
        return format!("Tool arguments did not match the schema ({tail}…).");
    }
    format!("{}…", one_line.chars().take(200).collect::<String>())
}

/// Turn a Groq/OpenAI-style SSE error JSON into a short user-facing message (no huge `failed_generation`).
fn stream_api_error_user_message(body: &Value) -> String {
    let Some(err) = body.get("error") else {
        return "The API returned an error while streaming.".to_string();
    };
    let raw_msg = err
        .get("message")
        .and_then(|m| m.as_str())
        .unwrap_or("Unknown API error");
    let msg = simplify_tool_validation_message(raw_msg);
    if let Some(status) = err
        .get("code")
        .and_then(|c| {
            c.as_u64()
                .or_else(|| c.as_str().and_then(|s| s.parse().ok()))
        })
        .and_then(|c| u16::try_from(c).ok())
        .filter(|&c| (400..=599).contains(&c))
        .and_then(|c| reqwest::StatusCode::from_u16(c).ok())
    {
        return format!("API error ({status}): {msg}");
    }
    let code = err.get("code").and_then(|c| c.as_str());
    if code == Some("context_length_exceeded") {
        return format!("context_length_exceeded: {msg}");
    }
    let hint = match code {
        Some("failed_generation") => {
            " Retry with smaller tool calls: inspect first, split edits into smaller `edit_file`/`create_file` calls, or describe a large patch as text instead of emitting one huge function call."
        }
        Some("tool_use_failed") => {
            if msg.contains("enhanced_grep") || raw_msg.contains("enhanced_grep") {
                " For `enhanced_grep`, send `pattern` plus `file_paths` and/or `file_path` and/or `path`. For huge payloads, use a narrower scope or paste results as text."
            } else if msg.contains("edit_file") || raw_msg.contains("edit_file") {
                " For `edit_file`, send `path` or `file_path`, and the before/after text via `original_snippet`/`new_snippet` and/or `old_string`/`new_string` (you can mix these names). If the payload was huge, split into smaller edits."
            } else if (msg.contains("create_file") || raw_msg.contains("create_file"))
                && (msg.contains("file_path") || raw_msg.contains("file_path"))
            {
                " For `create_file`, use `file_path` or `path` plus `content`. If the payload was huge, split into smaller writes."
            } else {
                " Try a smaller tool call, split the change into steps, or ask the model to output the patch as text instead of one huge tool call."
            }
        }
        _ => "",
    };
    format!("{}{}", msg, hint)
}

/// Per-request generation settings (model behavior, not transport).
#[derive(Debug, Clone, PartialEq)]
pub struct RequestTuning {
    pub max_completion_tokens: u32,
    pub temperature: f32,
    /// `low`/`medium`/`high` for GPT-OSS models, `none`/`default` for Qwen3.
    /// Only sent when the active model supports the configured value.
    pub reasoning_effort: Option<String>,
    /// Groq service tier (`auto`, `on_demand`, `flex`, `performance`). Groq-only.
    pub service_tier: Option<String>,
}

impl Default for RequestTuning {
    fn default() -> Self {
        Self {
            max_completion_tokens: 8_192,
            temperature: 0.3,
            reasoning_effort: None,
            service_tier: None,
        }
    }
}

/// Authoritative rate-limit info from Groq `x-ratelimit-*` response headers.
#[derive(Debug, Clone, Copy)]
struct RateHeaderSnapshot {
    remaining_tokens: u64,
    reset_after: Duration,
    captured_at: Instant,
}

/// How long a header snapshot stays authoritative before we fall back to local estimates.
const RATE_HEADER_FRESHNESS: Duration = Duration::from_secs(30);

/// Only reuse an observed prompt-cache hit for nearby requests. If Groq evicts
/// the entry, the estimate falls back to charging the complete prompt.
const PROMPT_CACHE_OBSERVATION_FRESHNESS: Duration = Duration::from_secs(120);
/// Leave a 20% safety margin around Groq's last reported cached-token count.
const PROMPT_CACHE_CREDIT_PERCENT: u32 = 80;

#[derive(Debug, Clone)]
struct RequestCacheShape {
    message_hashes: Vec<u64>,
    tools_hash: u64,
}

pub(crate) struct PreparedChatStream {
    pub(crate) body: String,
    cache_shape: RequestCacheShape,
}

#[derive(Debug, Clone)]
struct PromptCacheObservation {
    request: RequestCacheShape,
    cached_tokens: u32,
    captured_at: Instant,
}

fn serialized_hash<T: Serialize + ?Sized>(value: &T) -> u64 {
    let mut hasher = DefaultHasher::new();
    // The same message/tool values have already serialized successfully into the
    // request body before this helper is called.
    serde_json::to_vec(value)
        .expect("request cache shape must be JSON serializable")
        .hash(&mut hasher);
    hasher.finish()
}

fn request_cache_shape(messages: &[Message], tools: Option<&[Tool]>) -> RequestCacheShape {
    RequestCacheShape {
        message_hashes: messages.iter().map(serialized_hash).collect(),
        tools_hash: serialized_hash(tools.filter(|items| !items.is_empty()).unwrap_or(&[])),
    }
}

/// Sliding window of (request instant, estimated tokens) per model.
type RateWindows = HashMap<String, VecDeque<(Instant, u32)>>;

/// Decode only complete SSE events: transport chunks may split UTF-8 and CRLF.
fn take_sse_event(buffer: &mut Vec<u8>) -> Result<Option<String>> {
    let boundary = buffer
        .windows(2)
        .position(|w| w == b"\n\n")
        .map(|p| (p, 2))
        .into_iter()
        .chain(
            buffer
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .map(|p| (p, 4)),
        )
        .min_by_key(|(p, _)| *p);
    let Some((end, delimiter)) = boundary else {
        anyhow::ensure!(buffer.len() <= 8 * 1024 * 1024, "SSE event exceeds 8 MiB");
        return Ok(None);
    };
    anyhow::ensure!(end <= 8 * 1024 * 1024, "SSE event exceeds 8 MiB");
    let event = std::str::from_utf8(&buffer[..end])
        .context("Invalid UTF-8 in API stream")?
        .to_owned();
    buffer.drain(..end + delimiter);
    Ok(Some(event))
}

fn sse_data(event: &str) -> String {
    event
        .lines()
        .filter_map(|line| {
            line.strip_prefix("data:")
                .map(|s| s.strip_prefix(' ').unwrap_or(s))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Groq OpenAI-compatible Chat Completions client (`https://api.groq.com/openai/v1`).
#[derive(Debug, Clone)]
pub struct GroqClient {
    client: Client,
    api_key: String,
    base_url: String,
    model: String,
    tuning: RequestTuning,
    tpm_limit: u32,
    route_wait_threshold: Duration,
    /// Local sliding-window token estimates per model (fallback when headers are stale).
    rate_window: Arc<Mutex<RateWindows>>,
    /// Latest `x-ratelimit-*` header snapshot per model (authoritative when fresh).
    rate_headers: Arc<Mutex<HashMap<String, RateHeaderSnapshot>>>,
    /// Last provider-confirmed prompt-cache hit per model. This is used only when
    /// the next request extends the exact same message/tool prefix.
    prompt_cache: Arc<Mutex<HashMap<String, PromptCacheObservation>>>,
    task_id: Option<String>,
}

/// Chat completion request (OpenAI-compatible subset). Borrows messages/tools so
/// building a request never clones the conversation history.
#[derive(Debug, Serialize)]
pub struct ChatRequest<'a> {
    pub model: &'a str,
    pub messages: &'a [Message],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<&'a [Tool]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<&'a str>,
    pub stream: bool,
    /// Groq deprecated `max_tokens` in favor of `max_completion_tokens`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<u32>,
    /// Sent for non-Groq OpenAI-compatible servers (e.g. LM Studio).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    pub temperature: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<&'a str>,
}

/// Message in conversation
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Message {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

/// Tool call from assistant
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub call_type: String,
    pub function: FunctionCall,
}

/// Function call details
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct FunctionCall {
    pub name: String,
    pub arguments: String,
}

/// Tool definition
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Tool {
    #[serde(rename = "type")]
    pub tool_type: String,
    pub function: FunctionDef,
}

/// Function definition for tool
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct FunctionDef {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// Streaming response chunk
#[derive(Debug, Serialize, Deserialize)]
pub struct StreamChunk {
    pub id: Option<String>,
    /// Normal chunks include `choices`; API error payloads omit it (handled before deserializing here).
    #[serde(default)]
    pub choices: Vec<StreamChoice>,
    pub usage: Option<Usage>,
    /// Groq attaches final usage to the last streamed chunk under `x_groq`.
    #[serde(default)]
    pub x_groq: Option<XGroq>,
}

impl StreamChunk {
    /// Usage from either the OpenAI-style top-level field or Groq's `x_groq` envelope.
    pub fn effective_usage(&self) -> Option<&Usage> {
        self.usage
            .as_ref()
            .or_else(|| self.x_groq.as_ref().and_then(|x| x.usage.as_ref()))
    }
}

/// Groq-specific envelope on the final stream chunk.
#[derive(Debug, Serialize, Deserialize)]
pub struct XGroq {
    pub usage: Option<Usage>,
}

/// Usage statistics
#[derive(Debug, Serialize, Deserialize, Clone, Copy, Default)]
pub struct Usage {
    pub prompt_tokens: Option<u32>,
    pub completion_tokens: Option<u32>,
    pub total_tokens: Option<u32>,
    #[serde(default)]
    pub prompt_tokens_details: Option<PromptTokensDetails>,
}

impl Usage {
    /// Prompt tokens served from Groq's prefix cache (50% cheaper, exempt from TPM limits).
    pub fn cached_tokens(&self) -> u32 {
        self.prompt_tokens_details
            .and_then(|d| d.cached_tokens)
            .unwrap_or(0)
    }

    /// Tokens that actually count against TPM limits (cached prefix tokens are free).
    pub fn billable_tokens(&self) -> u32 {
        let total = self.total_tokens.unwrap_or_else(|| {
            self.prompt_tokens.unwrap_or(0) + self.completion_tokens.unwrap_or(0)
        });
        total.saturating_sub(self.cached_tokens())
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, Default)]
pub struct PromptTokensDetails {
    pub cached_tokens: Option<u32>,
}

/// Stream choice
#[derive(Debug, Serialize, Deserialize)]
pub struct StreamChoice {
    pub index: usize,
    pub delta: Delta,
    pub finish_reason: Option<String>,
}

/// Delta content in stream
#[derive(Debug, Serialize, Deserialize, Default)]
pub struct Delta {
    pub role: Option<String>,
    pub content: Option<String>,
    pub reasoning_content: Option<String>,
    // Optional display metadata. Do not forward provider details over the mesh.
    #[serde(skip_serializing)]
    pub reasoning_summary: Option<Value>,
    #[serde(skip_serializing)]
    pub reasoning_details: Option<Value>,
    pub tool_calls: Option<Vec<ToolCallDelta>>,
}

impl Delta {
    /// Only explicit summaries qualify. Ignore signatures, encrypted data,
    /// unknown detail types and non-text metadata without rejecting the stream.
    pub fn summaries(&self) -> impl Iterator<Item = &str> {
        let direct = self.reasoning_summary.as_ref().and_then(Value::as_str);
        direct.into_iter().chain(
            self.reasoning_details
                .as_ref()
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(move |d| direct.is_none() && d["type"] == "reasoning.summary")
                .filter_map(|d| d["summary"].as_str()),
        )
    }
}

/// Tool call delta in stream
#[derive(Debug, Serialize, Deserialize)]
pub struct ToolCallDelta {
    pub index: usize,
    pub id: Option<String>,
    #[serde(rename = "type")]
    pub call_type: Option<String>,
    pub function: Option<FunctionDelta>,
}

/// Function delta in stream
#[derive(Debug, Serialize, Deserialize)]
pub struct FunctionDelta {
    pub name: Option<String>,
    pub arguments: Option<String>,
}

/// Accumulated tool call during streaming
#[derive(Debug, Clone, Default)]
pub struct AccumulatedToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

impl GroqClient {
    pub fn new(api_key: String, base_url: String, model: String, tuning: RequestTuning) -> Self {
        Self {
            client: Client::builder()
                .connect_timeout(std::time::Duration::from_secs(30))
                .timeout(std::time::Duration::from_secs(300))
                .build()
                .expect("Failed to create HTTP client"),
            api_key,
            base_url,
            model,
            tuning,
            tpm_limit: std::env::var("VYBRID_GROQ_TPM_LIMIT")
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
                .filter(|n| *n > 0)
                .unwrap_or(240_000),
            route_wait_threshold: Duration::from_secs(
                std::env::var("VYBRID_ROUTE_WAIT_THRESHOLD_SECS")
                    .ok()
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .unwrap_or(5),
            ),
            rate_window: Arc::new(Mutex::new(HashMap::new())),
            rate_headers: Arc::new(Mutex::new(HashMap::new())),
            prompt_cache: Arc::new(Mutex::new(HashMap::new())),
            task_id: None,
        }
    }

    pub fn with_model(&self, model: impl Into<String>) -> Self {
        Self {
            client: self.client.clone(),
            api_key: self.api_key.clone(),
            base_url: self.base_url.clone(),
            model: model.into(),
            tuning: self.tuning.clone(),
            tpm_limit: self.tpm_limit,
            route_wait_threshold: self.route_wait_threshold,
            rate_window: self.rate_window.clone(),
            rate_headers: self.rate_headers.clone(),
            prompt_cache: self.prompt_cache.clone(),
            task_id: self.task_id.clone(),
        }
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Compare a proposed selection while keeping endpoint credentials private.
    pub fn matches_selection(&self, model: &str, endpoint: &str, tuning: &RequestTuning) -> bool {
        self.model == model && self.base_url == endpoint && &self.tuning == tuning
    }

    pub fn with_task_id(&self, task_id: &str) -> Self {
        let mut client = self.clone();
        client.task_id = Some(task_id.into());
        client
    }

    pub fn with_completion_limit(&self, limit: u32) -> Self {
        let mut client = self.clone();
        client.tuning.max_completion_tokens = limit;
        client
    }

    pub fn with_rate_limit_wait(&self) -> Self {
        let mut client = self.clone();
        client.route_wait_threshold = Duration::from_secs(60);
        client
    }

    fn is_groq(&self) -> bool {
        self.base_url.contains("groq.com")
    }

    fn is_openrouter(&self) -> bool {
        self.base_url.contains("openrouter.ai")
    }

    fn build_request<'a>(
        &'a self,
        messages: &'a [Message],
        tools: Option<&'a [Tool]>,
        stream: bool,
    ) -> ChatRequest<'a> {
        let has_tools = tools.is_some_and(|tools| !tools.is_empty());
        let is_groq = self.is_groq();
        ChatRequest {
            model: &self.model,
            messages,
            tools: tools.filter(|t| !t.is_empty()),
            tool_choice: has_tools.then_some("auto"),
            stream,
            max_completion_tokens: is_groq.then_some(self.tuning.max_completion_tokens),
            max_tokens: (!is_groq).then_some(self.tuning.max_completion_tokens),
            temperature: self.tuning.temperature,
            reasoning_effort: crate::config::effective_reasoning_effort(
                &self.model,
                self.tuning.reasoning_effort.as_deref(),
            ),
            service_tier: if is_groq {
                self.tuning.service_tier.as_deref()
            } else {
                None
            },
        }
    }

    /// Store the latest `x-ratelimit-*` header snapshot for this model.
    fn record_rate_headers(&self, headers: &HeaderMap) {
        if !self.is_groq() {
            return;
        }
        let remaining = headers
            .get("x-ratelimit-remaining-tokens")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<f64>().ok())
            .map(|n| n.max(0.0) as u64);
        let reset = headers
            .get("x-ratelimit-reset-tokens")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_reset_duration);
        if let (Some(remaining_tokens), Some(reset_after)) = (remaining, reset) {
            let mut map = self.rate_headers.lock().unwrap();
            map.insert(
                self.model.clone(),
                RateHeaderSnapshot {
                    remaining_tokens,
                    reset_after,
                    captured_at: Instant::now(),
                },
            );
        }
    }

    fn fresh_header_snapshot(&self) -> Option<RateHeaderSnapshot> {
        let map = self.rate_headers.lock().unwrap();
        map.get(&self.model)
            .copied()
            .filter(|snap| snap.captured_at.elapsed() < RATE_HEADER_FRESHNESS)
    }

    /// Replace the latest local window estimate with the actual billable usage the
    /// API reported. Cached prefix tokens are exempt from TPM limits, so estimates
    /// based on request size dramatically over-count once the cache is warm.
    fn reconcile_actual_usage(&self, usage: &Usage, request: &RequestCacheShape) {
        if !self.is_groq() {
            return;
        }
        let billable = usage.billable_tokens();
        let mut windows = self.rate_window.lock().unwrap();
        if let Some(window) = windows.get_mut(&self.model) {
            if let Some(back) = window.back_mut() {
                back.1 = billable;
            }
        }
        drop(windows);

        self.prompt_cache.lock().unwrap().insert(
            self.model.clone(),
            PromptCacheObservation {
                request: request.clone(),
                cached_tokens: usage.cached_tokens(),
                captured_at: Instant::now(),
            },
        );
    }

    /// Reduce the worst-case request estimate only after the provider has reported
    /// a recent cache hit for an exact prefix of this model's next request.
    fn cache_aware_estimate(&self, full_estimate: u32, request: &RequestCacheShape) -> u32 {
        if !self.is_groq() {
            return full_estimate;
        }
        let observations = self.prompt_cache.lock().unwrap();
        let Some(observed) = observations.get(&self.model) else {
            return full_estimate;
        };
        if observed.captured_at.elapsed() >= PROMPT_CACHE_OBSERVATION_FRESHNESS
            || observed.cached_tokens == 0
            || observed.request.tools_hash != request.tools_hash
            || observed.request.message_hashes.len() > request.message_hashes.len()
            || !observed
                .request
                .message_hashes
                .iter()
                .zip(&request.message_hashes)
                .all(|(previous, current)| previous == current)
        {
            return full_estimate;
        }

        let prompt_estimate = full_estimate.saturating_sub(self.tuning.max_completion_tokens);
        let conservative_credit = observed
            .cached_tokens
            .saturating_mul(PROMPT_CACHE_CREDIT_PERCENT)
            / 100;
        full_estimate.saturating_sub(conservative_credit.min(prompt_estimate))
    }

    async fn throttle_if_needed(&self, requested: u32) -> Result<()> {
        if !self.is_groq() {
            return Ok(());
        }

        // Prefer the server's own rate-limit headers when fresh: they are exact and
        // already account for cached-prefix tokens, unlike the local estimate window.
        if let Some(snap) = self.fresh_header_snapshot() {
            if snap.remaining_tokens >= requested as u64 {
                self.push_window_estimate(requested);
                return Ok(());
            }
            let wait = snap
                .reset_after
                .saturating_sub(snap.captured_at.elapsed())
                .min(Duration::from_secs(60));
            if wait.is_zero() {
                self.push_window_estimate(requested);
                return Ok(());
            }
            if wait > self.route_wait_threshold {
                anyhow::bail!(
                    "preflight_route_required: model `{}` reports {} remaining TPM tokens for an estimated {} token request (reset in {}s)",
                    self.model,
                    snap.remaining_tokens,
                    requested,
                    wait.as_secs().max(1)
                );
            }
            crate::ui::eprintln_status(format!(
                "Groq TPM preflight: waiting {}s for token window reset before sending estimated {} token request",
                wait.as_secs().max(1),
                requested
            ));
            tokio::time::sleep(wait).await;
            self.push_window_estimate(requested);
            return Ok(());
        }

        // Fallback: local sliding-window estimates.
        let now = Instant::now();
        let wait = {
            let mut windows = self.rate_window.lock().unwrap();
            let window = windows.entry(self.model.clone()).or_default();
            while let Some((instant, _)) = window.front() {
                if now.duration_since(*instant) > Duration::from_secs(60) {
                    window.pop_front();
                } else {
                    break;
                }
            }
            let used: u32 = window.iter().map(|(_, tokens)| *tokens).sum();
            if used.saturating_add(requested) > self.tpm_limit {
                window.front().map(|(oldest, _)| {
                    (
                        Duration::from_secs(60).saturating_sub(now.duration_since(*oldest)),
                        used,
                    )
                })
            } else {
                window.push_back((now, requested));
                None
            }
        };

        if let Some((wait, used)) = wait {
            if !wait.is_zero() {
                if wait > self.route_wait_threshold {
                    anyhow::bail!(
                        "preflight_route_required: model `{}` would wait {}s before estimated {} token request (used {}, limit {})",
                        self.model,
                        wait.as_secs().max(1),
                        requested,
                        used,
                        self.tpm_limit
                    );
                }
                crate::ui::eprintln_status(format!(
                    "Groq TPM preflight: waiting {}s before sending estimated {} token request",
                    wait.as_secs().max(1),
                    requested
                ));
                tokio::time::sleep(wait).await;
            }
            self.push_window_estimate(requested);
        }
        Ok(())
    }

    fn push_window_estimate(&self, requested: u32) {
        let mut windows = self.rate_window.lock().unwrap();
        let window = windows.entry(self.model.clone()).or_default();
        let now = Instant::now();
        while let Some((instant, _)) = window.front() {
            if now.duration_since(*instant) > Duration::from_secs(60) {
                window.pop_front();
            } else {
                break;
            }
        }
        window.push_back((now, requested));
    }

    async fn send_request(&self, body: String, accept_sse: bool) -> Result<reqwest::Response> {
        let mut builder = self
            .client
            .post(format!("{}/chat/completions", self.base_url))
            .header("Authorization", format!("Bearer {}", self.api_key))
            .header("Content-Type", "application/json");
        if self.is_openrouter() {
            builder = builder
                .header("HTTP-Referer", "https://github.com/SampleBias/vybrid")
                .header("X-OpenRouter-Title", "Vybrid");
        }
        if accept_sse {
            builder = builder.header("Accept", "text/event-stream");
        }
        let response = builder
            .body(body)
            .send()
            .await
            .context("Failed to send request to Groq API")?;

        self.record_rate_headers(response.headers());

        if !response.status().is_success() {
            let status = response.status();
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<f64>().ok());
            let body = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            anyhow::bail!(
                "API error ({}): {}",
                status,
                enrich_api_error_body(status.as_u16(), &body, retry_after)
            );
        }
        Ok(response)
    }

    pub(crate) fn prepare_chat_stream(
        &self,
        messages: &[Message],
        tools: Option<&[Tool]>,
    ) -> Result<PreparedChatStream> {
        let request = self.build_request(messages, tools, true);
        let body = serde_json::to_string(&request).context("Failed to serialize chat request")?;
        let cache_shape = request_cache_shape(messages, tools);
        Ok(PreparedChatStream { body, cache_shape })
    }

    /// Stream chat completion response
    pub async fn chat_stream(
        &self,
        messages: &[Message],
        tools: Option<&[Tool]>,
    ) -> Result<Pin<Box<dyn futures::Stream<Item = Result<StreamChunk>> + Send>>> {
        self.stream_prepared(self.prepare_chat_stream(messages, tools)?)
            .await
    }

    pub(crate) async fn stream_prepared(
        &self,
        prepared: PreparedChatStream,
    ) -> Result<Pin<Box<dyn futures::Stream<Item = Result<StreamChunk>> + Send>>> {
        let PreparedChatStream { body, cache_shape } = prepared;
        let full_estimate = (body.len() / 4) as u32 + self.tuning.max_completion_tokens;
        let estimated_tokens = self.cache_aware_estimate(full_estimate, &cache_shape);
        let mut metrics = crate::metrics::RequestMetrics::new(
            &self.model,
            self.task_id.as_deref(),
            estimated_tokens,
            "generation",
        );
        self.throttle_if_needed(estimated_tokens).await?;

        let response = self.send_request(body, true).await?;

        let stream = response.bytes_stream();
        let usage_client = self.clone();

        let output_stream = async_stream::stream! {
            let mut buffer = Vec::new();

            futures::pin_mut!(stream);

            while let Some(chunk_result) = stream.next().await {
                match chunk_result {
                    Ok(bytes) => {
                        buffer.extend_from_slice(&bytes);
                        loop {
                            let event = match take_sse_event(&mut buffer) {
                                Ok(Some(event)) => event,
                                Ok(None) => break,
                                Err(e) => { yield Err(e); return; }
                            };

                            let data = sse_data(&event);
                            if !data.is_empty() {
                                    let data_trim = data.trim();
                                    if data_trim == "[DONE]" {
                                        metrics.complete();
                                        return;
                                    }

                                    // Parse as Value first: error payloads are valid JSON but do not match `StreamChunk`
                                    // (no `choices`), which previously produced noisy "missing field `choices`" warnings.
                                    let v: Value = match serde_json::from_str(data_trim) {
                                        Ok(v) => v,
                                        Err(e) => {
                                            if data_trim.contains("tool_use_failed")
                                                || data_trim.contains("\"error\"")
                                            {
                                                yield Err(anyhow::Error::msg(
                                                    "Invalid JSON in API stream (tool/API error payload may be truncated).",
                                                ));
                                                return;
                                            }
                                            yield Err(anyhow::anyhow!("Invalid JSON in API stream: {e}"));
                                            return;
                                        }
                                    };

                                    if v.get("error").is_some() {
                                        let msg = stream_api_error_user_message(&v);
                                        yield Err(anyhow::Error::msg(msg));
                                        return;
                                    }

                                    let chunk: StreamChunk = match serde_json::from_value(v) {
                                        Ok(c) => c,
                                        Err(e) => {
                                            yield Err(anyhow::anyhow!("Unexpected API stream shape: {e}"));
                                            return;
                                        }
                                    };

                                    if let Some(usage) = chunk.effective_usage() {
                                        usage_client.reconcile_actual_usage(usage, &cache_shape);
                                    }
                                    metrics.chunk(chunk.effective_usage().copied(), chunk.choices.first().and_then(|c| c.finish_reason.as_deref()));

                                    yield Ok(chunk);
                            }
                        }
                    }
                    Err(e) => {
                        yield Err(anyhow::anyhow!("Stream error: {}", e));
                        return;
                    }
                }
            }

            // A clean HTTP body EOF is not the same as a completed chat stream.
            // OpenAI-compatible SSE streams terminate with `data: [DONE]`; without
            // it, tool arguments or the final answer may have been truncated.
            yield Err(anyhow::anyhow!(
                "Stream ended before the provider sent data: [DONE]"
            ));
        };

        Ok(Box::pin(output_stream))
    }

    /// Non-streaming chat completion
    pub async fn chat(&self, messages: &[Message], tools: Option<&[Tool]>) -> Result<Message> {
        let request = self.build_request(messages, tools, false);
        let body = serde_json::to_string(&request).context("Failed to serialize chat request")?;
        let cache_shape = request_cache_shape(messages, tools);
        let full_estimate = (body.len() / 4) as u32 + self.tuning.max_completion_tokens;
        let estimated_tokens = self.cache_aware_estimate(full_estimate, &cache_shape);
        let mut metrics = crate::metrics::RequestMetrics::new(
            &self.model,
            self.task_id.as_deref(),
            estimated_tokens,
            "compaction",
        );
        self.throttle_if_needed(estimated_tokens).await?;

        let response = self.send_request(body, false).await?;

        #[derive(Deserialize)]
        struct ChatResponse {
            choices: Vec<ChatChoice>,
            usage: Option<Usage>,
        }

        #[derive(Deserialize)]
        struct ChatChoice {
            message: Message,
            finish_reason: Option<String>,
        }

        let chat_response: ChatResponse = response
            .json()
            .await
            .context("Failed to parse API response")?;

        if let Some(usage) = &chat_response.usage {
            self.reconcile_actual_usage(usage, &cache_shape);
        }

        metrics.chunk(
            chat_response.usage,
            chat_response
                .choices
                .first()
                .and_then(|c| c.finish_reason.as_deref()),
        );
        let choice = chat_response
            .choices
            .into_iter()
            .next()
            .context("No response from API")?;
        metrics.complete();
        anyhow::ensure!(
            choice.finish_reason.as_deref() == Some("stop"),
            "Incomplete summary response ({:?}); history preserved",
            choice.finish_reason
        );
        Ok(choice.message)
    }
}

/// Parse Groq reset header durations like `7.66s`, `2m59.56s`, `1h2m`, `454ms`.
fn parse_reset_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let mut total_secs = 0f64;
    let mut num = String::new();
    let mut unit = String::new();

    let flush = |num: &mut String, unit: &mut String, total: &mut f64| -> bool {
        if num.is_empty() {
            return unit.is_empty();
        }
        let Ok(value) = num.parse::<f64>() else {
            return false;
        };
        let mult = match unit.as_str() {
            "h" => 3600.0,
            "m" => 60.0,
            "s" | "" => 1.0,
            "ms" => 0.001,
            _ => return false,
        };
        *total += value * mult;
        num.clear();
        unit.clear();
        true
    };

    for ch in s.chars() {
        if ch.is_ascii_digit() || ch == '.' {
            if !unit.is_empty() && !flush(&mut num, &mut unit, &mut total_secs) {
                return None;
            }
            num.push(ch);
        } else if ch.is_ascii_alphabetic() {
            unit.push(ch);
        } else {
            return None;
        }
    }
    if !flush(&mut num, &mut unit, &mut total_secs) {
        return None;
    }
    Some(Duration::from_secs_f64(total_secs.max(0.0)))
}

fn enrich_api_error_body(status: u16, body: &str, retry_after_header: Option<f64>) -> String {
    if status != 429 {
        if matches!(status, 408 | 500 | 502 | 503 | 504 | 529)
            && !body.contains("Please try again in")
        {
            if let Some(secs) = retry_after_header {
                return format!("{body} Please try again in {secs}s.");
            }
        }
        return body.to_string();
    }
    // Make sure a machine-readable retry hint is always present: the agent loop
    // parses "Please try again in <secs>s" to schedule its retry.
    let retry_hint = if !body.contains("Please try again in") {
        retry_after_header
            .map(|secs| format!(" Please try again in {secs}s."))
            .unwrap_or_default()
    } else {
        String::new()
    };
    let limit = number_after(body, "Limit ");
    let used = number_after(body, "Used ");
    let requested = number_after(body, "Requested ");
    let retry = number_after(body, "Please try again in ")
        .or_else(|| retry_after_header.map(|s| s.to_string()));
    match (limit, used, requested) {
        (Some(limit), Some(used), Some(requested)) => format!(
            "{body}{retry_hint}\nGroq TPM details: limit={limit}, used={used}, requested={requested}, retry_after_seconds={}. Lower VYBRID_GROQ_CONTEXT_TOKEN_BUDGET or refresh/use index.md to reduce request size.",
            retry.unwrap_or_default()
        ),
        _ => format!(
            "{body}{retry_hint}\nGroq rate limit hit. Lower VYBRID_GROQ_CONTEXT_TOKEN_BUDGET or use index.md/root-relative targeted reads to reduce request size."
        ),
    }
}

fn number_after(body: &str, marker: &str) -> Option<String> {
    let start = body.find(marker)? + marker.len();
    let suffix = &body[start..];
    let end = suffix
        .char_indices()
        .find_map(|(idx, ch)| (!ch.is_ascii_digit() && ch != '.').then_some(idx))
        .unwrap_or(suffix.len());
    let value = suffix[..end].trim();
    (!value.is_empty()).then(|| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_preserves_unicode_and_delimiters_at_every_byte_split() {
        for delimiter in ["\n\n", "\r\n\r\n"] {
            let event = format!("data: {{\"text\":\"café 🦀\"}}{delimiter}");
            for split in 0..=event.len() {
                let mut buffer = event.as_bytes()[..split].to_vec();
                let mut parsed = take_sse_event(&mut buffer).unwrap();
                buffer.extend_from_slice(&event.as_bytes()[split..]);
                if parsed.is_none() {
                    parsed = take_sse_event(&mut buffer).unwrap();
                }
                let value: Value = serde_json::from_str(&sse_data(&parsed.unwrap())).unwrap();
                assert_eq!(value["text"], "café 🦀");
                assert!(buffer.is_empty());
            }
        }
    }

    #[test]
    fn sse_combines_multiline_data_and_rejects_invalid_utf8() {
        let data = sse_data(": heartbeat\ndata:{\ndata: \"value\":1\ndata:}");
        assert_eq!(serde_json::from_str::<Value>(&data).unwrap()["value"], 1);
        assert!(take_sse_event(&mut b"data: \xff\n\n".to_vec()).is_err());
    }

    #[test]
    fn enriches_groq_tpm_errors_with_budget_hint() {
        let body = "Rate limit reached for model `openai/gpt-oss-120b` on tokens per minute (TPM): Limit 250000, Used 224739, Requested 88828. Please try again in 15.25s.";
        let enriched = enrich_api_error_body(429, body, None);

        assert!(enriched.contains("limit=250000"));
        assert!(enriched.contains("used=224739"));
        assert!(enriched.contains("requested=88828"));
        assert!(enriched.contains("VYBRID_GROQ_CONTEXT_TOKEN_BUDGET"));
    }

    #[test]
    fn adds_retry_hint_from_header_when_body_lacks_one() {
        let body = r#"{"error":{"message":"Rate limit reached","code":"rate_limit_exceeded"}}"#;
        let enriched = enrich_api_error_body(429, body, Some(12.0));

        assert!(enriched.contains("Please try again in 12s."));
        assert!(enrich_api_error_body(503, "busy", Some(3.0)).contains("Please try again in 3s."));
        assert_eq!(enrich_api_error_body(400, "bad", Some(3.0)), "bad");
    }

    #[test]
    fn stream_api_error_preserves_numeric_http_status_codes() {
        let transient = serde_json::json!({"error": {"code": 502, "message": "upstream reset"}});
        assert_eq!(
            stream_api_error_user_message(&transient),
            "API error (502 Bad Gateway): upstream reset"
        );
        let client = serde_json::json!({"error": {"code": 400, "message": "invalid param"}});
        assert_eq!(
            stream_api_error_user_message(&client),
            "API error (400 Bad Request): invalid param"
        );
        let context = serde_json::json!({"error": {"code": "context_length_exceeded", "message": "too long"}});
        assert_eq!(
            stream_api_error_user_message(&context),
            "context_length_exceeded: too long"
        );
    }

    #[test]
    fn parses_reset_durations() {
        assert_eq!(
            parse_reset_duration("7.66s"),
            Some(Duration::from_secs_f64(7.66))
        );
        assert_eq!(
            parse_reset_duration("2m59.56s"),
            Some(Duration::from_secs_f64(179.56))
        );
        assert_eq!(
            parse_reset_duration("1h2m3s"),
            Some(Duration::from_secs_f64(3723.0))
        );
        assert_eq!(
            parse_reset_duration("454ms"),
            Some(Duration::from_secs_f64(0.454))
        );
        assert_eq!(parse_reset_duration(""), None);
        assert_eq!(parse_reset_duration("soon"), None);
    }

    #[test]
    fn gates_reasoning_effort_by_model() {
        use crate::config::effective_reasoning_effort;
        assert_eq!(
            effective_reasoning_effort("openai/gpt-oss-120b", Some("low")),
            Some("low")
        );
        assert_eq!(
            effective_reasoning_effort("openai/gpt-oss-120b", Some("none")),
            None
        );
        assert_eq!(
            effective_reasoning_effort("qwen/qwen3-32b", Some("none")),
            Some("none")
        );
        assert_eq!(
            effective_reasoning_effort("qwen/qwen3-32b", Some("low")),
            None
        );
        assert_eq!(
            effective_reasoning_effort("groq/compound", Some("low")),
            None
        );
        assert_eq!(
            effective_reasoning_effort("openai/gpt-oss-120b", None),
            Some("low")
        );
    }

    #[test]
    fn usage_billable_tokens_exclude_cached_prefix() {
        let usage = Usage {
            prompt_tokens: Some(10_000),
            completion_tokens: Some(500),
            total_tokens: Some(10_500),
            prompt_tokens_details: Some(PromptTokensDetails {
                cached_tokens: Some(8_000),
            }),
        };

        assert_eq!(usage.cached_tokens(), 8_000);
        assert_eq!(usage.billable_tokens(), 2_500);
    }

    #[test]
    fn preflight_credits_recent_provider_confirmed_cache_for_extended_prefix() {
        let client = GroqClient::new(
            "key".to_string(),
            "https://api.groq.com/openai/v1".to_string(),
            "openai/gpt-oss-120b".to_string(),
            RequestTuning::default(),
        );
        let previous = vec![Message {
            role: "system".to_string(),
            content: Some("stable system prompt".to_string()),
            tool_calls: None,
            tool_call_id: None,
        }];
        let previous_shape = request_cache_shape(&previous, None);
        client.reconcile_actual_usage(
            &Usage {
                prompt_tokens: Some(10_000),
                completion_tokens: Some(500),
                total_tokens: Some(10_500),
                prompt_tokens_details: Some(PromptTokensDetails {
                    cached_tokens: Some(8_000),
                }),
            },
            &previous_shape,
        );

        let mut extended = previous;
        extended.push(Message {
            role: "user".to_string(),
            content: Some("next round".to_string()),
            tool_calls: None,
            tool_call_id: None,
        });
        let estimate = client.cache_aware_estimate(20_000, &request_cache_shape(&extended, None));

        assert_eq!(estimate, 13_600);
    }

    #[test]
    fn preflight_does_not_credit_cache_after_prefix_changes() {
        let client = GroqClient::new(
            "key".to_string(),
            "https://api.groq.com/openai/v1".to_string(),
            "openai/gpt-oss-120b".to_string(),
            RequestTuning::default(),
        );
        let previous = vec![Message {
            role: "system".to_string(),
            content: Some("original system prompt".to_string()),
            tool_calls: None,
            tool_call_id: None,
        }];
        client.reconcile_actual_usage(
            &Usage {
                prompt_tokens: Some(10_000),
                completion_tokens: None,
                total_tokens: Some(10_000),
                prompt_tokens_details: Some(PromptTokensDetails {
                    cached_tokens: Some(8_000),
                }),
            },
            &request_cache_shape(&previous, None),
        );
        let changed = vec![Message {
            role: "system".to_string(),
            content: Some("changed system prompt".to_string()),
            tool_calls: None,
            tool_call_id: None,
        }];

        assert_eq!(
            client.cache_aware_estimate(20_000, &request_cache_shape(&changed, None)),
            20_000
        );
    }

    #[test]
    fn preflight_does_not_credit_stale_cache_observation() {
        let client = GroqClient::new(
            "key".to_string(),
            "https://api.groq.com/openai/v1".to_string(),
            "openai/gpt-oss-120b".to_string(),
            RequestTuning::default(),
        );
        let messages = vec![Message {
            role: "system".to_string(),
            content: Some("stable".to_string()),
            tool_calls: None,
            tool_call_id: None,
        }];
        let shape = request_cache_shape(&messages, None);
        client.prompt_cache.lock().unwrap().insert(
            client.model.clone(),
            PromptCacheObservation {
                request: shape.clone(),
                cached_tokens: 8_000,
                captured_at: Instant::now() - PROMPT_CACHE_OBSERVATION_FRESHNESS,
            },
        );

        assert_eq!(client.cache_aware_estimate(20_000, &shape), 20_000);
    }

    #[test]
    fn groq_requests_use_max_completion_tokens() {
        let client = GroqClient::new(
            "key".to_string(),
            "https://api.groq.com/openai/v1".to_string(),
            "openai/gpt-oss-120b".to_string(),
            RequestTuning {
                max_completion_tokens: 1024,
                temperature: 0.3,
                reasoning_effort: Some("low".to_string()),
                service_tier: Some("auto".to_string()),
            },
        );
        let messages = vec![Message {
            role: "user".to_string(),
            content: Some("hello".to_string()),
            tool_calls: None,
            tool_call_id: None,
        }];
        let request = client.build_request(&messages, None, true);
        let json = serde_json::to_value(&request).unwrap();

        assert_eq!(json["max_completion_tokens"], 1024);
        assert!(json.get("max_tokens").is_none());
        assert_eq!(json["reasoning_effort"], "low");
        assert_eq!(json["service_tier"], "auto");
        assert!(json.get("tools").is_none());
        assert!(json.get("tool_choice").is_none());
    }

    #[test]
    fn routed_groq_models_keep_credentials_tools_and_shared_rate_tracking() {
        let primary = GroqClient::new(
            "groq-key".into(),
            "https://api.groq.com/openai/v1".into(),
            "openai/gpt-oss-120b".into(),
            RequestTuning::default(),
        )
        .with_task_id("task-id");
        let routed = primary.with_model("openai/gpt-oss-20b");
        assert_eq!(routed.api_key, "groq-key");
        assert_eq!(routed.base_url, primary.base_url);
        assert_eq!(routed.task_id.as_deref(), Some("task-id"));
        assert!(Arc::ptr_eq(&primary.rate_headers, &routed.rate_headers));
        assert!(Arc::ptr_eq(&primary.rate_window, &routed.rate_window));
        let messages = [Message {
            role: "user".into(),
            content: Some("task".into()),
            tool_calls: None,
            tool_call_id: None,
        }];
        let request = serde_json::to_value(routed.build_request(
            &messages,
            Some(crate::tools::definitions::get_all_tools()),
            true,
        ))
        .unwrap();
        assert_eq!(request["model"], "openai/gpt-oss-20b");
        assert_eq!(request["tool_choice"], "auto");
        assert!(!request["tools"].as_array().unwrap().is_empty());
        assert!(request.get("max_completion_tokens").is_some());
        assert!(request.get("max_tokens").is_none());
    }

    #[test]
    fn non_groq_requests_use_max_tokens_and_skip_groq_params() {
        let client = GroqClient::new(
            "lm-studio".to_string(),
            "http://127.0.0.1:1234/v1".to_string(),
            "local-model".to_string(),
            RequestTuning {
                max_completion_tokens: 1024,
                temperature: 0.3,
                reasoning_effort: Some("low".to_string()),
                service_tier: Some("auto".to_string()),
            },
        );
        let messages = vec![Message {
            role: "user".to_string(),
            content: Some("hello".to_string()),
            tool_calls: None,
            tool_call_id: None,
        }];
        let request = client.build_request(&messages, None, false);
        let json = serde_json::to_value(&request).unwrap();

        assert_eq!(json["max_tokens"], 1024);
        assert!(json.get("max_completion_tokens").is_none());
        assert!(json.get("reasoning_effort").is_none());
        assert!(json.get("service_tier").is_none());
    }
}
