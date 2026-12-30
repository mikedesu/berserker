//! OpenAI-compatible chat client: SSE streaming, with retry/backoff on
//! transient failures (429 / 5xx) and a terminal `QuotaExhausted` on real
//! credit exhaustion (HTTP 402) — the distinction ARTEX draws so only genuine
//! exhaustion would trigger failover, not rate-limiting.

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_stream::try_stream;
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde::Serialize;

use crate::session::SpendLedger;

use super::{
    EventStream, FinishReason, Message, Provider, ProviderError, StreamEvent, ToolChoice, ToolSpec,
    Usage,
};

/// Max attempts to establish the request (before the first event) on a
/// retryable failure. Retries happen only in this "safe window".
const MAX_ATTEMPTS: u32 = 3;

/// Policy controlling which historical assistant turns replay `reasoning_content`
/// on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReasoningReplay {
    /// Replay `reasoning_content` on every assistant message (required by
    /// DeepSeek thinking mode).
    #[default]
    All,
    /// Qwen4 `preserve_thinking=false` semantics (`chat_template.jinja` line 176):
    /// strip `reasoning_content` from assistant turns strictly before the last
    /// task `user` turn (`idx < last_user_idx`), while preserving
    /// `reasoning_content` on all assistant turns on and after the last task
    /// `user` turn (`idx >= last_user_idx`).
    ///
    /// Keeps active multi-step tool-calling loops 100% KV-prefix-cached in
    /// `llama-server` and prevents synthetic `<think></think>` (`2z`) zero-think
    /// lock-in, while dropping settled reasoning once a new user prompt, resume
    /// prompt, or window-rotation header arrives.
    AfterLastUser,
    /// Strip `reasoning_content` from every assistant message on the wire.
    None,
}

pub struct OpenAiCompatible {
    base_url: String,
    model: String,
    api_key: Option<String>,
    profile: String,
    ledger: Option<SpendLedger>,
    session_id: Arc<StdMutex<Option<String>>>,
    reasoning_effort: Option<String>,
    reasoning_replay: ReasoningReplay,
    preserve_tools_on_summary: bool,
    http: reqwest::Client,
}

impl OpenAiCompatible {
    pub fn new(base_url: String, model: String, api_key: Option<String>) -> Self {
        OpenAiCompatible {
            base_url,
            model,
            api_key,
            profile: "openai".to_string(),
            ledger: None,
            session_id: Arc::new(StdMutex::new(None)),
            reasoning_effort: None,
            reasoning_replay: ReasoningReplay::All,
            preserve_tools_on_summary: false,
            http: reqwest::Client::new(),
        }
    }

    /// Attach a spend ledger so every completed HTTP response with non-zero
    /// token usage is persisted into `sessions.db` (`spend` table) for
    /// `berserker spend` and external trackers like `llm-stat-tracker`.
    pub fn with_ledger(mut self, profile: impl Into<String>, ledger: SpendLedger) -> Self {
        self.profile = profile.into();
        self.ledger = Some(ledger);
        self
    }

    /// Attribute subsequent spend-ledger rows to this persisted session id.
    pub fn set_session_id(&self, id: &str) {
        *self.session_id.lock().unwrap_or_else(|e| e.into_inner()) = Some(id.to_string());
    }

    /// Add an OpenAI-format `reasoning_effort` request field. The runtime wires
    /// this only for the direct DeepSeek profile so generic compatible servers
    /// are not forced to accept a vendor-specific option.
    pub fn with_reasoning_effort(mut self, effort: impl Into<String>) -> Self {
        self.reasoning_effort = Some(effort.into());
        self
    }

    /// Configure wire `reasoning_content` replay (`All`, `AfterLastUser`, or `None`).
    pub fn with_reasoning_replay_mode(mut self, mode: ReasoningReplay) -> Self {
        self.reasoning_replay = mode;
        self
    }

    /// Boolean shorthand (`true` => [`ReasoningReplay::All`], `false` => [`ReasoningReplay::None`]).
    pub fn with_reasoning_replay(mut self, replay: bool) -> Self {
        self.reasoning_replay = if replay {
            ReasoningReplay::All
        } else {
            ReasoningReplay::None
        };
        self
    }

    /// Keep advertising the active tool schema (with `tool_choice: "none"`) on
    /// internal compaction summary requests so local `llama.cpp` servers keep
    /// their token-0 `<tools>` KV-cache prefix warm.
    pub fn with_preserve_tools_on_summary(mut self, preserve: bool) -> Self {
        self.preserve_tools_on_summary = preserve;
        self
    }

    /// Active wire `reasoning_content` replay policy.
    pub fn reasoning_replay_mode(&self) -> ReasoningReplay {
        self.reasoning_replay
    }

    /// Whether this client replays historical `reasoning_content` across all turns.
    pub fn replays_reasoning(&self) -> bool {
        self.reasoning_replay == ReasoningReplay::All
    }

    /// `{base_url}/chat/completions`, tolerant of a trailing slash.
    fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.base_url.trim_end_matches('/'))
    }

    /// Send the request with retry/backoff, returning the streaming response
    /// once a success status is seen.
    async fn send_with_retry(
        &self,
        body: &RequestBody<'_>,
    ) -> Result<reqwest::Response, ProviderError> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let mut req = self.http.post(self.endpoint()).json(body);
            if let Some(key) = &self.api_key {
                req = req.bearer_auth(key);
            }

            let resp = req.send().await?;
            let status = resp.status();
            if status.is_success() {
                return Ok(resp);
            }

            let code = status.as_u16();
            // 402 (DeepSeek "Insufficient Balance") is terminal — never retry.
            if code == 402 {
                return Err(ProviderError::QuotaExhausted { status: code });
            }

            let retryable = code == 429 || status.is_server_error();
            if retryable && attempt < MAX_ATTEMPTS {
                let backoff = Duration::from_millis(500u64 * (1u64 << (attempt - 1)));
                tracing::warn!(
                    status = code,
                    attempt,
                    ?backoff,
                    "retryable provider error; backing off"
                );
                tokio::time::sleep(backoff).await;
                continue;
            }

            let body = resp.text().await.unwrap_or_default();
            return Err(if code == 429 {
                ProviderError::RateLimited
            } else {
                ProviderError::Status { status: code, body }
            });
        }
    }

    async fn stream_with_model(
        &self,
        target_model: &str,
        messages: &[Message],
        tools: &[ToolSpec],
        tool_choice: ToolChoice,
    ) -> Result<EventStream, ProviderError> {
        let body = RequestBody {
            model: target_model,
            reasoning_effort: self.reasoning_effort.as_deref(),
            messages: SerializedMessages {
                messages,
                reasoning_replay: self.reasoning_replay,
            },
            stream: true,
            // Ask the provider to append a final usage chunk to the stream.
            stream_options: StreamOptions {
                include_usage: true,
            },
            tools: if tools.is_empty() { None } else { Some(tools) },
            tool_choice: match tool_choice {
                // `auto` is the provider default; omit it rather than send it.
                ToolChoice::Auto => None,
                ToolChoice::None => Some("none"),
            },
        };

        let resp = self.send_with_retry(&body).await?;
        let ledger = self.ledger.clone();
        let profile = self.profile.clone();
        let model = target_model.to_string();
        let session_id = self.session_id.clone();

        let stream = try_stream! {
            let mut events = resp.bytes_stream().eventsource();
            while let Some(event) = events.next().await {
                let event = event.map_err(|e| ProviderError::Stream(e.to_string()))?;
                if event.data == "[DONE]" {
                    break;
                }
                let chunk: StreamChunk = serde_json::from_str(&event.data)
                    .map_err(|e| ProviderError::Decode(format!("{e}: {}", event.data)))?;

                if let Some(usage) = chunk.usage {
                    record_http_usage(
                        ledger.as_ref(),
                        &profile,
                        &model,
                        &session_id,
                        &usage,
                    );
                    yield StreamEvent::Usage(usage);
                }
                for choice in chunk.choices {
                    if let Some(r) = choice.delta.reasoning_content
                        && !r.is_empty()
                    {
                        yield StreamEvent::Reasoning(r);
                    }
                    if let Some(c) = choice.delta.content
                        && !c.is_empty()
                    {
                        yield StreamEvent::Content(c);
                    }
                    if let Some(calls) = choice.delta.tool_calls {
                        for call in calls {
                            let (name, arguments) = match call.function {
                                Some(f) => (f.name, f.arguments.unwrap_or_default()),
                                None => (None, String::new()),
                            };
                            yield StreamEvent::ToolCallDelta {
                                index: call.index,
                                id: call.id,
                                name,
                                arguments,
                            };
                        }
                    }
                    if let Some(reason) = choice.finish_reason {
                        yield StreamEvent::Finish(FinishReason::parse(&reason));
                    }
                }
            }
        };

        Ok(Box::pin(stream))
    }
}

impl Provider for OpenAiCompatible {
    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        tool_choice: ToolChoice,
    ) -> Result<EventStream, ProviderError> {
        self.stream_with_model(&self.model, messages, tools, tool_choice)
            .await
    }

    async fn chat_stream_with_model(
        &self,
        model: &str,
        messages: &[Message],
        tools: &[ToolSpec],
        tool_choice: ToolChoice,
    ) -> Result<EventStream, ProviderError> {
        self.stream_with_model(model, messages, tools, tool_choice)
            .await
    }

    fn preserve_tools_on_summary(&self) -> bool {
        self.preserve_tools_on_summary
    }
}

fn record_http_usage(
    ledger: Option<&SpendLedger>,
    profile: &str,
    model: &str,
    session_id: &StdMutex<Option<String>>,
    usage: &Usage,
) {
    let has_tokens = usage.prompt_tokens > 0
        || usage.completion_tokens > 0
        || usage.total_tokens > 0
        || usage.prompt_cache_hit_tokens > 0;
    if !has_tokens {
        return;
    }
    let Some(ledger) = ledger else {
        return;
    };
    let sid = session_id.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let cost = crate::pricing::estimate_usd(model, usage).unwrap_or(0.0);
    if let Err(e) = ledger.record(profile, model, sid.as_deref(), usage, cost) {
        tracing::warn!(error = %e, profile, model, "failed to record HTTP usage");
    }
}

#[derive(Serialize)]
struct RequestBody<'a> {
    model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    messages: SerializedMessages<'a>,
    stream: bool,
    stream_options: StreamOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<&'a [ToolSpec]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'static str>,
}

fn is_reasoning_boundary_user_turn(message: &Message) -> bool {
    message.role == "user"
        && !message
            .content
            .as_deref()
            .is_some_and(|c| c.trim_start().starts_with("<runtime_state_update>"))
}

struct SerializedMessages<'a> {
    messages: &'a [Message],
    reasoning_replay: ReasoningReplay,
}

impl Serialize for SerializedMessages<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let last_user_idx = self
            .messages
            .iter()
            .rposition(is_reasoning_boundary_user_turn);
        self.messages
            .iter()
            .enumerate()
            .map(|(idx, message)| {
                let include_reasoning = match self.reasoning_replay {
                    ReasoningReplay::All => true,
                    ReasoningReplay::AfterLastUser => last_user_idx.is_some_and(|lu| idx >= lu),
                    ReasoningReplay::None => false,
                };
                OpenAiMessage::from_message(message, include_reasoning)
            })
            .collect::<Vec<_>>()
            .serialize(serializer)
    }
}

#[derive(Serialize)]
struct OpenAiMessage<'a> {
    role: &'a str,
    content: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<&'a [super::ToolCall]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<&'a str>,
}

impl<'a> OpenAiMessage<'a> {
    fn from_message(message: &'a Message, replay_reasoning: bool) -> Self {
        Self {
            role: &message.role,
            content: message.content.as_deref(),
            tool_calls: message.tool_calls.as_deref(),
            tool_call_id: message.tool_call_id.as_deref(),
            reasoning_content: replay_reasoning
                .then_some(message.reasoning_content.as_deref())
                .flatten(),
        }
    }
}

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

// --- streaming wire types (the SSE chunk shape) ---

#[derive(serde::Deserialize)]
struct StreamChunk {
    #[serde(default)]
    choices: Vec<ChunkChoice>,
    usage: Option<Usage>,
}

#[derive(serde::Deserialize)]
struct ChunkChoice {
    delta: Delta,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(serde::Deserialize)]
struct Delta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<ToolCallChunk>>,
}

#[derive(serde::Deserialize)]
struct ToolCallChunk {
    #[serde(default)]
    index: u32,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<FunctionChunk>,
}

#[derive(serde::Deserialize)]
struct FunctionChunk {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_normalizes_trailing_slash() {
        let p = OpenAiCompatible::new("https://api.deepseek.com/".into(), "m".into(), None);
        assert_eq!(p.endpoint(), "https://api.deepseek.com/chat/completions");
        let p2 = OpenAiCompatible::new("https://api.deepseek.com".into(), "m".into(), None);
        assert_eq!(p2.endpoint(), "https://api.deepseek.com/chat/completions");
    }

    #[test]
    fn reasoning_effort_builder_sets_the_vendor_option() {
        let p = OpenAiCompatible::new(
            "https://api.deepseek.com".into(),
            "deepseek-flash".into(),
            None,
        )
        .with_reasoning_effort("max");
        assert_eq!(p.reasoning_effort.as_deref(), Some("max"));
    }

    #[test]
    fn request_body_shape() {
        let msgs = vec![Message::user("hi")];
        let body = RequestBody {
            model: "deepseek-flash",
            reasoning_effort: Some("max"),
            messages: SerializedMessages {
                messages: &msgs,
                reasoning_replay: ReasoningReplay::All,
            },
            stream: true,
            stream_options: StreamOptions {
                include_usage: true,
            },
            tools: None,
            tool_choice: None,
        };
        let v = serde_json::to_value(&body).unwrap();
        assert_eq!(v["model"], "deepseek-flash");
        assert_eq!(v["reasoning_effort"], "max");
        assert_eq!(v["stream"], true);
        assert_eq!(v["stream_options"]["include_usage"], true);
        assert_eq!(v["messages"][0]["role"], "user");
        assert_eq!(v["messages"][0]["content"], "hi");
    }

    #[test]
    fn request_body_omits_the_internal_tool_error_flag() {
        let msgs = vec![Message::tool_error("c1", "[tool error] timeout")];
        let body = RequestBody {
            model: "deepseek-chat",
            reasoning_effort: None,
            messages: SerializedMessages {
                messages: &msgs,
                reasoning_replay: ReasoningReplay::All,
            },
            stream: true,
            stream_options: StreamOptions {
                include_usage: true,
            },
            tools: None,
            tool_choice: None,
        };
        let v = serde_json::to_value(&body).unwrap();
        assert_eq!(v["messages"][0]["role"], "tool");
        assert_eq!(v["messages"][0]["tool_call_id"], "c1");
        assert!(v["messages"][0].get("tool_result_error").is_none());
    }

    #[test]
    fn request_body_omits_tools_when_none() {
        let body = RequestBody {
            model: "m",
            reasoning_effort: None,
            messages: SerializedMessages {
                messages: &[],
                reasoning_replay: ReasoningReplay::All,
            },
            stream: true,
            stream_options: StreamOptions {
                include_usage: true,
            },
            tools: None,
            tool_choice: None,
        };
        let v = serde_json::to_value(&body).unwrap();
        assert!(v.get("tools").is_none());
        assert!(v.get("tool_choice").is_none());
        assert!(v.get("reasoning_effort").is_none());
    }

    #[test]
    fn request_body_includes_tools_and_choice() {
        let specs = vec![ToolSpec::function(
            "shell",
            "run a command",
            serde_json::json!({"type": "object"}),
        )];
        let body = RequestBody {
            model: "m",
            reasoning_effort: None,
            messages: SerializedMessages {
                messages: &[],
                reasoning_replay: ReasoningReplay::All,
            },
            stream: true,
            stream_options: StreamOptions {
                include_usage: true,
            },
            tools: Some(&specs),
            tool_choice: Some("none"),
        };
        let v = serde_json::to_value(&body).unwrap();
        assert_eq!(v["tools"][0]["type"], "function");
        assert_eq!(v["tools"][0]["function"]["name"], "shell");
        assert_eq!(v["tools"][0]["function"]["parameters"]["type"], "object");
        assert_eq!(v["tool_choice"], "none");
    }

    #[test]
    fn deepseek_replays_reasoning_while_llama_preserves_after_last_user_only() {
        let messages = vec![
            Message::system("sys"),
            Message::user("first task"),
            Message::assistant("t1 step").with_reasoning(Some("old-trace-1".into())),
            Message::tool("c1", "ok"),
            Message::assistant("t1 done").with_reasoning(Some("old-trace-2".into())),
            Message::user("second task"),
            Message::assistant("t2 step 1").with_reasoning(Some("active-trace-1".into())),
            Message::tool("c2", "ok"),
            Message::user("<runtime_state_update>\nrate_per_sec: 2.00\n</runtime_state_update>"),
            Message::assistant("t2 step 2").with_reasoning(Some("active-trace-2".into())),
            Message::tool("c3", "ok"),
        ];
        let specs = vec![ToolSpec::function(
            "shell",
            "run a command",
            serde_json::json!({"type": "object"}),
        )];

        // DeepSeek keeps wire reasoning_content replay enabled across every turn.
        let deepseek_body = RequestBody {
            model: "deepseek-flash",
            reasoning_effort: Some("max"),
            messages: SerializedMessages {
                messages: &messages,
                reasoning_replay: ReasoningReplay::All,
            },
            stream: true,
            stream_options: StreamOptions {
                include_usage: true,
            },
            tools: Some(&specs),
            tool_choice: None,
        };
        let ds_val = serde_json::to_value(&deepseek_body).unwrap();
        assert_eq!(ds_val["messages"][2]["reasoning_content"], "old-trace-1");
        assert_eq!(ds_val["messages"][4]["reasoning_content"], "old-trace-2");
        assert_eq!(ds_val["messages"][6]["reasoning_content"], "active-trace-1");
        assert_eq!(ds_val["messages"][9]["reasoning_content"], "active-trace-2");

        // llama.cpp / Qwen4 (`AfterLastUser`) strips settled reasoning strictly before
        // `last_user` ("second task" at idx 5) while keeping active tool-loop reasoning
        // on and after `last_user` (even across `<runtime_state_update>` blocks!).
        let llama_body = RequestBody {
            model: "son-of-anton-v9",
            reasoning_effort: None,
            messages: SerializedMessages {
                messages: &messages,
                reasoning_replay: ReasoningReplay::AfterLastUser,
            },
            stream: true,
            stream_options: StreamOptions {
                include_usage: true,
            },
            tools: Some(&specs),
            tool_choice: None,
        };
        let llama_val = serde_json::to_value(&llama_body).unwrap();
        assert_eq!(llama_val["model"], "son-of-anton-v9");
        assert!(llama_val["messages"][2].get("reasoning_content").is_none());
        assert!(llama_val["messages"][4].get("reasoning_content").is_none());
        assert_eq!(
            llama_val["messages"][6]["reasoning_content"],
            "active-trace-1"
        );
        assert_eq!(
            llama_val["messages"][9]["reasoning_content"],
            "active-trace-2"
        );
        assert_eq!(llama_val["tools"][0]["function"]["name"], "shell");
        assert_eq!(llama_val["stream_options"]["include_usage"], true);
        assert!(llama_val.get("reasoning_effort").is_none());
        // In-memory messages retain full-fidelity reasoning across all turns.
        assert_eq!(
            messages[2].reasoning_content.as_deref(),
            Some("old-trace-1")
        );

        // Explicit `None` strips reasoning across every assistant message.
        let none_body = RequestBody {
            model: "plain",
            reasoning_effort: None,
            messages: SerializedMessages {
                messages: &messages,
                reasoning_replay: ReasoningReplay::None,
            },
            stream: true,
            stream_options: StreamOptions {
                include_usage: true,
            },
            tools: None,
            tool_choice: None,
        };
        let none_val = serde_json::to_value(&none_body).unwrap();
        assert!(none_val["messages"][6].get("reasoning_content").is_none());
        assert!(none_val["messages"][9].get("reasoning_content").is_none());
    }

    #[test]
    fn builders_configure_llama_reasoning_and_summary_tool_flags() {
        let default_client =
            OpenAiCompatible::new("http://127.0.0.1:8081/v1".into(), "m".into(), None);
        assert!(default_client.replays_reasoning());
        assert_eq!(default_client.reasoning_replay_mode(), ReasoningReplay::All);
        assert!(!default_client.preserve_tools_on_summary());

        let llama_client = default_client
            .with_reasoning_replay_mode(ReasoningReplay::AfterLastUser)
            .with_preserve_tools_on_summary(true);
        assert!(!llama_client.replays_reasoning());
        assert_eq!(
            llama_client.reasoning_replay_mode(),
            ReasoningReplay::AfterLastUser
        );
        assert!(llama_client.preserve_tools_on_summary());
    }

    #[test]
    fn parse_chunk_content_and_reasoning() {
        let data = r#"{"choices":[{"delta":{"content":"hi","reasoning_content":"think"}}]}"#;
        let chunk: StreamChunk = serde_json::from_str(data).unwrap();
        assert_eq!(chunk.choices[0].delta.content.as_deref(), Some("hi"));
        assert_eq!(
            chunk.choices[0].delta.reasoning_content.as_deref(),
            Some("think")
        );
    }

    #[test]
    fn record_http_usage_persists_deepseek_tokens_cache_hits_and_estimated_cost() {
        let store = crate::session::Store::open_memory().unwrap();
        let ledger = SpendLedger::new(store.clone());
        let sid = StdMutex::new(Some("sess-ds-1".to_string()));
        let usage = Usage {
            prompt_tokens: 1_000_000,
            completion_tokens: 100_000,
            total_tokens: 1_100_000,
            prompt_cache_hit_tokens: 900_000,
            prompt_cache_miss_tokens: 100_000,
        };
        record_http_usage(Some(&ledger), "deepseek", "deepseek-flash", &sid, &usage);
        // Zero-token chunks must not pollute the spend table.
        record_http_usage(
            Some(&ledger),
            "deepseek",
            "deepseek-flash",
            &sid,
            &Usage::default(),
        );
        // Local llama profile records tokens with $0 cost.
        let local_usage = Usage {
            prompt_tokens: 2048,
            completion_tokens: 256,
            total_tokens: 2304,
            prompt_cache_hit_tokens: 1024,
            prompt_cache_miss_tokens: 1024,
        };
        record_http_usage(
            Some(&ledger),
            "llama",
            "son-of-anton-v8",
            &StdMutex::new(None),
            &local_usage,
        );

        let rows = store.spend_rows(None, None).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].profile, "deepseek");
        assert_eq!(rows[0].model, "deepseek-flash");
        assert_eq!(rows[0].session_id.as_deref(), Some("sess-ds-1"));
        assert_eq!(rows[0].prompt_tokens, 1_000_000);
        assert_eq!(rows[0].cache_read_tokens, 900_000);
        assert_eq!(rows[0].completion_tokens, 100_000);
        assert!(rows[0].cost_usd > 0.0);

        assert_eq!(rows[1].profile, "llama");
        assert_eq!(rows[1].model, "son-of-anton-v8");
        assert!(rows[1].session_id.is_none());
        assert_eq!(rows[1].cache_read_tokens, 1024);
        assert_eq!(rows[1].cost_usd, 0.0);
    }

    #[test]
    fn parse_final_usage_chunk_with_empty_choices() {
        let data =
            r#"{"choices":[],"usage":{"prompt_tokens":5,"completion_tokens":7,"total_tokens":12}}"#;
        let chunk: StreamChunk = serde_json::from_str(data).unwrap();
        assert!(chunk.choices.is_empty());
        assert_eq!(chunk.usage.unwrap().total_tokens, 12);
    }

    #[test]
    fn parse_tool_call_delta_chunk() {
        let data = r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"shell","arguments":"{\"command\":\"ls\"}"}}]},"finish_reason":"tool_calls"}]}"#;
        let chunk: StreamChunk = serde_json::from_str(data).unwrap();
        let choice = &chunk.choices[0];
        assert_eq!(choice.finish_reason.as_deref(), Some("tool_calls"));
        let tc = &choice.delta.tool_calls.as_ref().unwrap()[0];
        assert_eq!(tc.index, 0);
        assert_eq!(tc.id.as_deref(), Some("call_1"));
        let f = tc.function.as_ref().unwrap();
        assert_eq!(f.name.as_deref(), Some("shell"));
        assert_eq!(f.arguments.as_deref(), Some(r#"{"command":"ls"}"#));
    }
}
