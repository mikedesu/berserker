//! Named provider profiles. A profile supplies the default base URL, default
//! model, and which environment variable holds the API key — so switching
//! providers is a one-word config change. All but Mythos target the
//! OpenAI-compatible contract; Mythos is reached through the Claude Agent SDK
//! bridge (see [`super::bridge`]) and has no HTTP base URL or API key.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Profile {
    #[default]
    Deepseek,
    Openrouter,
    Openai,
    /// A local OpenAI-compatible server (Ollama / vLLM / LM Studio).
    Local,
    /// A llama.cpp `llama-server`. The active model alias and context window
    /// are discovered at process startup when the operator did not override
    /// them explicitly.
    Llama,
    /// Claude Mythos through the Claude Agent SDK bridge (Slice 7e). Not an
    /// HTTP profile: no base URL or API key; the sidecar owns authentication.
    Mythos,
}

impl Profile {
    pub fn parse(s: &str) -> Option<Profile> {
        match s.trim().to_ascii_lowercase().as_str() {
            "deepseek" => Some(Profile::Deepseek),
            "openrouter" => Some(Profile::Openrouter),
            "openai" => Some(Profile::Openai),
            "local" => Some(Profile::Local),
            "llama" => Some(Profile::Llama),
            "mythos" => Some(Profile::Mythos),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Profile::Deepseek => "deepseek",
            Profile::Openrouter => "openrouter",
            Profile::Openai => "openai",
            Profile::Local => "local",
            Profile::Llama => "llama",
            Profile::Mythos => "mythos",
        }
    }

    pub fn default_base_url(self) -> &'static str {
        match self {
            Profile::Deepseek => "https://api.deepseek.com",
            Profile::Openrouter => "https://openrouter.ai/api/v1",
            Profile::Openai => "https://api.openai.com/v1",
            Profile::Local => "http://localhost:11434/v1",
            Profile::Llama => "http://127.0.0.1:8081/v1",
            // Not HTTP: the bridge recipe is spawned, not addressed.
            Profile::Mythos => "sdk://anthropic",
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Profile::Deepseek => "deepseek-flash",
            Profile::Openrouter => "deepseek/deepseek-chat",
            Profile::Openai => "gpt-4o-mini",
            Profile::Local => "llama3",
            // Resolved from /v1/models before any model-facing command runs.
            Profile::Llama => "auto",
            Profile::Mythos => "claude-mythos-5-2",
        }
    }

    /// Default reasoning effort for profiles that consume the shared effort
    /// setting. Direct DeepSeek agent runs deliberately use the model's maximum
    /// effort; Mythos keeps the SDK's established `high` default. Other HTTP
    /// profiles currently ignore this setting.
    pub fn default_effort(self) -> &'static str {
        match self {
            Profile::Deepseek => "max",
            Profile::Openrouter
            | Profile::Openai
            | Profile::Local
            | Profile::Llama
            | Profile::Mythos => "high",
        }
    }

    /// Environment variables checked (in order) for this profile's API key.
    /// `BERSERKER_API_KEY` is always checked first, in config resolution.
    pub fn key_env_vars(self) -> &'static [&'static str] {
        match self {
            Profile::Deepseek => &["DEEPSEEK_API_KEY"],
            Profile::Openrouter => &["OPENROUTER_API_KEY"],
            Profile::Openai => &["OPENAI_API_KEY"],
            Profile::Local => &[],
            Profile::Llama => &[],
            // The sidecar uses the Claude Code login credential, never an env key.
            Profile::Mythos => &[],
        }
    }

    /// Whether a missing key is an error (local servers often need none).
    pub fn requires_key(self) -> bool {
        !matches!(self, Profile::Local | Profile::Llama | Profile::Mythos)
    }

    /// Default per-run cost cap in USD. Only Mythos has a real cost signal (the
    /// SDK reports it); HTTP profiles have no rate card, so 0 = uncapped.
    pub fn default_max_cost_usd(self) -> f64 {
        match self {
            Profile::Mythos => 50.0,
            _ => 0.0,
        }
    }

    /// Default context window (tokens) — a seed for the profile's default model.
    /// The real limit is model-specific and configurable (`context_window`);
    /// `0` means unknown, which disables automatic compaction (fail-safe).
    /// Verify against live docs / models.dev; never hardcode a per-model limit.
    pub fn default_context_window(self) -> u64 {
        match self {
            // DeepSeek V4.1 Flash — native 1,048,576-token (1M) window
            // (operator-confirmed; the CLAUDE.md "~64K" note is stale).
            Profile::Deepseek => 1_048_576,
            Profile::Openai => 128_000,
            // Verified by the 7d spike: 1,000,000 in / 128,000 out.
            Profile::Mythos => 1_000_000,
            // The operator's Qwen4 llama.cpp variants default to a 1M window;
            // runtime discovery may replace this with the server's actual n_ctx.
            Profile::Llama => 1_048_576,
            // Varies by the routed / generic local model — unknown until configured.
            Profile::Openrouter | Profile::Local => 0,
        }
    }

    /// Default `compact_at`: the token threshold at which context is folded,
    /// capped by the window ceiling. `0` = unset (fold only at the ~97% window
    /// ceiling; on Mythos, the bridge sets `CLAUDE_CODE_AUTO_COMPACT_WINDOW` to
    /// the full context window so the SDK compacts near ~96.7% / ~967k rather
    /// than Anthropic's lower server-pushed default). Overridable via
    /// `--compact-at`, `$BERSERKER_COMPACT_AT`, or `config.toml`.
    pub fn default_compact_at(self) -> u64 {
        match self {
            Profile::Deepseek
            | Profile::Openai
            | Profile::Openrouter
            | Profile::Local
            | Profile::Llama
            | Profile::Mythos => 0,
        }
    }

    /// All profile names, for error messages.
    pub const ALL: &'static [&'static str] = &[
        "deepseek",
        "openrouter",
        "openai",
        "local",
        "llama",
        "mythos",
    ];
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_is_case_insensitive_and_trims() {
        assert_eq!(Profile::parse("DeepSeek"), Some(Profile::Deepseek));
        assert_eq!(Profile::parse(" openrouter "), Some(Profile::Openrouter));
        assert_eq!(Profile::parse("Mythos"), Some(Profile::Mythos));
        assert_eq!(Profile::parse(" LLAMA "), Some(Profile::Llama));
        assert_eq!(Profile::parse("nope"), None);
    }

    #[test]
    fn mythos_is_sdk_backed_not_http() {
        assert_eq!(Profile::Mythos.default_model(), "claude-mythos-5-2");
        assert_eq!(Profile::Mythos.default_base_url(), "sdk://anthropic");
        assert!(!Profile::Mythos.requires_key());
        assert!(Profile::Mythos.key_env_vars().is_empty());
        assert_eq!(Profile::Mythos.default_context_window(), 1_000_000);
        assert_eq!(Profile::Mythos.default_compact_at(), 0);
        assert_eq!(Profile::Mythos.default_effort(), "high");
        assert!(Profile::ALL.contains(&"mythos"));
    }

    #[test]
    fn default_is_deepseek() {
        assert_eq!(Profile::default(), Profile::Deepseek);
        assert_eq!(
            Profile::default().default_base_url(),
            "https://api.deepseek.com"
        );
        assert_eq!(Profile::default().default_effort(), "max");
        assert_eq!(Profile::default().default_compact_at(), 0);
    }

    #[test]
    fn local_needs_no_key() {
        assert!(!Profile::Local.requires_key());
        assert!(!Profile::Llama.requires_key());
        assert!(Profile::Deepseek.requires_key());
        assert!(Profile::Local.key_env_vars().is_empty());
        assert!(Profile::Llama.key_env_vars().is_empty());
    }

    #[test]
    fn llama_defaults_to_operator_server_and_runtime_discovery() {
        assert_eq!(
            Profile::Llama.default_base_url(),
            "http://127.0.0.1:8081/v1"
        );
        assert_eq!(Profile::Llama.default_model(), "auto");
        assert_eq!(Profile::Llama.default_context_window(), 1_048_576);
        assert_eq!(Profile::Llama.default_compact_at(), 0);
        assert!(Profile::ALL.contains(&"llama"));
    }
}
