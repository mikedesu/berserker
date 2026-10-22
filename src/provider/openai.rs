//! OpenAI-compatible chat client: SSE streaming, with retry/backoff on
//! transient failures (429 / 5xx) and a terminal `QuotaExhausted` on real
//! credit exhaustion (HTTP 402) — the distinction ARTEX draws so only genuine
//! exhaustion would trigger failover, not rate-limiting.

use std::time::Duration;

use async_stream::try_stream;
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde::Serialize;

use super::{EventStream, Message, Provider, ProviderError, StreamEvent, Usage};

/// Max attempts to establish the request (before the first event) on a
/// retryable failure. Retries happen only in this "safe window".
const MAX_ATTEMPTS: u32 = 3;

pub struct OpenAiCompatible {
    base_url: String,
    model: String,
    api_key: Option<String>,
    http: reqwest::Client,
}

impl OpenAiCompatible {
    pub fn new(base_url: String, model: String, api_key: Option<String>) -> Self {
        OpenAiCompatible {
            base_url,
            model,
            api_key,
            http: reqwest::Client::new(),
        }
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
    async fn chat_stream(&self, messages: &[Message]) -> Result<EventStream, ProviderError> {
        let body = RequestBody {
            model: &self.model,
            messages,
            stream: true,
            // Ask the provider to append a final usage chunk to the stream.
            stream_options: StreamOptions {
                include_usage: true,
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
                }
            }
        };

        Ok(Box::pin(stream))
    }
}

#[derive(Serialize)]
struct RequestBody<'a> {
    model: &'a str,
    messages: &'a [Message],
    stream: bool,
    stream_options: StreamOptions,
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
}

#[derive(serde::Deserialize)]
struct Delta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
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
    fn request_body_shape() {
        let msgs = vec![Message::user("hi")];
        let body = RequestBody {
            model: "deepseek-chat",
            messages: &msgs,
            stream: true,
            stream_options: StreamOptions {
                include_usage: true,
            },
        };
        let v = serde_json::to_value(&body).unwrap();
        assert_eq!(v["model"], "deepseek-chat");
        assert_eq!(v["stream"], true);
        assert_eq!(v["stream_options"]["include_usage"], true);
        assert_eq!(v["messages"][0]["role"], "user");
        assert_eq!(v["messages"][0]["content"], "hi");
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
}
