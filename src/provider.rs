//! Provider abstraction: the boundary between berserker and any model API.
//!
//! Everything targets the OpenAI-compatible chat-completions contract, so one
//! implementation ([`openai::OpenAiCompatible`]) reaches DeepSeek, OpenRouter,
//! OpenAI, and local servers, including runtime-discovered llama.cpp servers,
//! selected by [`profile::Profile`]. Phase 1 made it
//! stream; Phase 2 widens the event stream to the tool-call lifecycle and lets a
//! request carry tool definitions, so the agent loop can act.
//!
//! One profile is not HTTP: [`Profile::Mythos`] goes through the Claude Agent SDK
//! bridge ([`bridge::MythosBridge`], ROADMAP Slice 7e), translated into the same
//! [`StreamEvent`] vocabulary so the loop is provider-agnostic.

pub mod bridge;
pub mod llama;
pub mod openai;
pub mod profile;

use std::pin::Pin;

use futures_util::Stream;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use bridge::{BridgeConfig, DEFAULT_EFFORT, EFFORT_LEVELS, MythosBridge, resolve_workspace_id};
pub use openai::{OpenAiCompatible, ReasoningReplay};
pub use profile::Profile;

/// One chat message in the OpenAI format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    /// `None` only on an assistant turn that is purely tool calls (serialized as
    /// `null`, which the contract allows); every other message carries text.
    #[serde(default)]
    pub content: Option<String>,
    /// Present on an assistant turn that calls tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    /// Present on a `role = "tool"` result: which call it answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Provider-neutral error bit for a tool result. The Mythos bridge maps this
    /// to the SDK's `is_error`; the OpenAI wire serializer deliberately omits it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub tool_result_error: bool,
    /// Retained/pinned across lossless context-window rotations (`ContextMode::Rotate`).
    /// Omitted from wire requests and persisted only when `true`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub retained: bool,
    /// Thinking-mode trace (DeepSeek `reasoning_content`): captured on assistant
    /// turns and sent back on later requests. DeepSeek's thinking mode rejects a
    /// continuation whose prior assistant turn dropped it, so this must round-trip
    /// through history and the session store. `None`/absent on other roles and on
    /// providers that emit no reasoning (then it is omitted from the wire).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
}

impl Message {
    pub fn user(content: impl Into<String>) -> Self {
        Message {
            role: "user".into(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: None,
            tool_result_error: false,
            retained: false,
            reasoning_content: None,
        }
    }
    pub fn assistant(content: impl Into<String>) -> Self {
        Message {
            role: "assistant".into(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: None,
            tool_result_error: false,
            retained: false,
            reasoning_content: None,
        }
    }
    /// An assistant turn that invoked tools (its text may be empty → `None`).
    pub fn assistant_tool_calls(content: Option<String>, tool_calls: Vec<ToolCall>) -> Self {
        Message {
            role: "assistant".into(),
            content,
            tool_calls: Some(tool_calls),
            tool_call_id: None,
            tool_result_error: false,
            retained: false,
            reasoning_content: None,
        }
    }
    /// A tool result answering the call with id `tool_call_id`.
    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Message {
            role: "tool".into(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: Some(tool_call_id.into()),
            tool_result_error: false,
            retained: false,
            reasoning_content: None,
        }
    }
    /// A failed tool result. It remains a normal `role = "tool"` message for
    /// OpenAI-compatible providers and carries `is_error=true` through Mythos.
    pub fn tool_error(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        let mut message = Self::tool(tool_call_id, content);
        message.tool_result_error = true;
        message
    }
    /// A system message (the layered prompt is rendered into one of these).
    pub fn system(content: impl Into<String>) -> Self {
        Message {
            role: "system".into(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: None,
            tool_result_error: false,
            retained: false,
            reasoning_content: None,
        }
    }

    /// Mark this message as retained/pinned across lossless window rotations.
    pub fn with_retained(mut self, retained: bool) -> Self {
        self.retained = retained;
        self
    }

    /// Attach a thinking-mode trace to this (assistant) message. Empty reasoning
    /// is treated as absent, so a non-thinking turn stays clean on the wire.
    pub fn with_reasoning(mut self, reasoning: Option<String>) -> Self {
        self.reasoning_content = reasoning.filter(|r| !r.is_empty());
        self
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// A tool call emitted by the model (OpenAI `tool_calls[]` shape).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type", default = "function_kind")]
    pub kind: String,
    pub function: FunctionCall,
}

fn function_kind() -> String {
    "function".into()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    /// JSON-encoded arguments — a string on the wire, parsed by the tool.
    pub arguments: String,
}

/// A tool definition advertised to the model (OpenAI `tools[]` shape).
#[derive(Debug, Clone, Serialize)]
pub struct ToolSpec {
    #[serde(rename = "type")]
    pub kind: String,
    pub function: ToolFunctionSpec,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolFunctionSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

impl ToolSpec {
    pub fn function(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: Value,
    ) -> Self {
        ToolSpec {
            kind: "function".into(),
            function: ToolFunctionSpec {
                name: name.into(),
                description: description.into(),
                parameters,
            },
        }
    }
}

/// Whether the model may call tools this turn. `None` forces a text-only answer
/// (used for the loop's wrap-up turn at the tool-round budget).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolChoice {
    Auto,
    None,
}

/// Token accounting returned by the provider.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    /// DeepSeek-specific: prompt tokens served from the context cache (cheap).
    #[serde(default)]
    pub prompt_cache_hit_tokens: u64,
    /// DeepSeek-specific: prompt tokens not in cache (full price).
    #[serde(default)]
    pub prompt_cache_miss_tokens: u64,
}

/// Token counters for one provider response while a larger SDK-owned turn is
/// still in flight.
///
/// Mythos can produce several of these responses around tool pauses before its
/// final [`Usage`] and exact cost arrive. These counters are display-only: they
/// drive provisional cost and visible-turn I/O, but must never be folded into
/// authoritative session totals or spend-ledger rows.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
pub struct ResponseUsage {
    #[serde(default)]
    pub uncached_input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_input_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    #[serde(default)]
    pub cache_creation_5m_input_tokens: u64,
    #[serde(default)]
    pub cache_creation_1h_input_tokens: u64,
}

impl ResponseUsage {
    pub fn is_empty(&self) -> bool {
        self.uncached_input_tokens == 0
            && self.output_tokens == 0
            && self.cache_read_input_tokens == 0
            && self.cache_creation_input_tokens == 0
            && self.cache_creation_5m_input_tokens == 0
            && self.cache_creation_1h_input_tokens == 0
    }
}

/// Input/output composition of one provider-reported context reading.
///
/// This describes the latest individual model response, not cumulative turn
/// usage. Construction is checked against the accompanying `used` total so a
/// malformed or half-populated bridge event can never produce a fabricated
/// footer split.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextSplit {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl ContextSplit {
    pub fn checked(used: u64, input_tokens: u64, output_tokens: u64) -> Option<Self> {
        input_tokens
            .checked_add(output_tokens)
            .filter(|total| *total == used)
            .map(|_| Self {
                input_tokens,
                output_tokens,
            })
    }
}

/// Provider state recovered while forcing a clean boundary after a capped or
/// cancelled turn.
///
/// Most HTTP-compatible providers are already settled once their response
/// stream ends, so their default handoff is empty. Stateful providers (Mythos)
/// use this to interrupt an SDK turn that is paused inside tool handlers while
/// preserving any final usage, spend, cap, or refusal signal.
#[derive(Debug, Default)]
pub struct ProviderHandoff {
    pub usage: Usage,
    /// Run-cumulative spend after the interrupted turn, when reported.
    pub cost_usd: Option<f64>,
    pub cost_cap_usd: Option<f64>,
    /// A cost warning crossed while settling: `(spent, cap, percent)`.
    pub cost_warning: Option<(f64, f64, u32)>,
    pub cost_cap: bool,
    pub refusal: Option<String>,
}

/// Why the model stopped generating this turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinishReason {
    Stop,
    ToolCalls,
    Length,
    ContentFilter,
    /// The provider's per-run cost cap stopped the turn (Mythos via the SDK).
    CostCap,
    Other(String),
}

impl FinishReason {
    pub fn parse(s: &str) -> Self {
        match s {
            "stop" => FinishReason::Stop,
            "tool_calls" => FinishReason::ToolCalls,
            "length" => FinishReason::Length,
            "content_filter" => FinishReason::ContentFilter,
            other => FinishReason::Other(other.to_string()),
        }
    }
}

/// A single item in a streamed completion.
#[derive(Debug, Clone)]
pub enum StreamEvent {
    /// A chunk of reasoning/thinking (e.g. deepseek-reasoner), kept separate from
    /// the answer so it can be shown — and later redacted — independently.
    Reasoning(String),
    /// A chunk of the answer text.
    Content(String),
    /// A streamed fragment of a tool call, keyed by its position in the
    /// response's `tool_calls` array. `id`/`name` arrive on the first fragment
    /// for an index; `arguments` accumulates across fragments.
    ToolCallDelta {
        index: u32,
        id: Option<String>,
        name: Option<String>,
        arguments: String,
    },
    /// The model finished this turn.
    Finish(FinishReason),
    /// Cumulative real spend after a completed provider turn, when the provider
    /// can report it (Mythos via the SDK). `warning_percent` is set on the turn
    /// that crossed a 50/80 cap threshold, so a sink can notify once.
    Cost {
        spent_usd: f64,
        cap_usd: Option<f64>,
        warning_percent: Option<u32>,
    },
    /// Latest provider-reported context occupancy. SDK-backed providers can
    /// report this for an individual model response; native HTTP providers use
    /// the agent's existing pre-request estimate instead.
    Context {
        used: u64,
        window: u64,
        split: Option<ContextSplit>,
    },
    /// Usage for one response inside an SDK-owned turn. Unlike [`Self::Usage`],
    /// this may arrive repeatedly around tool pauses and drives live pending
    /// cost plus provisional visible-turn I/O. The final [`Self::Usage`] event
    /// replaces the I/O aggregate at settlement.
    ResponseUsage(ResponseUsage),
    /// The provider refused the request. `category` is the API's
    /// `stop_details.category` when available, else `"unspecified"`. Surfaced,
    /// never rerouted; the agent runs no tools for this turn.
    Refusal { category: String },
    /// Final token accounting (arrives once, near the end of the stream).
    Usage(Usage),
}

/// Errors a provider can surface.
///
/// `QuotaExhausted` is terminal (real credit exhaustion — don't retry);
/// `RateLimited` (429) and 5xx `Status` errors are retryable and handled inside
/// the client before the first event is yielded.
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("HTTP transport error: {0}")]
    Transport(#[from] reqwest::Error),
    #[error("provider returned HTTP {status}: {body}")]
    Status { status: u16, body: String },
    #[error("rate limited (HTTP 429)")]
    RateLimited,
    #[error("quota/credits exhausted (HTTP {status})")]
    QuotaExhausted { status: u16 },
    #[error("malformed response: {0}")]
    Decode(String),
    #[error(
        "Mythos authentication is required. Run `bsk-mythos-auth` for Berserker's isolated Claude profile, or run `claude auth login --console` for the same CLAUDE_CONFIG_DIR, then retry in Berserker."
    )]
    AuthRequired,
    #[error("stream error: {0}")]
    Stream(String),
}

impl ProviderError {
    pub fn is_auth_required(&self) -> bool {
        matches!(self, ProviderError::AuthRequired)
    }

    /// Whether this looks like the provider rejecting the request for exceeding
    /// the model's context length (a 400 mentioning a context/length limit), so
    /// the loop can compact harder and retry instead of giving up.
    pub fn is_context_overflow(&self) -> bool {
        let ProviderError::Status { status: 400, body } = self else {
            return false;
        };
        let b = body.to_lowercase();
        b.contains("context length")
            || b.contains("maximum context")
            || b.contains("context_length")
            || b.contains("too long")
            || b.contains("reduce the length")
    }
}

/// A boxed stream of completion events.
pub type EventStream = Pin<Box<dyn Stream<Item = Result<StreamEvent, ProviderError>> + Send>>;

/// The model-API boundary: stream a chat completion, optionally advertising
/// tools the model may call.
#[allow(async_fn_in_trait)]
pub trait Provider: Send + Sync {
    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        tool_choice: ToolChoice,
    ) -> Result<EventStream, ProviderError>;

    /// Stream a completion overriding the model identifier (used for
    /// `[context].compact_model` fallback during summarization). Providers that
    /// cannot override the active model fall back to [`Self::chat_stream`].
    async fn chat_stream_with_model(
        &self,
        model: &str,
        messages: &[Message],
        tools: &[ToolSpec],
        tool_choice: ToolChoice,
    ) -> Result<EventStream, ProviderError> {
        let _ = model;
        self.chat_stream(messages, tools, tool_choice).await
    }

    /// End any stateful provider turn that still owns unanswered tool calls.
    ///
    /// The agent invokes this after refusing a post-budget request, or after a
    /// caller drops an in-flight run on cancellation. Implementations must leave
    /// the next request at a clean provider boundary.
    async fn settle_tool_boundary(&self) -> Result<ProviderHandoff, ProviderError> {
        Ok(ProviderHandoff::default())
    }

    /// Coarse provider family for the privacy-safe diagnostic journal. Custom
    /// and test providers use the HTTP-compatible default unless overridden.
    fn diagnostic_kind(&self) -> crate::diagnostics::ProviderKind {
        crate::diagnostics::ProviderKind::OpenAiCompatible
    }

    /// Whether internal compaction summary requests should keep advertising the
    /// active tool schema alongside `ToolChoice::None`. Local `llama.cpp`
    /// templates inject `<tools>` into the token-0 system prefix, so dropping
    /// `tools` during compaction invalidates the entire KV cache; Mythos keys
    /// tool activation on `!tools.is_empty()` and keeps this `false`.
    fn preserve_tools_on_summary(&self) -> bool {
        false
    }

    /// Whether the provider manages its own conversation window, compaction,
    /// and live `StreamEvent::Context` measurements (true for the Mythos SDK
    /// bridge). When `true`, the Rust agent loop skips local `len/4`
    /// `on_context_estimate` emissions and local auto-compaction/trimming so it
    /// never overwrites the SDK's real occupancy gauge or trims out from under it.
    fn manages_own_context(&self) -> bool {
        false
    }
}

/// The runtime-selected provider. OpenAI-compatible profiles keep the native
/// path; Mythos goes through the Claude Agent SDK bridge (Slice 7e). The agent
/// loop stays generic over [`Provider`], so this is the only dispatch point.
pub enum AnyProvider {
    OpenAi(OpenAiCompatible),
    Mythos(MythosBridge),
}

impl AnyProvider {
    /// Attach this run to a persisted session id (spend-ledger attribution).
    pub fn set_session_id(&self, id: &str) {
        crate::diagnostics::attach_session(id);
        match self {
            AnyProvider::OpenAi(provider) => provider.set_session_id(id),
            AnyProvider::Mythos(provider) => provider.set_session_id(id),
        }
    }

    /// The total per-run cost cap in force, if any (Mythos only).
    pub fn cost_cap_usd(&self) -> Option<f64> {
        match self {
            AnyProvider::Mythos(provider) => provider.cap_usd(),
            AnyProvider::OpenAi(_) => None,
        }
    }
}

impl Provider for AnyProvider {
    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        tool_choice: ToolChoice,
    ) -> Result<EventStream, ProviderError> {
        match self {
            AnyProvider::OpenAi(provider) => {
                provider.chat_stream(messages, tools, tool_choice).await
            }
            AnyProvider::Mythos(provider) => {
                provider.chat_stream(messages, tools, tool_choice).await
            }
        }
    }

    async fn chat_stream_with_model(
        &self,
        model: &str,
        messages: &[Message],
        tools: &[ToolSpec],
        tool_choice: ToolChoice,
    ) -> Result<EventStream, ProviderError> {
        match self {
            AnyProvider::OpenAi(provider) => {
                provider
                    .chat_stream_with_model(model, messages, tools, tool_choice)
                    .await
            }
            AnyProvider::Mythos(provider) => {
                provider
                    .chat_stream_with_model(model, messages, tools, tool_choice)
                    .await
            }
        }
    }

    async fn settle_tool_boundary(&self) -> Result<ProviderHandoff, ProviderError> {
        match self {
            AnyProvider::OpenAi(provider) => provider.settle_tool_boundary().await,
            AnyProvider::Mythos(provider) => provider.settle_tool_boundary().await,
        }
    }

    fn diagnostic_kind(&self) -> crate::diagnostics::ProviderKind {
        match self {
            AnyProvider::OpenAi(_) => crate::diagnostics::ProviderKind::OpenAiCompatible,
            AnyProvider::Mythos(_) => crate::diagnostics::ProviderKind::Mythos,
        }
    }

    fn preserve_tools_on_summary(&self) -> bool {
        match self {
            AnyProvider::OpenAi(provider) => provider.preserve_tools_on_summary(),
            AnyProvider::Mythos(provider) => provider.preserve_tools_on_summary(),
        }
    }

    fn manages_own_context(&self) -> bool {
        match self {
            AnyProvider::OpenAi(provider) => provider.manages_own_context(),
            AnyProvider::Mythos(provider) => provider.manages_own_context(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_constructors_set_roles() {
        assert_eq!(Message::user("x").role, "user");
        assert_eq!(Message::assistant("x").role, "assistant");
        assert_eq!(Message::tool("id", "out").role, "tool");
    }

    #[test]
    fn plain_message_omits_tool_fields() {
        let v = serde_json::to_value(Message::user("hi")).unwrap();
        assert_eq!(v["content"], "hi");
        assert!(v.get("tool_calls").is_none());
        assert!(v.get("tool_call_id").is_none());
    }

    #[test]
    fn tool_only_assistant_serializes_null_content() {
        let m = Message::assistant_tool_calls(
            None,
            vec![ToolCall {
                id: "c1".into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "shell".into(),
                    arguments: "{}".into(),
                },
            }],
        );
        let v = serde_json::to_value(&m).unwrap();
        assert!(v["content"].is_null());
        assert_eq!(v["tool_calls"][0]["id"], "c1");
        assert_eq!(v["tool_calls"][0]["type"], "function");
        assert_eq!(v["tool_calls"][0]["function"]["name"], "shell");
    }

    #[test]
    fn tool_result_carries_call_id() {
        let v = serde_json::to_value(Message::tool("c1", "output")).unwrap();
        assert_eq!(v["role"], "tool");
        assert_eq!(v["content"], "output");
        assert_eq!(v["tool_call_id"], "c1");
        assert!(v.get("tool_result_error").is_none());

        let error = serde_json::to_value(Message::tool_error("c2", "failed")).unwrap();
        assert_eq!(error["tool_call_id"], "c2");
        assert_eq!(error["tool_result_error"], true);
    }

    #[test]
    fn finish_reason_parse() {
        assert_eq!(FinishReason::parse("stop"), FinishReason::Stop);
        assert_eq!(FinishReason::parse("tool_calls"), FinishReason::ToolCalls);
        assert_eq!(FinishReason::parse("length"), FinishReason::Length);
        assert_eq!(
            FinishReason::parse("weird"),
            FinishReason::Other("weird".into())
        );
    }

    #[test]
    fn reasoning_content_round_trips_on_assistant() {
        // Thinking mode requires reasoning_content back on the wire and through
        // the session store — so it must serialize and deserialize unchanged.
        let m = Message::assistant("answer").with_reasoning(Some("because".into()));
        let v = serde_json::to_value(&m).unwrap();
        assert_eq!(v["reasoning_content"], "because");
        let back: Message = serde_json::from_value(v).unwrap();
        assert_eq!(back.reasoning_content.as_deref(), Some("because"));
        assert_eq!(back, m);
    }

    #[test]
    fn reasoning_content_omitted_when_absent_or_empty() {
        let v = serde_json::to_value(Message::user("hi")).unwrap();
        assert!(v.get("reasoning_content").is_none());
        // Empty reasoning is treated as absent, so a non-thinking turn stays clean.
        let m = Message::assistant("a").with_reasoning(Some(String::new()));
        assert!(m.reasoning_content.is_none());
        assert!(
            serde_json::to_value(&m)
                .unwrap()
                .get("reasoning_content")
                .is_none()
        );
    }

    #[test]
    fn detects_context_overflow_400() {
        let overflow = ProviderError::Status {
            status: 400,
            body: "This model's maximum context length is 1048576 tokens".into(),
        };
        assert!(overflow.is_context_overflow());
        let other_400 = ProviderError::Status {
            status: 400,
            body: "invalid api key".into(),
        };
        assert!(!other_400.is_context_overflow());
        assert!(!ProviderError::RateLimited.is_context_overflow());
    }
}
