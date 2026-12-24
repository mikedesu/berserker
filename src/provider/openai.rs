//! OpenAI-compatible chat client: SSE streaming, with retry/backoff on
//! transient failures (429 / 5xx) and a terminal `QuotaExhausted` on real
//! credit exhaustion (HTTP 402) — the distinction ARTEX draws so only genuine
//! exhaustion would trigger failover, not rate-limiting.

use std::time::Duration;

use async_stream::try_stream;
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde::{Serialize, Serializer};

use super::{
    EventStream, FinishReason, Message, Provider, ProviderError, StreamEvent, ToolChoice, ToolSpec,
    Usage,
};

/// Max attempts to establish the request (before the first event) on a
/// retryable failure. Retries happen only in this "safe window".
const MAX_ATTEMPTS: u32 = 3;

pub struct OpenAiCompatible {
    base_url: String,
    model: String,
    api_key: Option<String>,
    reasoning_effort: Option<String>,
    http: reqwest::Client,
}

impl OpenAiCompatible {
    pub fn new(base_url: String, model: String, api_key: Option<String>) -> Self {
        OpenAiCompatible {
            base_url,
            model,
            api_key,
            reasoning_effort: None,
            http: reqwest::Client::new(),
        }
    }

    /// Add an OpenAI-format `reasoning_effort` request field. The runtime wires
    /// this only for the direct DeepSeek profile so generic compatible servers
    /// are not forced to accept a vendor-specific option.
    pub fn with_reasoning_effort(mut self, effort: impl Into<String>) -> Self {
        self.reasoning_effort = Some(effort.into());
        self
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
}

impl Provider for OpenAiCompatible {
    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        tool_choice: ToolChoice,
    ) -> Result<EventStream, ProviderError> {
        let body = RequestBody {
            model: &self.model,
            reasoning_effort: self.reasoning_effort.as_deref(),
            messages,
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

#[derive(Serialize)]
struct RequestBody<'a> {
    model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    #[serde(serialize_with = "serialize_messages")]
    messages: &'a [Message],
    stream: bool,
    stream_options: StreamOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<&'a [ToolSpec]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'static str>,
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

impl<'a> From<&'a Message> for OpenAiMessage<'a> {
    fn from(message: &'a Message) -> Self {
        Self {
            role: &message.role,
            content: message.content.as_deref(),
            tool_calls: message.tool_calls.as_deref(),
            tool_call_id: message.tool_call_id.as_deref(),
            reasoning_content: message.reasoning_content.as_deref(),
        }
    }
}

fn serialize_messages<S>(messages: &&[Message], serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    messages
        .iter()
        .map(OpenAiMessage::from)
        .collect::<Vec<_>>()
        .serialize(serializer)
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
            messages: &msgs,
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
            messages: &msgs,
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
            messages: &[],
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
            messages: &[],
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
    fn llama_alias_uses_native_tools_and_replays_reasoning_without_effort_override() {
        let messages = vec![Message::assistant("working").with_reasoning(Some("trace".into()))];
        let specs = vec![ToolSpec::function(
            "shell",
            "run a command",
            serde_json::json!({"type": "object"}),
        )];
        let body = RequestBody {
            model: "qwen4-sec-v7",
            reasoning_effort: None,
            messages: &messages,
            stream: true,
            stream_options: StreamOptions {
                include_usage: true,
            },
            tools: Some(&specs),
            tool_choice: None,
        };
        let value = serde_json::to_value(&body).unwrap();
        assert_eq!(value["model"], "qwen4-sec-v7");
        assert_eq!(value["messages"][0]["reasoning_content"], "trace");
        assert_eq!(value["tools"][0]["function"]["name"], "shell");
        assert_eq!(value["stream_options"]["include_usage"], true);
        assert!(value.get("reasoning_effort").is_none());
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
