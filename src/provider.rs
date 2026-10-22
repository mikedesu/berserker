//! Minimal OpenAI-compatible chat client (Phase 0: non-streaming, one call).
//!
//! This is deliberately a plain struct, not yet the `Provider` trait from the
//! roadmap — Phase 1 refactors it into a trait + streaming. The wire types here
//! are the OpenAI Chat Completions contract that DeepSeek, OpenRouter, OpenAI,
//! and local servers all speak.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// One chat message in the OpenAI format.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub content: String,
}

impl Message {
    pub fn user(content: impl Into<String>) -> Self {
        Message {
            role: "user".into(),
            content: content.into(),
        }
    }
}

/// Request body for `POST /chat/completions`.
#[derive(Debug, Serialize)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub stream: bool,
}

/// Response body (only the fields we need; unknown fields are ignored).
#[derive(Debug, Deserialize)]
pub struct ChatResponse {
    #[serde(default)]
    pub choices: Vec<Choice>,
    pub usage: Option<Usage>,
}

#[derive(Debug, Deserialize)]
pub struct Choice {
    pub message: Message,
    #[serde(default)]
    pub finish_reason: Option<String>,
}

/// Token accounting returned by the provider.
#[derive(Debug, Clone, Copy, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
}

/// A configured client for one OpenAI-compatible endpoint.
pub struct Provider {
    base_url: String,
    model: String,
    api_key: String,
    http: reqwest::Client,
}

impl Provider {
    pub fn new(base_url: String, model: String, api_key: String) -> Self {
        Provider {
            base_url,
            model,
            api_key,
            http: reqwest::Client::new(),
        }
    }

    /// `{base_url}/chat/completions`, tolerant of a trailing slash on base_url.
    fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.base_url.trim_end_matches('/'))
    }

    /// Send one non-streaming completion and return (content, usage).
    pub async fn chat_once(&self, messages: Vec<Message>) -> Result<(String, Option<Usage>)> {
        let req = ChatRequest {
            model: self.model.clone(),
            messages,
            stream: false,
        };

        let resp = self
            .http
            .post(self.endpoint())
            .bearer_auth(&self.api_key)
            .json(&req)
            .send()
            .await
            .context("sending request to provider")?;

        let status = resp.status();
        let body = resp.text().await.context("reading response body")?;

        if !status.is_success() {
            // Body may carry the provider's error detail — surface it, but note
            // it could echo request content, so this is not stream-safe output.
            bail!("provider returned HTTP {status}: {body}");
        }

        let parsed: ChatResponse = serde_json::from_str(&body)
            .with_context(|| format!("parsing provider response body: {body}"))?;

        let choice = parsed
            .choices
            .into_iter()
            .next()
            .context("provider returned no choices")?;

        // Anything but "stop" means the reply may be cut off (e.g. "length").
        if let Some(reason) = &choice.finish_reason
            && reason != "stop"
        {
            tracing::warn!(finish_reason = %reason, "completion did not stop cleanly (possibly truncated)");
        }

        Ok((choice.message.content, parsed.usage))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_body_shape() {
        let req = ChatRequest {
            model: "deepseek-chat".into(),
            messages: vec![Message::user("hi")],
            stream: false,
        };
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["model"], "deepseek-chat");
        assert_eq!(v["stream"], false);
        assert_eq!(v["messages"][0]["role"], "user");
        assert_eq!(v["messages"][0]["content"], "hi");
    }

    #[test]
    fn endpoint_normalizes_trailing_slash() {
        let p = Provider::new("https://api.deepseek.com/".into(), "m".into(), "k".into());
        assert_eq!(p.endpoint(), "https://api.deepseek.com/chat/completions");
        let p2 = Provider::new("https://api.deepseek.com".into(), "m".into(), "k".into());
        assert_eq!(p2.endpoint(), "https://api.deepseek.com/chat/completions");
    }

    #[test]
    fn parse_response_extracts_content_and_usage() {
        let body = r#"{
            "choices": [
                {"message": {"role": "assistant", "content": "hello"}, "finish_reason": "stop"}
            ],
            "usage": {"prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3}
        }"#;
        let parsed: ChatResponse = serde_json::from_str(body).unwrap();
        assert_eq!(parsed.choices[0].message.content, "hello");
        assert_eq!(parsed.usage.unwrap().total_tokens, 3);
    }

    #[test]
    fn parse_response_tolerates_missing_usage() {
        let body = r#"{"choices":[{"message":{"role":"assistant","content":"x"}}]}"#;
        let parsed: ChatResponse = serde_json::from_str(body).unwrap();
        assert_eq!(parsed.choices[0].message.content, "x");
        assert!(parsed.usage.is_none());
    }
}
