//! Provider abstraction: the boundary between berserker and any model API.
//!
//! Everything targets the OpenAI-compatible chat-completions contract, so one
//! implementation ([`openai::OpenAiCompatible`]) reaches DeepSeek, OpenRouter,
//! OpenAI, and local servers — selected by [`profile::Profile`]. Phase 1 is
//! streaming-first; later phases build the agent loop on top of this trait.

pub mod openai;
pub mod profile;

use std::pin::Pin;

use futures_util::Stream;
use serde::{Deserialize, Serialize};

pub use openai::OpenAiCompatible;
pub use profile::Profile;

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
    pub fn assistant(content: impl Into<String>) -> Self {
        Message {
            role: "assistant".into(),
            content: content.into(),
        }
    }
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

/// A single item in a streamed completion.
#[derive(Debug, Clone)]
pub enum StreamEvent {
    /// A chunk of the model's reasoning/thinking (e.g. deepseek-reasoner), kept
    /// separate from the answer so it can be shown — and later redacted —
    /// independently.
    Reasoning(String),
    /// A chunk of the answer text.
    Content(String),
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
    #[error("stream error: {0}")]
    Stream(String),
}

/// A boxed stream of completion events.
pub type EventStream = Pin<Box<dyn Stream<Item = Result<StreamEvent, ProviderError>> + Send>>;

/// The model-API boundary. One method: stream a chat completion.
#[allow(async_fn_in_trait)]
pub trait Provider: Send + Sync {
    /// Stream a chat completion for `messages` as a sequence of events.
    async fn chat_stream(&self, messages: &[Message]) -> Result<EventStream, ProviderError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_constructors_set_roles() {
        assert_eq!(Message::user("x").role, "user");
        assert_eq!(Message::assistant("x").role, "assistant");
    }
}
