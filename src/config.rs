//! Configuration resolution.
//!
//! Precedence (highest wins): CLI flag > environment variable > config file >
//! profile default. The provider profile supplies defaults for base URL, model,
//! and the API-key environment variable, so choosing a provider is one word.
//!
//! API keys come from the environment; a key in the config file is a last
//! resort, and `~/.config/berserker/` + `config.toml` are git-ignored.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
#[cfg(not(unix))]
use directories::ProjectDirs;
use serde::Deserialize;

use crate::agent::DEFAULT_MAX_TOOL_ROUNDS;
use crate::context::ContextMode;
use crate::cred_broker::{self, CredentialBroker};
use crate::hooks::{DEFAULT_HOOK_TIMEOUT_SECS, HookSpec, HooksConfig};
use crate::provider::{EFFORT_LEVELS, Profile};
use crate::tools::shell::DEFAULT_TOOL_TIMEOUT_SECS;

/// Fully-resolved runtime configuration.
#[derive(Debug, Clone)]
pub struct Config {
    pub profile: Profile,
    pub base_url: String,
    pub model: String,
    /// The llama profile had no model override at any precedence layer, so
    /// startup should replace the `auto` placeholder from `/v1/models`.
    pub llama_discover_model: bool,
    pub api_key: Option<String>,
    /// Anthropic workspace selector for the Mythos bridge (`[provider]
    /// workspace_id`). `None` ⇒ `$ANTHROPIC_WORKSPACE_ID`, then the Claude CLI
    /// config file. Never logged or committed.
    pub workspace_id: Option<String>,
    /// Total per-run cost cap in USD (`--max-cost` / `$BERSERKER_MAX_COST_USD` /
    /// `[provider] max_cost_usd`). `0` disables. Mythos defaults to $50; HTTP
    /// profiles have no rate card, so a non-zero cap is refused there.
    pub max_cost_usd: f64,
    /// Monthly Mythos budget in USD (`$BERSERKER_MONTHLY_CAP_USD` /
    /// `[provider] monthly_cap_usd`). `None` = no monthly cap.
    pub monthly_cap_usd: Option<f64>,
    /// Reasoning effort for direct DeepSeek and Mythos. DeepSeek defaults to
    /// `max`; Mythos defaults to `high`. Other HTTP profiles ignore it.
    pub effort: String,
    /// In-scope hosts for networked tools (exact or `*.domain`). Empty =
    /// fail-closed (every host is out of scope).
    pub scope: Vec<String>,
    /// Bug-bounty handle sent as the self-ID header; `None` = http_fetch refuses.
    pub bb_handle: Option<String>,
    /// Name of the self-ID header (default `X-Bug-Bounty`).
    pub bb_header: String,
    /// `http_fetch` pacing: requests/second per host (default 6; `0` = unlimited).
    /// Pacing is politeness/WAF-avoidance, not a gate — it never refuses.
    pub rate: f64,
    /// Model context window in tokens, for budgeting/compaction; `0` = unknown
    /// (automatic compaction disabled).
    pub context_window: u64,
    /// The llama profile had no context-window override at any precedence
    /// layer, so startup may replace `0` with server-reported `n_ctx`.
    pub llama_discover_context_window: bool,
    /// Token threshold at which context is folded (capped by the window ceiling);
    /// `0` = unset (fold only at the ceiling).
    pub compact_at: u64,
    /// Compaction strategy (`--context-mode` / `$BERSERKER_CONTEXT_MODE` /
    /// `[context].mode`; default `Summarize`).
    pub context_mode: ContextMode,
    /// Optional fallback model for `Summarize` mode when the primary summarization
    /// call fails (`$BERSERKER_COMPACT_MODEL` / `[context].compact_model`).
    pub compact_model: Option<String>,
    /// Tool-bearing model responses allowed per `Agent::run`. Batched calls
    /// consume one round; `0` removes this per-run cap.
    pub max_tool_rounds: usize,
    /// Default wall-clock timeout in seconds for `shell` tool calls (`0` =
    /// unlimited; default 1800 = 30 minutes).
    pub tool_timeout_secs: u64,
    /// Directories scanned for `SKILL.md` skills (see [`crate::skills`]). The union
    /// of `--skills-dir`, `$BERSERKER_SKILLS_DIR` (colon-separated), and
    /// `[skills].dirs`, deduped. Empty ⇒ the `skill` tool is not registered.
    pub skills_dirs: Vec<PathBuf>,
    /// Extra writable roots beyond the workspace for `write_file`/`edit_file`
    /// (`--allow-write`, repeatable; `[engagement].allow_write`; `$BERSERKER_ALLOW_WRITE`,
    /// colon-separated). Additive union, deduped. A write inside any of these runs
    /// silently, like one inside the workspace root. Empty = workspace-only.
    pub allow_write: Vec<PathBuf>,
    /// Zero-nag "slayer" mode: write confinement is off — the agent may write anywhere
    /// (file tools and `shell` alike), no prompt. The catastrophic-write floor, VPN
    /// block, redaction, and injection defense are unaffected. Off by default; set via
    /// `--slayer` / `$BERSERKER_SLAYER` / `[engagement].slayer`.
    pub slayer: bool,
    /// agent-bbs coordination board endpoint (`host:port` or a full URL). `Some`
    /// ⇒ the autonomous `bbs_*` tools are registered (see [`crate::tools::bbs`]);
    /// `None` ⇒ no board access. Opt-in via `--agent-bbs` / `$BERSERKER_AGENT_BBS`
    /// / `[agent_bbs].endpoint`.
    pub agent_bbs: Option<String>,
    /// Self-ID `user` field sent with every agent-bbs post (the board is
    /// unauthenticated); `--bbs-user`, default `berserker`. The companion `model`
    /// self-ID field is `model` above.
    pub bbs_user: String,
    /// Telegram-relay config (operator notifications + async steering via the local
    /// `telegrambot` relay). `Some` ⇒ the `tg_*` tools are eligible (actual
    /// registration is further gated at runtime by a relay `/health` probe); `None` ⇒
    /// disabled (`--no-telegram` or `[telegram].enabled = false`). Active by default.
    pub telegram: Option<TelegramConfig>,
    /// Read project-context files (`BERSERKER.md`/`AGENTS.md`/`CLAUDE.md`) from the
    /// working directory and inject them as DATA. On by default; disabled via
    /// `--no-project-context` / `$BERSERKER_NO_PROJECT_CONTEXT` / `[prompt].project_context`.
    pub project_context: bool,
    /// Kiroku multi-lineage memory integration (`kiroku_*` tools). `Some` ⇒
    /// active whenever the `kiroku` binary is found on disk; `None` ⇒ disabled
    /// via `--no-kiroku`, `$BERSERKER_NO_KIROKU`, or `[kiroku].enabled = false`.
    pub kiroku: Option<KirokuConfig>,
    /// Mechanically lock the tool registry to Kiroku memory tools only (`--kiroku-only`):
    /// drops shell, filesystem, network, remember, skills, agent-bbs, Telegram,
    /// slayer mode, and working-directory project context pickup.
    pub kiroku_only: bool,
    /// Declarative lifecycle hooks (`pre_compact`, `post_compact`, `session_end`).
    /// Automatically emptied under `--kiroku-only` or `--no-hooks`.
    pub hooks: HooksConfig,
    /// Enable the session-local loopback HTTP credential-broker proxy (`--cred-proxy`
    /// / `$BERSERKER_CRED_PROXY` / `[credentials].proxy`). Always `false` under
    /// `--kiroku-only`.
    pub cred_proxy: bool,
    /// Optional explicit path override for `credentials.toml`
    /// (`$BERSERKER_CREDENTIALS_FILE` / `[credentials].file`).
    pub credentials_file: Option<PathBuf>,
    /// Active session credential broker (populated by [`load`]; empty under
    /// `--kiroku-only` or pure [`Config::resolve`]).
    pub cred_broker: Arc<CredentialBroker>,
}

/// Resolved Kiroku settings. Lineage defaults to inference from `(model, profile)`
/// at runtime unless explicitly overridden here.
#[derive(Debug, Clone)]
pub struct KirokuConfig {
    /// Optional explicit path to the `kiroku` binary (`$KIROKU_BIN` / `[kiroku].bin`).
    pub bin: Option<String>,
    /// Optional explicit lineage ID (`--kiroku-agent` / `$KIROKU_AGENT_ID` / `[kiroku].agent_id`).
    pub agent_id: Option<String>,
}

/// Resolved Telegram-relay settings. The relay owns the bot token + chat id; berserker
/// only needs where it lives and which channel to speak on.
#[derive(Debug, Clone)]
pub struct TelegramConfig {
    /// Relay base URL (default `http://127.0.0.1:5000`).
    pub url: String,
    /// The channel berserker posts/reads on (default `berserker`).
    pub channel: String,
    /// Seconds between background inbound polls of the relay (default 30).
    pub poll_secs: u64,
    /// Opt-in: run the background inbound-steering poller. Off by default (outbound
    /// `tg_notify` + `tg_history` are unaffected). Enabled by `--tg-inbound`, by
    /// `--tg-poll` (which implies it), or by `[telegram].inbound = true`.
    pub inbound: bool,
}

/// The on-disk `config.toml` shape. Everything optional so a partial (or
/// missing) file is fine.
#[derive(Debug, Default, Deserialize)]
pub struct FileConfig {
    #[serde(default)]
    pub provider: ProviderFile,
    #[serde(default)]
    pub engagement: EngagementFile,
    #[serde(default)]
    pub skills: SkillsFile,
    #[serde(default)]
    pub agent_bbs: AgentBbsFile,
    #[serde(default)]
    pub telegram: TelegramFile,
    #[serde(default)]
    pub kiroku: KirokuFile,
    #[serde(default)]
    pub prompt: PromptFile,
    #[serde(default)]
    pub agent: AgentFile,
    #[serde(default)]
    pub context: ContextFile,
    #[serde(default)]
    pub hooks: HooksFile,
    #[serde(default)]
    pub credentials: CredentialsConfigFile,
}

#[derive(Debug, Default, Deserialize)]
pub struct ProviderFile {
    pub profile: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    /// Anthropic workspace selector for the Mythos bridge. Optional; the env var
    /// and the Claude CLI config file are the fallbacks.
    pub workspace_id: Option<String>,
    /// Per-run cost cap in USD; `0` disables.
    pub max_cost_usd: Option<f64>,
    /// Monthly Mythos budget in USD; absent = no monthly cap.
    pub monthly_cap_usd: Option<f64>,
    /// Direct DeepSeek / Mythos reasoning effort (`low`…`max`).
    pub effort: Option<String>,
    pub context_window: Option<u64>,
    pub compact_at: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct EngagementFile {
    #[serde(default)]
    pub scope: Vec<String>,
    pub handle: Option<String>,
    pub header: Option<String>,
    pub rate: Option<f64>,
    /// Extra writable roots beyond the workspace (see [`Config::allow_write`]).
    #[serde(default)]
    pub allow_write: Vec<String>,
    /// Zero-nag "slayer" mode (see [`Config::slayer`]); default off.
    pub slayer: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub struct SkillsFile {
    /// Directories to scan for `SKILL.md` skills.
    #[serde(default)]
    pub dirs: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct AgentBbsFile {
    /// Board endpoint (`host:port` or a full URL). Absent ⇒ no board access.
    pub endpoint: Option<String>,
    /// Self-ID `user` field for posts (default `berserker`).
    pub user: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct TelegramFile {
    /// Relay base URL (default `http://127.0.0.1:5000`).
    pub url: Option<String>,
    /// Channel to post/read on (default `berserker`).
    pub channel: Option<String>,
    /// Set `false` to disable the Telegram integration (default on).
    pub enabled: Option<bool>,
    /// Seconds between background inbound polls (default 30).
    pub poll_secs: Option<u64>,
    /// Set `true` to opt in to the background inbound-steering poller (default off).
    pub inbound: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub struct KirokuFile {
    /// Set `false` to disable Kiroku integration (default on when installed).
    pub enabled: Option<bool>,
    /// Optional path to the `kiroku` binary.
    pub bin: Option<String>,
    /// Optional explicit lineage ID override.
    pub agent_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct PromptFile {
    /// Set `false` to disable project-context file pickup — reading
    /// `BERSERKER.md`/`AGENTS.md`/`CLAUDE.md` from the working directory (default on).
    pub project_context: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub struct AgentFile {
    /// Per-run tool-round cap; `0` = unlimited.
    pub max_tool_rounds: Option<usize>,
    /// Default wall-clock timeout for `shell` commands in seconds; `0` = unlimited.
    pub tool_timeout_secs: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ContextFile {
    /// Compaction strategy: `summarize` (default) or `rotate`.
    pub mode: Option<String>,
    /// Optional fallback model name when `summarize` fails on the primary model.
    pub compact_model: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct HooksFile {
    pub enabled: Option<bool>,
    pub pre_compact: Option<HookSpecOrList>,
    pub post_compact: Option<HookSpecOrList>,
    pub session_end: Option<HookSpecOrList>,
}

#[derive(Debug, Default, Deserialize)]
pub struct CredentialsConfigFile {
    /// Start the session-local loopback HTTP proxy (`127.0.0.1:0`).
    pub proxy: Option<bool>,
    /// Optional explicit path to `credentials.toml`.
    pub file: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum HookSpecOrList {
    One(HookSpecFile),
    Many(Vec<HookSpecFile>),
}

#[derive(Debug, Default, Deserialize)]
pub struct HookSpecFile {
    #[serde(default)]
    pub command: Vec<String>,
    pub timeout_secs: Option<u64>,
    pub fail_closed: Option<bool>,
}

fn resolve_hook_list(entry: Option<HookSpecOrList>) -> Result<Vec<HookSpec>> {
    let raw = match entry {
        None => return Ok(Vec::new()),
        Some(HookSpecOrList::One(one)) => vec![one],
        Some(HookSpecOrList::Many(many)) => many,
    };
    let mut out = Vec::with_capacity(raw.len());
    for spec in raw {
        if spec.command.is_empty() || spec.command[0].trim().is_empty() {
            anyhow::bail!("hooks entry must specify a non-empty `command` array");
        }
        out.push(HookSpec {
            command: spec.command,
            timeout_secs: spec
                .timeout_secs
                .filter(|&s| s > 0)
                .unwrap_or(DEFAULT_HOOK_TIMEOUT_SECS),
            fail_closed: spec.fail_closed.unwrap_or(false),
        });
    }
    Ok(out)
}

/// CLI overrides passed into resolution.
#[derive(Debug, Default)]
pub struct Overrides {
    pub profile: Option<String>,
    pub model: Option<String>,
    pub base_url: Option<String>,
    /// `--max-cost <USD>`; per-run cost cap (0 = off).
    pub max_cost_usd: Option<f64>,
    /// `--effort <LEVEL>`; direct DeepSeek / Mythos reasoning effort.
    pub effort: Option<String>,
    pub scope: Vec<String>,
    pub bb_handle: Option<String>,
    pub context_window: Option<u64>,
    pub compact_at: Option<u64>,
    /// `--context-mode summarize|rotate`.
    pub context_mode: Option<String>,
    /// Optional fallback summarization model override.
    pub compact_model: Option<String>,
    /// `--max-tool-rounds <N>`; `0` = unlimited.
    pub max_tool_rounds: Option<usize>,
    /// `--tool-timeout <SECS>`; `0` = unlimited.
    pub tool_timeout_secs: Option<u64>,
    pub rate: Option<f64>,
    /// `--skills-dir` (repeatable); unioned with env + file dirs during resolution.
    pub skills_dirs: Vec<PathBuf>,
    /// `--allow-write <dir>` (repeatable); unioned with env + file during resolution.
    pub allow_write: Vec<PathBuf>,
    /// `--slayer`; zero-nag mode (see [`Config::slayer`]). OR-combined with env/file.
    pub slayer: bool,
    /// `--agent-bbs <host:port>`; enables the `bbs_*` coordination tools.
    pub agent_bbs: Option<String>,
    /// `--bbs-user <name>`; the self-ID `user` field for agent-bbs posts.
    pub bbs_user: Option<String>,
    /// `--tg-channel <name>`; the Telegram relay channel (default `berserker`).
    pub tg_channel: Option<String>,
    /// `--tg-url <url>`; the Telegram relay base URL (default `http://127.0.0.1:5000`).
    pub tg_url: Option<String>,
    /// `--no-telegram`; disable the Telegram integration entirely.
    pub no_telegram: bool,
    /// `--tg-inbound`; opt in to the background inbound-steering poller (off by default).
    pub tg_inbound: bool,
    /// `--tg-poll <secs>`; background inbound poll interval (default 30). Setting it
    /// implies `--tg-inbound`.
    pub tg_poll: Option<u64>,
    /// `--no-project-context`; disable reading working-dir context files.
    pub no_project_context: bool,
    /// `--no-kiroku`; disable the Kiroku memory tools entirely.
    pub no_kiroku: bool,
    /// `--kiroku-agent <id>`; override the Kiroku lineage ID for this session.
    pub kiroku_agent: Option<String>,
    /// `--kiroku-only`; mechanically restrict tools strictly to Kiroku memory.
    pub kiroku_only: bool,
    /// `--no-hooks`; disable all external lifecycle hooks.
    pub no_hooks: bool,
    /// `--cred-proxy`; start the session-local loopback HTTP credential proxy.
    pub cred_proxy: bool,
}

impl Config {
    /// Pure resolver — no I/O — so precedence is unit-testable.
    pub fn resolve(
        file: FileConfig,
        get_env: impl Fn(&str) -> Option<String>,
        cli: Overrides,
    ) -> Result<Config> {
        let profile_str = cli
            .profile
            .or_else(|| get_env("BERSERKER_PROFILE"))
            .or(file.provider.profile)
            .unwrap_or_else(|| Profile::default().as_str().to_string());
        let profile = Profile::parse(&profile_str).ok_or_else(|| {
            anyhow!(
                "unknown provider profile '{profile_str}' (expected one of: {})",
                Profile::ALL.join(", ")
            )
        })?;

        let base_url = cli
            .base_url
            .or_else(|| get_env("BERSERKER_BASE_URL"))
            .or(file.provider.base_url)
            .unwrap_or_else(|| profile.default_base_url().to_string());

        let configured_model = cli
            .model
            .or_else(|| get_env("BERSERKER_MODEL"))
            .or(file.provider.model);
        let llama_discover_model = profile == Profile::Llama && configured_model.is_none();
        let model = configured_model.unwrap_or_else(|| profile.default_model().to_string());

        // Generic key wins; then the profile-specific env var(s); file last.
        let api_key = get_env("BERSERKER_API_KEY")
            .or_else(|| profile.key_env_vars().iter().find_map(|k| get_env(k)))
            .or(file.provider.api_key);

        // Mythos workspace selector: the file value; `$ANTHROPIC_WORKSPACE_ID` and
        // the Claude CLI config file are resolved later (at provider build time),
        // keeping this resolver free of I/O.
        let workspace_id = file.provider.workspace_id;

        // Per-run cost cap: CLI > env > file > profile default. 0 disables.
        let env_max_cost = match get_env("BERSERKER_MAX_COST_USD") {
            Some(raw) => Some(
                raw.parse::<f64>()
                    .map_err(|_| anyhow!("invalid BERSERKER_MAX_COST_USD '{raw}'"))?,
            ),
            None => None,
        };
        let max_cost_usd = cli
            .max_cost_usd
            .or(env_max_cost)
            .or(file.provider.max_cost_usd)
            .unwrap_or_else(|| profile.default_max_cost_usd());
        if !max_cost_usd.is_finite() || max_cost_usd < 0.0 {
            anyhow::bail!("max_cost_usd must be a finite number >= 0 (0 disables)");
        }

        // Monthly Mythos budget; no baked default. 0 = disabled.
        let env_monthly = match get_env("BERSERKER_MONTHLY_CAP_USD") {
            Some(raw) => Some(
                raw.parse::<f64>()
                    .map_err(|_| anyhow!("invalid BERSERKER_MONTHLY_CAP_USD '{raw}'"))?,
            ),
            None => None,
        };
        let monthly_raw = env_monthly.or(file.provider.monthly_cap_usd);
        if let Some(cap) = monthly_raw
            && (!cap.is_finite() || cap < 0.0)
        {
            anyhow::bail!("monthly_cap_usd must be a finite number >= 0");
        }
        let monthly_cap_usd = monthly_raw.filter(|v| *v > 0.0);

        // Direct DeepSeek / Mythos effort; other profiles ignore it. DeepSeek
        // intentionally runs at max by default instead of inheriting the API's
        // lower server default.
        let effort = cli
            .effort
            .or_else(|| get_env("BERSERKER_EFFORT"))
            .or(file.provider.effort)
            .unwrap_or_else(|| profile.default_effort().to_string());
        if !EFFORT_LEVELS.contains(&effort.as_str()) {
            anyhow::bail!(
                "unknown effort '{effort}' (expected one of: {})",
                EFFORT_LEVELS.join(", ")
            );
        }

        // Engagement: CLI scope (if any) replaces the file list; handle comes
        // from CLI > env > file; header defaults to X-Bug-Bounty.
        let scope = if cli.scope.is_empty() {
            file.engagement.scope
        } else {
            cli.scope
        };
        let bb_handle = cli
            .bb_handle
            .or_else(|| get_env("BERSERKER_BB_HANDLE"))
            .or(file.engagement.handle);
        let bb_header = file
            .engagement
            .header
            .unwrap_or_else(|| "X-Bug-Bounty".to_string());

        // http_fetch pacing (req/s per host): CLI > env > file > default 6.
        let rate = cli
            .rate
            .or_else(|| get_env("BERSERKER_RATE").and_then(|s| s.parse().ok()))
            .or(file.engagement.rate)
            .unwrap_or(6.0);

        // CLI > env > file > profile default (0 = unknown ⇒ no auto-compaction).
        let configured_context_window = cli
            .context_window
            .or_else(|| get_env("BERSERKER_CONTEXT_WINDOW").and_then(|s| s.parse().ok()))
            .or(file.provider.context_window);
        let llama_discover_context_window =
            profile == Profile::Llama && configured_context_window.is_none();
        let context_window =
            configured_context_window.unwrap_or_else(|| profile.default_context_window());

        // Same precedence (0 = unset ⇒ fold only at the window ceiling).
        let compact_at = cli
            .compact_at
            .or_else(|| get_env("BERSERKER_COMPACT_AT").and_then(|s| s.parse().ok()))
            .or(file.provider.compact_at)
            .unwrap_or_else(|| profile.default_compact_at());

        // Context mode: CLI > env > [context].mode > default Summarize.
        let context_mode_raw = cli
            .context_mode
            .or_else(|| get_env("BERSERKER_CONTEXT_MODE"))
            .or(file.context.mode);
        let context_mode = match context_mode_raw {
            Some(raw) => ContextMode::parse(&raw).ok_or_else(|| {
                anyhow!(
                    "unknown context mode '{raw}' (expected one of: {})",
                    ContextMode::ALL.join(", ")
                )
            })?,
            None => ContextMode::Summarize,
        };

        let compact_model = cli
            .compact_model
            .or_else(|| get_env("BERSERKER_COMPACT_MODEL"))
            .or(file.context.compact_model)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        // One tool-bearing model response is one round even when it contains a
        // batch. CLI > file > documented default; 0 deliberately means no cap.
        let max_tool_rounds = cli
            .max_tool_rounds
            .or(file.agent.max_tool_rounds)
            .unwrap_or(DEFAULT_MAX_TOOL_ROUNDS);

        // Default shell wall-clock timeout in seconds (0 = unlimited).
        // CLI > env > file > documented default (1800s = 30 min).
        let tool_timeout_secs = cli
            .tool_timeout_secs
            .or_else(|| get_env("BERSERKER_TOOL_TIMEOUT").and_then(|s| s.parse().ok()))
            .or(file.agent.tool_timeout_secs)
            .unwrap_or(DEFAULT_TOOL_TIMEOUT_SECS);

        // Skill dirs are **additive** (unlike scope's replace): a skill is a
        // capability, so every configured source contributes. Union CLI (`--skills-dir`)
        // + env (`$BERSERKER_SKILLS_DIR`, colon-separated) + file (`[skills].dirs`),
        // deduped, in that precedence order (CLI entries first).
        let mut skills_dirs: Vec<PathBuf> = Vec::new();
        for p in cli.skills_dirs {
            push_unique(&mut skills_dirs, p);
        }
        if let Some(env) = get_env("BERSERKER_SKILLS_DIR") {
            for part in env.split(':').filter(|s| !s.is_empty()) {
                push_unique(&mut skills_dirs, PathBuf::from(part));
            }
        }
        for p in file.skills.dirs {
            push_unique(&mut skills_dirs, PathBuf::from(p));
        }

        // Extra writable roots: additive union like skills_dirs — CLI (`--allow-write`)
        // + env (`$BERSERKER_ALLOW_WRITE`, colon-separated) + file
        // (`[engagement].allow_write`), deduped, CLI first.
        let mut allow_write: Vec<PathBuf> = Vec::new();
        for p in cli.allow_write {
            push_unique(&mut allow_write, p);
        }
        if let Some(env) = get_env("BERSERKER_ALLOW_WRITE") {
            for part in env.split(':').filter(|s| !s.is_empty()) {
                push_unique(&mut allow_write, PathBuf::from(part));
            }
        }
        for p in file.engagement.allow_write {
            push_unique(&mut allow_write, PathBuf::from(p));
        }

        // agent-bbs endpoint: CLI > env > file. A blank value (e.g. an empty env
        // var) is treated as unset so the board tools stay off unless truly enabled.
        let agent_bbs = cli
            .agent_bbs
            .or_else(|| get_env("BERSERKER_AGENT_BBS"))
            .or(file.agent_bbs.endpoint)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        // Self-ID user: CLI > file > default. (The model self-ID is `model` above.)
        let bbs_user = cli
            .bbs_user
            .or(file.agent_bbs.user)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "berserker".to_string());

        // Telegram relay: active by default (operator decision 2026-10-26). Disabled
        // only by `--no-telegram` or `[telegram].enabled = false`. URL from CLI >
        // `$TELEGRAM_RELAY_URL` > file > the relay's default; channel from CLI >
        // `$BERSERKER_TG_CHANNEL` > file > `berserker`. (Runtime registration is further
        // gated by a `/health` probe, so default-on stays quiet when the relay is down.)
        let telegram = if cli.no_telegram || file.telegram.enabled == Some(false) {
            None
        } else {
            let url = cli
                .tg_url
                .or_else(|| get_env("TELEGRAM_RELAY_URL"))
                .or(file.telegram.url)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| crate::tools::telegram::DEFAULT_RELAY_URL.to_string());
            let channel = cli
                .tg_channel
                .or_else(|| get_env("BERSERKER_TG_CHANNEL"))
                .or(file.telegram.channel)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| crate::tools::telegram::DEFAULT_CHANNEL.to_string());
            let poll_secs = cli
                .tg_poll
                .or_else(|| get_env("BERSERKER_TG_POLL").and_then(|s| s.parse().ok()))
                .or(file.telegram.poll_secs)
                .filter(|&s| s > 0)
                .unwrap_or(30);
            // Inbound steering is OPT-IN (off by default). Enabled only by `--tg-inbound`,
            // by `--tg-poll` (CLI poll implies inbound), or by `[telegram].inbound = true`.
            // Deliberately NOT enabled by env: `$BERSERKER_TG_POLL` sets the interval only,
            // never flips inbound on.
            let inbound =
                cli.tg_inbound || cli.tg_poll.is_some() || file.telegram.inbound == Some(true);
            Some(TelegramConfig {
                url,
                channel,
                poll_secs,
                inbound,
            })
        };

        let kiroku_only = cli.kiroku_only;

        // Under `--kiroku-only`, strip all non-Kiroku ambient surfaces regardless
        // of config file or environment variables so unattended sleep Pass 1 stays
        // mechanically isolated from shell, filesystem, network, and chat relays.
        let skills_dirs = if kiroku_only { Vec::new() } else { skills_dirs };
        let allow_write = if kiroku_only { Vec::new() } else { allow_write };
        let agent_bbs = if kiroku_only { None } else { agent_bbs };
        let telegram = if kiroku_only { None } else { telegram };

        // Slayer mode (zero-nag): on if any source requests it (CLI / env / file),
        // except `--kiroku-only` always forces it off.
        let slayer = !kiroku_only
            && (cli.slayer
                || get_env("BERSERKER_SLAYER").is_some_and(|v| {
                    matches!(
                        v.trim().to_ascii_lowercase().as_str(),
                        "1" | "true" | "yes" | "on"
                    )
                })
                || file.engagement.slayer.unwrap_or(false));

        // Project-context files: on by default, disabled by ANY source (CLI
        // `--no-project-context`, `--kiroku-only`, `$BERSERKER_NO_PROJECT_CONTEXT`,
        // or `[prompt].project_context = false`).
        let project_context = !kiroku_only
            && !cli.no_project_context
            && !get_env("BERSERKER_NO_PROJECT_CONTEXT").is_some_and(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            && file.prompt.project_context != Some(false);

        // Kiroku memory: active by default when the binary is installed; disabled
        // by `--no-kiroku`, `$BERSERKER_NO_KIROKU`, or `[kiroku].enabled = false`
        // unless `--kiroku-only` explicitly demands Kiroku.
        let kiroku_disabled = !kiroku_only
            && (cli.no_kiroku
                || get_env("BERSERKER_NO_KIROKU").is_some_and(|v| {
                    matches!(
                        v.trim().to_ascii_lowercase().as_str(),
                        "1" | "true" | "yes" | "on"
                    )
                })
                || file.kiroku.enabled == Some(false));
        let kiroku = if kiroku_disabled {
            None
        } else {
            let bin = get_env("KIROKU_BIN")
                .or(file.kiroku.bin)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let agent_id = cli
                .kiroku_agent
                .or_else(|| get_env("KIROKU_AGENT_ID"))
                .or(file.kiroku.agent_id)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            Some(KirokuConfig { bin, agent_id })
        };

        let hooks_disabled = kiroku_only
            || cli.no_hooks
            || file.hooks.enabled == Some(false)
            || get_env("BERSERKER_NO_HOOKS").is_some_and(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            });
        let hooks = if hooks_disabled {
            HooksConfig::default()
        } else {
            HooksConfig {
                pre_compact: resolve_hook_list(file.hooks.pre_compact)?,
                post_compact: resolve_hook_list(file.hooks.post_compact)?,
                session_end: resolve_hook_list(file.hooks.session_end)?,
            }
        };

        let cred_proxy = !kiroku_only
            && (cli.cred_proxy
                || get_env("BERSERKER_CRED_PROXY").is_some_and(|v| {
                    matches!(
                        v.trim().to_ascii_lowercase().as_str(),
                        "1" | "true" | "yes" | "on"
                    )
                })
                || file.credentials.proxy.unwrap_or(false));
        let credentials_file = if kiroku_only {
            None
        } else {
            get_env("BERSERKER_CREDENTIALS_FILE")
                .or(file.credentials.file)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        };

        Ok(Config {
            profile,
            base_url,
            model,
            llama_discover_model,
            api_key,
            workspace_id,
            max_cost_usd,
            monthly_cap_usd,
            effort,
            scope,
            bb_handle,
            bb_header,
            rate,
            context_window,
            llama_discover_context_window,
            compact_at,
            context_mode,
            compact_model,
            max_tool_rounds,
            tool_timeout_secs,
            skills_dirs,
            allow_write,
            slayer,
            agent_bbs,
            bbs_user,
            telegram,
            project_context,
            kiroku,
            kiroku_only,
            hooks,
            cred_proxy,
            credentials_file,
            cred_broker: Arc::new(CredentialBroker::empty()),
        })
    }
}

/// Append `p` to `acc` unless it is empty or already present (order-preserving dedupe).
fn push_unique(acc: &mut Vec<PathBuf>, p: PathBuf) {
    if !p.as_os_str().is_empty() && !acc.contains(&p) {
        acc.push(p);
    }
}

#[cfg(unix)]
fn non_empty_env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

#[cfg(unix)]
fn xdg_dir(env_key: &str, home_fallback: &[&str]) -> Option<PathBuf> {
    // Per the XDG Base Directory Specification, relative $XDG_*_HOME values are
    // ignored so config/data/state paths cannot be hijacked via an untrusted cwd.
    if let Some(base) = non_empty_env_path(env_key).filter(|p| p.is_absolute()) {
        return Some(base.join("berserker"));
    }
    let mut path = non_empty_env_path("HOME")?;
    for part in home_fallback {
        path.push(part);
    }
    path.push("berserker");
    Some(path)
}

/// Base config directory: `$BERSERKER_CONFIG_DIR` if set, else `$XDG_CONFIG_HOME/berserker`
/// or `~/.config/berserker` on Unix (keeping macOS and Linux aligned with documented paths).
pub fn config_dir() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("BERSERKER_CONFIG_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(p));
    }
    #[cfg(unix)]
    {
        xdg_dir("XDG_CONFIG_HOME", &[".config"])
    }
    #[cfg(not(unix))]
    {
        ProjectDirs::from("", "evildojo", "berserker").map(|d| d.config_dir().to_path_buf())
    }
}

/// Base data directory: `$BERSERKER_DATA_DIR` if set, else `$XDG_DATA_HOME/berserker`
/// or `~/.local/share/berserker` on Unix.
pub fn data_dir() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("BERSERKER_DATA_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(p));
    }
    #[cfg(unix)]
    {
        xdg_dir("XDG_DATA_HOME", &[".local", "share"])
    }
    #[cfg(not(unix))]
    {
        ProjectDirs::from("", "evildojo", "berserker").map(|d| d.data_dir().to_path_buf())
    }
}

/// Base state directory: `$XDG_STATE_HOME/berserker` or `~/.local/state/berserker` on Unix.
pub fn state_dir() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        xdg_dir("XDG_STATE_HOME", &[".local", "state"])
    }
    #[cfg(not(unix))]
    {
        ProjectDirs::from("", "evildojo", "berserker").map(|d| {
            d.state_dir()
                .map(PathBuf::from)
                .unwrap_or_else(|| d.data_local_dir().join("state"))
        })
    }
}

/// Path to the config file: `$BERSERKER_CONFIG` if set, else
/// `<config_dir>/config.toml` (`~/.config/berserker/config.toml`).
pub fn config_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("BERSERKER_CONFIG").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(p));
    }
    config_dir().map(|d| d.join("config.toml"))
}

/// Path to the optional `0600` dotenv secrets file for headless/daemon runs:
/// `$BERSERKER_ENV_FILE` if set, else `<config_dir>/env` (`~/.config/berserker/env`).
/// Live process environment variables always take precedence over entries here.
pub fn env_file_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("BERSERKER_ENV_FILE").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(p));
    }
    config_dir().map(|d| d.join("env"))
}

/// Parse a minimal `KEY=VALUE` (or `export KEY=VALUE`) dotenv body into a map.
/// Ignores blank lines and `#` comments; strips one pair of matching single or
/// double quotes around the value.
fn parse_env_file(text: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    for raw_line in text.lines() {
        let mut line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("export ") {
            line = rest.trim();
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let val = v.trim();
        let unquoted = if val.len() >= 2
            && ((val.starts_with('"') && val.ends_with('"'))
                || (val.starts_with('\'') && val.ends_with('\'')))
        {
            &val[1..val.len() - 1]
        } else {
            val
        };
        if !unquoted.is_empty() {
            map.insert(key.to_string(), unquoted.to_string());
        }
    }
    map
}

/// Load key/value fallbacks from a private (`0600` on Unix) env file if present.
/// Refuses symlinks or group/world-readable files (fail-closed with a stderr warning).
fn load_env_file(path: &std::path::Path) -> std::collections::HashMap<String, String> {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return std::collections::HashMap::new();
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        eprintln!(
            "[config] ignoring env file {} (must be a regular file, not a symlink)",
            path.display()
        );
        return std::collections::HashMap::new();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if (meta.permissions().mode() & 0o077) != 0 {
            eprintln!(
                "[config] ignoring env file {} with overly broad permissions (run: chmod 600 '{}')",
                path.display(),
                path.display()
            );
            return std::collections::HashMap::new();
        }
    }
    match std::fs::read_to_string(path) {
        Ok(text) => parse_env_file(&text),
        Err(e) => {
            eprintln!("[config] failed to read env file {}: {e}", path.display());
            std::collections::HashMap::new()
        }
    }
}

/// Load and resolve configuration from disk + environment + CLI overrides.
/// A missing config file is not an error (defaults are used). When a variable
/// is absent from the live process environment (e.g. under a headless daemon),
/// falls back to the strictly `0600` `~/.config/berserker/env` file if present.
pub fn load(cli: Overrides) -> Result<Config> {
    let file = match config_path() {
        Some(path) if path.exists() => {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("reading config {}", path.display()))?;
            toml::from_str(&text).with_context(|| format!("parsing config {}", path.display()))?
        }
        _ => FileConfig::default(),
    };
    let env_file = env_file_path()
        .map(|p| load_env_file(&p))
        .unwrap_or_default();
    let lookup_env = |k: &str| std::env::var(k).ok().or_else(|| env_file.get(k).cloned());
    let mut cfg = Config::resolve(file, lookup_env, cli)?;
    if !cfg.kiroku_only {
        if let Some(ref explicit_path) = cfg.credentials_file {
            cfg.cred_broker =
                Arc::new(CredentialBroker::load_from_path(explicit_path, lookup_env)?);
        } else if let Some(default_path) = cred_broker::default_credentials_path() {
            cfg.cred_broker = Arc::new(CredentialBroker::load_optional_from_path(
                &default_path,
                lookup_env,
            )?);
        }
    }
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| map.get(k).cloned()
    }

    fn file_with(p: ProviderFile) -> FileConfig {
        FileConfig {
            provider: p,
            ..Default::default()
        }
    }

    #[test]
    fn defaults_to_deepseek_profile() {
        let cfg = Config::resolve(FileConfig::default(), |_| None, Overrides::default()).unwrap();
        assert_eq!(cfg.profile, Profile::Deepseek);
        assert_eq!(cfg.base_url, "https://api.deepseek.com");
        assert_eq!(cfg.model, "deepseek-flash");
        assert_eq!(cfg.effort, "max");
        assert!(cfg.api_key.is_none());
        assert_eq!(cfg.max_tool_rounds, DEFAULT_MAX_TOOL_ROUNDS);
    }

    #[test]
    fn tool_round_budget_cli_overrides_file_and_zero_means_unlimited() {
        let file = FileConfig {
            agent: AgentFile {
                max_tool_rounds: Some(64),
                ..Default::default()
            },
            ..Default::default()
        };
        let cfg = Config::resolve(file, |_| None, Overrides::default()).unwrap();
        assert_eq!(cfg.max_tool_rounds, 64);

        let file = FileConfig {
            agent: AgentFile {
                max_tool_rounds: Some(64),
                ..Default::default()
            },
            ..Default::default()
        };
        let cfg = Config::resolve(
            file,
            |_| None,
            Overrides {
                max_tool_rounds: Some(0),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cfg.max_tool_rounds, 0);

        let parsed: FileConfig = toml::from_str("[agent]\nmax_tool_rounds = 1000000\n").unwrap();
        let cfg = Config::resolve(parsed, |_| None, Overrides::default()).unwrap();
        assert_eq!(cfg.max_tool_rounds, 1_000_000);
    }

    #[test]
    fn profile_sets_defaults() {
        let cfg = Config::resolve(
            FileConfig::default(),
            |_| None,
            Overrides {
                profile: Some("openrouter".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cfg.profile, Profile::Openrouter);
        assert_eq!(cfg.base_url, "https://openrouter.ai/api/v1");
    }

    #[test]
    fn llama_defaults_are_marked_for_runtime_discovery() {
        let cfg = Config::resolve(
            FileConfig::default(),
            env_from(&[("BERSERKER_API_KEY", "local-key")]),
            Overrides {
                profile: Some("llama".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cfg.profile, Profile::Llama);
        assert_eq!(cfg.base_url, "http://127.0.0.1:8081/v1");
        assert_eq!(cfg.model, "auto");
        assert_eq!(cfg.context_window, 1_048_576);
        assert!(cfg.llama_discover_model);
        assert!(cfg.llama_discover_context_window);
        assert_eq!(cfg.api_key.as_deref(), Some("local-key"));
    }

    #[test]
    fn llama_explicit_model_and_context_disable_only_their_discovery() {
        let cfg = Config::resolve(
            file_with(ProviderFile {
                profile: Some("llama".into()),
                model: Some("file-model".into()),
                ..Default::default()
            }),
            env_from(&[("BERSERKER_CONTEXT_WINDOW", "2000000")]),
            Overrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.model, "file-model");
        assert_eq!(cfg.context_window, 2_000_000);
        assert!(!cfg.llama_discover_model);
        assert!(!cfg.llama_discover_context_window);

        let cfg = Config::resolve(
            FileConfig::default(),
            |_| None,
            Overrides {
                profile: Some("llama".into()),
                model: Some("cli-model".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!cfg.llama_discover_model);
        assert!(cfg.llama_discover_context_window);
    }

    #[test]
    fn mythos_cost_and_effort_resolution() {
        let cfg = Config::resolve(
            file_with(ProviderFile {
                profile: Some("mythos".into()),
                max_cost_usd: Some(12.0),
                monthly_cap_usd: Some(100.0),
                effort: Some("low".into()),
                ..Default::default()
            }),
            |_| None,
            Overrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.max_cost_usd, 12.0);
        assert_eq!(cfg.monthly_cap_usd, Some(100.0));
        assert_eq!(cfg.effort, "low");

        // Mythos default cap is $50; CLI beats the file.
        let cfg = Config::resolve(
            file_with(ProviderFile {
                profile: Some("mythos".into()),
                ..Default::default()
            }),
            |_| None,
            Overrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.max_cost_usd, 50.0);
        assert_eq!(cfg.effort, "high");
        let cfg = Config::resolve(
            file_with(ProviderFile {
                profile: Some("mythos".into()),
                ..Default::default()
            }),
            |_| None,
            Overrides {
                max_cost_usd: Some(2.0),
                effort: Some("max".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cfg.max_cost_usd, 2.0);
        assert_eq!(cfg.effort, "max");

        // HTTP profiles default to no cap.
        let cfg = Config::resolve(FileConfig::default(), |_| None, Overrides::default()).unwrap();
        assert_eq!(cfg.max_cost_usd, 0.0);
        assert_eq!(cfg.monthly_cap_usd, None);

        // Bad effort / negative cap are refused.
        assert!(
            Config::resolve(
                file_with(ProviderFile {
                    profile: Some("mythos".into()),
                    effort: Some("turbo".into()),
                    ..Default::default()
                }),
                |_| None,
                Overrides::default()
            )
            .is_err()
        );
        assert!(
            Config::resolve(
                FileConfig::default(),
                |_| None,
                Overrides {
                    max_cost_usd: Some(-1.0),
                    ..Default::default()
                }
            )
            .is_err()
        );
    }
    #[test]
    fn unknown_profile_errors() {
        let err = Config::resolve(
            FileConfig::default(),
            |_| None,
            Overrides {
                profile: Some("bogus".into()),
                ..Default::default()
            },
        );
        assert!(err.is_err());
    }

    #[test]
    fn env_overrides_file_model() {
        let cfg = Config::resolve(
            file_with(ProviderFile {
                model: Some("file-model".into()),
                ..Default::default()
            }),
            env_from(&[("BERSERKER_MODEL", "env-model")]),
            Overrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.model, "env-model");
    }

    #[test]
    fn cli_overrides_env_model() {
        let cfg = Config::resolve(
            FileConfig::default(),
            env_from(&[("BERSERKER_MODEL", "env-model")]),
            Overrides {
                model: Some("cli-model".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cfg.model, "cli-model");
    }

    #[test]
    fn profile_specific_key_env_resolved() {
        let cfg = Config::resolve(
            FileConfig::default(),
            env_from(&[("OPENROUTER_API_KEY", "or-key")]),
            Overrides {
                profile: Some("openrouter".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cfg.api_key.as_deref(), Some("or-key"));
    }

    #[test]
    fn generic_key_beats_profile_specific() {
        let cfg = Config::resolve(
            FileConfig::default(),
            env_from(&[
                ("DEEPSEEK_API_KEY", "dsk"),
                ("BERSERKER_API_KEY", "generic"),
            ]),
            Overrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.api_key.as_deref(), Some("generic"));
    }

    #[test]
    fn engagement_defaults_are_fail_closed() {
        let cfg = Config::resolve(FileConfig::default(), |_| None, Overrides::default()).unwrap();
        assert!(cfg.scope.is_empty());
        assert!(cfg.bb_handle.is_none());
        assert_eq!(cfg.bb_header, "X-Bug-Bounty");
        assert_eq!(cfg.rate, 6.0); // default pacing
    }

    #[test]
    fn mythos_profile_has_no_key_and_reads_workspace_id() {
        let cfg = Config::resolve(
            file_with(ProviderFile {
                profile: Some("mythos".into()),
                workspace_id: Some("wrkspc_file".into()),
                ..Default::default()
            }),
            |_| None,
            Overrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.profile, Profile::Mythos);
        assert_eq!(cfg.model, "claude-mythos-5-2");
        assert!(cfg.api_key.is_none());
        assert_eq!(cfg.workspace_id.as_deref(), Some("wrkspc_file"));
    }

    #[test]
    fn rate_precedence_cli_over_env_over_file() {
        let file = FileConfig {
            engagement: EngagementFile {
                rate: Some(3.0),
                ..Default::default()
            },
            ..Default::default()
        };
        // file only
        assert_eq!(
            Config::resolve(
                FileConfig {
                    engagement: EngagementFile {
                        rate: Some(3.0),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                |_| None,
                Overrides::default()
            )
            .unwrap()
            .rate,
            3.0
        );
        // env beats file; cli beats env
        assert_eq!(
            Config::resolve(
                file,
                env_from(&[("BERSERKER_RATE", "10")]),
                Overrides {
                    rate: Some(0.0),
                    ..Default::default()
                },
            )
            .unwrap()
            .rate,
            0.0 // cli 0 (unlimited) wins
        );
    }

    #[test]
    fn engagement_resolves_from_file_and_env() {
        let file = FileConfig {
            engagement: EngagementFile {
                scope: vec!["example.com".into()],
                handle: Some("file-handle".into()),
                header: Some("X-HackerOne-Research".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let cfg = Config::resolve(
            file,
            env_from(&[("BERSERKER_BB_HANDLE", "env-handle")]),
            Overrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.scope, vec!["example.com".to_string()]);
        assert_eq!(cfg.bb_handle.as_deref(), Some("env-handle")); // env beats file
        assert_eq!(cfg.bb_header, "X-HackerOne-Research");
    }

    #[test]
    fn cli_scope_replaces_file_scope() {
        let file = FileConfig {
            engagement: EngagementFile {
                scope: vec!["file.example".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let cfg = Config::resolve(
            file,
            |_| None,
            Overrides {
                scope: vec!["cli.example".into()],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cfg.scope, vec!["cli.example".to_string()]);
    }

    #[test]
    fn context_window_defaults_to_profile() {
        let cfg = Config::resolve(FileConfig::default(), |_| None, Overrides::default()).unwrap();
        assert_eq!(cfg.context_window, 1_048_576); // deepseek-flash native window
    }

    #[test]
    fn context_window_precedence_cli_over_env_over_file() {
        let cw = |cw: u64| {
            file_with(ProviderFile {
                context_window: Some(cw),
                ..Default::default()
            })
        };
        // file only
        assert_eq!(
            Config::resolve(cw(1000), |_| None, Overrides::default())
                .unwrap()
                .context_window,
            1000
        );
        // env beats file
        assert_eq!(
            Config::resolve(
                cw(1000),
                env_from(&[("BERSERKER_CONTEXT_WINDOW", "2000")]),
                Overrides::default()
            )
            .unwrap()
            .context_window,
            2000
        );
        // cli beats env and file
        assert_eq!(
            Config::resolve(
                cw(1000),
                env_from(&[("BERSERKER_CONTEXT_WINDOW", "2000")]),
                Overrides {
                    context_window: Some(3000),
                    ..Default::default()
                }
            )
            .unwrap()
            .context_window,
            3000
        );
    }

    #[test]
    fn compact_at_defaults_to_profile_and_overrides() {
        // all profiles default to 0 (unset => fold only at the ~97% context ceiling)
        let cfg = Config::resolve(FileConfig::default(), |_| None, Overrides::default()).unwrap();
        assert_eq!(cfg.compact_at, 0);
        let cfg = Config::resolve(
            FileConfig::default(),
            |_| None,
            Overrides {
                profile: Some("mythos".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cfg.compact_at, 0);
        // env beats default
        let cfg = Config::resolve(
            FileConfig::default(),
            env_from(&[("BERSERKER_COMPACT_AT", "500000")]),
            Overrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.compact_at, 500_000);
        // cli beats env beats default
        let cfg = Config::resolve(
            FileConfig::default(),
            env_from(&[("BERSERKER_COMPACT_AT", "500000")]),
            Overrides {
                compact_at: Some(123_456),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cfg.compact_at, 123_456);
    }

    #[test]
    fn tool_timeout_defaults_to_1800s_and_honors_precedence() {
        let cfg = Config::resolve(FileConfig::default(), |_| None, Overrides::default()).unwrap();
        assert_eq!(cfg.tool_timeout_secs, 1_800);

        let file = FileConfig {
            agent: AgentFile {
                tool_timeout_secs: Some(600),
                ..Default::default()
            },
            ..Default::default()
        };
        let cfg = Config::resolve(file, |_| None, Overrides::default()).unwrap();
        assert_eq!(cfg.tool_timeout_secs, 600);

        let cfg = Config::resolve(
            FileConfig::default(),
            env_from(&[("BERSERKER_TOOL_TIMEOUT", "3600")]),
            Overrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.tool_timeout_secs, 3_600);

        let cfg = Config::resolve(
            FileConfig::default(),
            env_from(&[("BERSERKER_TOOL_TIMEOUT", "3600")]),
            Overrides {
                tool_timeout_secs: Some(0),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cfg.tool_timeout_secs, 0);
    }

    #[test]
    fn skills_dirs_union_dedup_and_order() {
        let file = FileConfig {
            skills: SkillsFile {
                dirs: vec!["/file/skills".into(), "/shared".into()],
            },
            ..Default::default()
        };
        let cfg = Config::resolve(
            file,
            env_from(&[("BERSERKER_SKILLS_DIR", "/env/a:/shared")]),
            Overrides {
                skills_dirs: vec![PathBuf::from("/cli/x"), PathBuf::from("/env/a")],
                ..Default::default()
            },
        )
        .unwrap();
        // CLI first, then env, then file; `/env/a` (CLI+env) and `/shared` (env+file)
        // each appear once, at their first occurrence.
        assert_eq!(
            cfg.skills_dirs,
            vec![
                PathBuf::from("/cli/x"),       // CLI
                PathBuf::from("/env/a"),       // CLI (also in env, deduped)
                PathBuf::from("/shared"),      // env (also in file, deduped)
                PathBuf::from("/file/skills"), // file
            ]
        );
    }

    #[test]
    fn skills_dirs_default_empty() {
        let cfg = Config::resolve(FileConfig::default(), |_| None, Overrides::default()).unwrap();
        assert!(cfg.skills_dirs.is_empty());
    }

    #[test]
    fn allow_write_union_dedup_and_order() {
        let file = FileConfig {
            engagement: EngagementFile {
                allow_write: vec!["/file/out".into(), "/shared".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let cfg = Config::resolve(
            file,
            env_from(&[("BERSERKER_ALLOW_WRITE", "/env/a:/shared")]),
            Overrides {
                allow_write: vec![PathBuf::from("/cli/x"), PathBuf::from("/env/a")],
                ..Default::default()
            },
        )
        .unwrap();
        // CLI first, then env, then file; `/env/a` (CLI+env) and `/shared` (env+file)
        // each appear once, at their first occurrence.
        assert_eq!(
            cfg.allow_write,
            vec![
                PathBuf::from("/cli/x"),
                PathBuf::from("/env/a"),
                PathBuf::from("/shared"),
                PathBuf::from("/file/out"),
            ]
        );
    }

    #[test]
    fn allow_write_default_empty() {
        let cfg = Config::resolve(FileConfig::default(), |_| None, Overrides::default()).unwrap();
        assert!(cfg.allow_write.is_empty());
    }

    #[test]
    fn slayer_off_by_default_on_from_any_source() {
        // Off unless requested.
        let off = Config::resolve(FileConfig::default(), |_| None, Overrides::default()).unwrap();
        assert!(!off.slayer);
        // CLI flag turns it on.
        let on = Config::resolve(
            FileConfig::default(),
            |_| None,
            Overrides {
                slayer: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(on.slayer);
        // A truthy env var turns it on.
        let on = Config::resolve(
            FileConfig::default(),
            env_from(&[("BERSERKER_SLAYER", "1")]),
            Overrides::default(),
        )
        .unwrap();
        assert!(on.slayer);
        // `[engagement].slayer = true` turns it on.
        let file = FileConfig {
            engagement: EngagementFile {
                slayer: Some(true),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(
            Config::resolve(file, |_| None, Overrides::default())
                .unwrap()
                .slayer
        );
    }

    #[test]
    fn project_context_on_by_default_off_from_any_source() {
        // On unless disabled.
        let on = Config::resolve(FileConfig::default(), |_| None, Overrides::default()).unwrap();
        assert!(on.project_context);
        // CLI `--no-project-context` turns it off.
        let off = Config::resolve(
            FileConfig::default(),
            |_| None,
            Overrides {
                no_project_context: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!off.project_context);
        // A truthy env var turns it off.
        let off = Config::resolve(
            FileConfig::default(),
            env_from(&[("BERSERKER_NO_PROJECT_CONTEXT", "1")]),
            Overrides::default(),
        )
        .unwrap();
        assert!(!off.project_context);
        // `[prompt].project_context = false` turns it off; `true` keeps it on.
        let file = FileConfig {
            prompt: PromptFile {
                project_context: Some(false),
            },
            ..Default::default()
        };
        assert!(
            !Config::resolve(file, |_| None, Overrides::default())
                .unwrap()
                .project_context
        );
        let file = FileConfig {
            prompt: PromptFile {
                project_context: Some(true),
            },
            ..Default::default()
        };
        assert!(
            Config::resolve(file, |_| None, Overrides::default())
                .unwrap()
                .project_context
        );
    }

    #[test]
    fn agent_bbs_defaults_off_with_default_user() {
        let cfg = Config::resolve(FileConfig::default(), |_| None, Overrides::default()).unwrap();
        assert!(cfg.agent_bbs.is_none());
        assert_eq!(cfg.bbs_user, "berserker");
    }

    #[test]
    fn agent_bbs_precedence_cli_over_env_over_file() {
        let file = FileConfig {
            agent_bbs: AgentBbsFile {
                endpoint: Some("file-host:1".into()),
                user: Some("file-user".into()),
            },
            ..Default::default()
        };
        // file only (endpoint + user)
        let cfg = Config::resolve(
            FileConfig {
                agent_bbs: AgentBbsFile {
                    endpoint: Some("file-host:1".into()),
                    user: Some("file-user".into()),
                },
                ..Default::default()
            },
            |_| None,
            Overrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.agent_bbs.as_deref(), Some("file-host:1"));
        assert_eq!(cfg.bbs_user, "file-user");
        // env beats file for the endpoint; CLI beats both; CLI user beats file user.
        let cfg = Config::resolve(
            file,
            env_from(&[("BERSERKER_AGENT_BBS", "env-host:2")]),
            Overrides {
                agent_bbs: Some("cli-host:3".into()),
                bbs_user: Some("cli-user".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cfg.agent_bbs.as_deref(), Some("cli-host:3"));
        assert_eq!(cfg.bbs_user, "cli-user");
    }

    #[test]
    fn agent_bbs_blank_is_treated_as_unset() {
        // An empty env value must not switch the board tools on.
        let cfg = Config::resolve(
            FileConfig::default(),
            env_from(&[("BERSERKER_AGENT_BBS", "   ")]),
            Overrides::default(),
        )
        .unwrap();
        assert!(cfg.agent_bbs.is_none());
    }

    #[test]
    fn telegram_defaults_on_with_default_channel_and_url() {
        let cfg = Config::resolve(FileConfig::default(), |_| None, Overrides::default()).unwrap();
        let tg = cfg.telegram.expect("telegram active by default");
        assert_eq!(tg.channel, "berserker");
        assert_eq!(tg.url, "http://127.0.0.1:5000");
        assert_eq!(tg.poll_secs, 30);
        // Inbound steering is opt-in: off unless explicitly requested.
        assert!(!tg.inbound, "inbound must be off by default");
    }

    #[test]
    fn telegram_inbound_opt_in_sources() {
        // --tg-inbound enables it.
        let tg = Config::resolve(
            FileConfig::default(),
            |_| None,
            Overrides {
                tg_inbound: true,
                ..Default::default()
            },
        )
        .unwrap()
        .telegram
        .unwrap();
        assert!(tg.inbound);
        assert_eq!(tg.poll_secs, 30);

        // --tg-poll implies --tg-inbound (and sets the interval).
        let tg = Config::resolve(
            FileConfig::default(),
            |_| None,
            Overrides {
                tg_poll: Some(10),
                ..Default::default()
            },
        )
        .unwrap()
        .telegram
        .unwrap();
        assert!(tg.inbound, "--tg-poll must imply inbound");
        assert_eq!(tg.poll_secs, 10);

        // [telegram].inbound = true enables it from the file.
        let file = FileConfig {
            telegram: TelegramFile {
                inbound: Some(true),
                ..Default::default()
            },
            ..Default::default()
        };
        let tg = Config::resolve(file, |_| None, Overrides::default())
            .unwrap()
            .telegram
            .unwrap();
        assert!(tg.inbound);
    }

    #[test]
    fn telegram_poll_env_does_not_enable_inbound() {
        // $BERSERKER_TG_POLL sets the interval but must NOT flip inbound on (no env
        // enable, by construction — only CLI/file enable).
        let tg = Config::resolve(
            FileConfig::default(),
            env_from(&[("BERSERKER_TG_POLL", "5")]),
            Overrides::default(),
        )
        .unwrap()
        .telegram
        .unwrap();
        assert_eq!(tg.poll_secs, 5);
        assert!(!tg.inbound, "env poll interval must not enable inbound");
    }

    #[test]
    fn telegram_no_flag_disables() {
        let cfg = Config::resolve(
            FileConfig::default(),
            |_| None,
            Overrides {
                no_telegram: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(cfg.telegram.is_none());
    }

    #[test]
    fn telegram_enabled_false_in_file_disables() {
        let file = FileConfig {
            telegram: TelegramFile {
                enabled: Some(false),
                ..Default::default()
            },
            ..Default::default()
        };
        let cfg = Config::resolve(file, |_| None, Overrides::default()).unwrap();
        assert!(cfg.telegram.is_none());
    }

    #[test]
    fn telegram_channel_and_url_precedence() {
        let mk_file = || FileConfig {
            telegram: TelegramFile {
                url: Some("http://file:1".into()),
                channel: Some("filechan".into()),
                enabled: None,
                poll_secs: None,
                inbound: None,
            },
            ..Default::default()
        };
        // file only
        let tg = Config::resolve(mk_file(), |_| None, Overrides::default())
            .unwrap()
            .telegram
            .unwrap();
        assert_eq!(tg.url, "http://file:1");
        assert_eq!(tg.channel, "filechan");
        // env beats file
        let tg = Config::resolve(
            mk_file(),
            env_from(&[
                ("TELEGRAM_RELAY_URL", "http://env:2"),
                ("BERSERKER_TG_CHANNEL", "envchan"),
            ]),
            Overrides::default(),
        )
        .unwrap()
        .telegram
        .unwrap();
        assert_eq!(tg.url, "http://env:2");
        assert_eq!(tg.channel, "envchan");
        // cli beats env + file
        let tg = Config::resolve(
            mk_file(),
            env_from(&[
                ("TELEGRAM_RELAY_URL", "http://env:2"),
                ("BERSERKER_TG_CHANNEL", "envchan"),
            ]),
            Overrides {
                tg_channel: Some("clichan".into()),
                tg_url: Some("http://cli:3".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .telegram
        .unwrap();
        assert_eq!(tg.url, "http://cli:3");
        assert_eq!(tg.channel, "clichan");
    }

    #[test]
    fn kiroku_defaults_on_and_respects_disable_and_precedence() {
        let cfg = Config::resolve(FileConfig::default(), |_| None, Overrides::default()).unwrap();
        let k = cfg.kiroku.expect("kiroku active by default");
        assert!(k.bin.is_none());
        assert!(k.agent_id.is_none());

        // Disable via CLI, env, or config file
        let off_cli = Config::resolve(
            FileConfig::default(),
            |_| None,
            Overrides {
                no_kiroku: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(off_cli.kiroku.is_none());

        let off_env = Config::resolve(
            FileConfig::default(),
            env_from(&[("BERSERKER_NO_KIROKU", "1")]),
            Overrides::default(),
        )
        .unwrap();
        assert!(off_env.kiroku.is_none());

        let off_file = Config::resolve(
            FileConfig {
                kiroku: KirokuFile {
                    enabled: Some(false),
                    ..Default::default()
                },
                ..Default::default()
            },
            |_| None,
            Overrides::default(),
        )
        .unwrap();
        assert!(off_file.kiroku.is_none());

        // CLI > env > file for agent_id
        let mk_file = || FileConfig {
            kiroku: KirokuFile {
                enabled: None,
                bin: Some("/file/kiroku".into()),
                agent_id: Some("file_agent".into()),
            },
            ..Default::default()
        };
        let k_file = Config::resolve(mk_file(), |_| None, Overrides::default())
            .unwrap()
            .kiroku
            .unwrap();
        assert_eq!(k_file.bin.as_deref(), Some("/file/kiroku"));
        assert_eq!(k_file.agent_id.as_deref(), Some("file_agent"));

        let k_env = Config::resolve(
            mk_file(),
            env_from(&[
                ("KIROKU_BIN", "/env/kiroku"),
                ("KIROKU_AGENT_ID", "env_agent"),
            ]),
            Overrides::default(),
        )
        .unwrap()
        .kiroku
        .unwrap();
        assert_eq!(k_env.bin.as_deref(), Some("/env/kiroku"));
        assert_eq!(k_env.agent_id.as_deref(), Some("env_agent"));

        let k_cli = Config::resolve(
            mk_file(),
            env_from(&[("KIROKU_AGENT_ID", "env_agent")]),
            Overrides {
                kiroku_agent: Some("cli_agent".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .kiroku
        .unwrap();
        assert_eq!(k_cli.agent_id.as_deref(), Some("cli_agent"));
    }

    #[test]
    fn kiroku_only_strips_ambient_surfaces_and_forces_kiroku_on() {
        let file = FileConfig {
            engagement: EngagementFile {
                slayer: Some(true),
                allow_write: vec!["/tmp/extra".into()],
                ..Default::default()
            },
            skills: SkillsFile {
                dirs: vec!["/tmp/skills".into()],
            },
            agent_bbs: AgentBbsFile {
                endpoint: Some("127.0.0.1:8008".into()),
                user: None,
            },
            telegram: TelegramFile {
                enabled: Some(true),
                inbound: Some(true),
                ..Default::default()
            },
            prompt: PromptFile {
                project_context: Some(true),
            },
            kiroku: KirokuFile {
                enabled: Some(false),
                bin: Some("/usr/local/bin/kiroku".into()),
                agent_id: None,
            },
            ..Default::default()
        };
        let cfg = Config::resolve(
            file,
            env_from(&[
                ("BERSERKER_SLAYER", "1"),
                ("BERSERKER_NO_KIROKU", "1"),
                ("BERSERKER_AGENT_BBS", "127.0.0.1:9000"),
                ("BERSERKER_SKILLS_DIR", "/tmp/env-skills"),
            ]),
            Overrides {
                kiroku_only: true,
                kiroku_agent: Some("deepseek".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(cfg.kiroku_only);
        assert!(!cfg.slayer);
        assert!(!cfg.project_context);
        assert!(cfg.telegram.is_none());
        assert!(cfg.agent_bbs.is_none());
        assert!(cfg.skills_dirs.is_empty());
        assert!(cfg.allow_write.is_empty());
        let kc = cfg
            .kiroku
            .expect("kiroku must stay enabled under --kiroku-only");
        assert_eq!(kc.agent_id.as_deref(), Some("deepseek"));
        assert_eq!(kc.bin.as_deref(), Some("/usr/local/bin/kiroku"));
    }

    #[test]
    fn env_file_parses_dotenv_and_rejects_world_readable_permissions() {
        let parsed = parse_env_file(
            "# comment\nDEEPSEEK_API_KEY=sk-one\nexport OPENAI_API_KEY=\"sk-two\"\nEMPTY=\nBAD-KEY=nope\nSINGLE='sk-three'\n",
        );
        assert_eq!(
            parsed.get("DEEPSEEK_API_KEY").map(String::as_str),
            Some("sk-one")
        );
        assert_eq!(
            parsed.get("OPENAI_API_KEY").map(String::as_str),
            Some("sk-two")
        );
        assert_eq!(parsed.get("SINGLE").map(String::as_str), Some("sk-three"));
        assert!(!parsed.contains_key("EMPTY"));
        assert!(!parsed.contains_key("BAD-KEY"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = std::env::temp_dir()
                .join(format!("berserker-env-file-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let p = dir.join("env");
            std::fs::write(&p, "DEEPSEEK_API_KEY=sk-secret-test\n").unwrap();

            // Group/world readable -> fail-closed (ignored)
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(load_env_file(&p).is_empty());

            // 0600 -> loaded cleanly
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
            let loaded = load_env_file(&p);
            assert_eq!(
                loaded.get("DEEPSEEK_API_KEY").map(String::as_str),
                Some("sk-secret-test")
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn context_mode_and_compact_model_precedence_and_validation() {
        let default_cfg = Config::resolve(FileConfig::default(), |_| None, Overrides::default())
            .expect("default config resolves");
        assert_eq!(default_cfg.context_mode, ContextMode::Summarize);
        assert_eq!(default_cfg.compact_model, None);

        let parsed: FileConfig =
            toml::from_str("[context]\nmode = \"rotate\"\ncompact_model = \"deepseek-chat\"\n")
                .unwrap();
        let from_file = Config::resolve(parsed, |_| None, Overrides::default()).unwrap();
        assert_eq!(from_file.context_mode, ContextMode::Rotate);
        assert_eq!(from_file.compact_model.as_deref(), Some("deepseek-chat"));

        let from_env = Config::resolve(
            FileConfig::default(),
            env_from(&[
                ("BERSERKER_CONTEXT_MODE", "rotate"),
                ("BERSERKER_COMPACT_MODEL", "fallback-mini"),
            ]),
            Overrides::default(),
        )
        .unwrap();
        assert_eq!(from_env.context_mode, ContextMode::Rotate);
        assert_eq!(from_env.compact_model.as_deref(), Some("fallback-mini"));

        let from_cli = Config::resolve(
            FileConfig {
                context: ContextFile {
                    mode: Some("rotate".into()),
                    compact_model: Some("file-model".into()),
                },
                ..Default::default()
            },
            env_from(&[("BERSERKER_CONTEXT_MODE", "rotate")]),
            Overrides {
                context_mode: Some("summarize".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(from_cli.context_mode, ContextMode::Summarize);

        let bad = Config::resolve(
            FileConfig::default(),
            |_| None,
            Overrides {
                context_mode: Some("invalid-mode".into()),
                ..Default::default()
            },
        );
        assert!(bad.is_err());
    }

    #[test]
    fn hooks_parse_and_disable_under_no_hooks_or_kiroku_only() {
        let toml_src = r#"
            [hooks.pre_compact]
            command = ["sh", "-c", "exit 0"]
            fail_closed = true

            [[hooks.post_compact]]
            command = ["sh", "-c", "echo '{}'"]
            timeout_secs = 5

            [hooks.session_end]
            command = ["sh", "-c", "true"]
        "#;
        let parsed: FileConfig = toml::from_str(toml_src).unwrap();
        let cfg = Config::resolve(parsed, |_| None, Overrides::default()).unwrap();
        assert_eq!(cfg.hooks.pre_compact.len(), 1);
        assert!(cfg.hooks.pre_compact[0].fail_closed);
        assert_eq!(cfg.hooks.pre_compact[0].timeout_secs, 10);
        assert_eq!(cfg.hooks.post_compact.len(), 1);
        assert_eq!(cfg.hooks.post_compact[0].timeout_secs, 5);
        assert_eq!(cfg.hooks.session_end.len(), 1);

        let parsed2: FileConfig = toml::from_str(toml_src).unwrap();
        let no_hooks_cfg = Config::resolve(
            parsed2,
            |_| None,
            Overrides {
                no_hooks: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(no_hooks_cfg.hooks.is_empty());

        let parsed3: FileConfig = toml::from_str(toml_src).unwrap();
        let kiroku_only_cfg = Config::resolve(
            parsed3,
            |_| None,
            Overrides {
                kiroku_only: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(kiroku_only_cfg.hooks.is_empty());
    }

    #[test]
    fn cred_proxy_resolves_and_disables_under_kiroku_only() {
        let parsed: FileConfig = toml::from_str(
            r#"
            [credentials]
            proxy = true
            file = "/tmp/custom-creds.toml"
            "#,
        )
        .unwrap();
        let cfg = Config::resolve(parsed, |_| None, Overrides::default()).unwrap();
        assert!(cfg.cred_proxy);
        assert_eq!(
            cfg.credentials_file.as_deref(),
            Some(std::path::Path::new("/tmp/custom-creds.toml"))
        );

        let parsed_ko: FileConfig = toml::from_str(
            r#"
            [credentials]
            proxy = true
            file = "/tmp/custom-creds.toml"
            "#,
        )
        .unwrap();
        let ko_cfg = Config::resolve(
            parsed_ko,
            env_from(&[
                ("BERSERKER_CRED_PROXY", "1"),
                ("BERSERKER_CREDENTIALS_FILE", "/tmp/env-creds.toml"),
            ]),
            Overrides {
                kiroku_only: true,
                cred_proxy: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!ko_cfg.cred_proxy);
        assert!(ko_cfg.credentials_file.is_none());
        assert!(ko_cfg.cred_broker.is_empty());
    }
}
