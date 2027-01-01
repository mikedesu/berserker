//! Mythos through the Claude Agent SDK bridge (ROADMAP Slice 7e-i).
//!
//! berserker spawns a small Python sidecar ([`bridge/`](../../bridge)) that owns
//! the SDK conversation — model, system prompt, prompt caching, thinking-block
//! replay, compaction, and the per-run budget. This module is the Rust end of the
//! JSON-lines protocol: it starts and supervises the sidecar and maps its events
//! onto the existing [`Provider`] stream, so `chat`/`repl` need no special case.
//!
//! The SDK's built-in tools and user/project settings are disabled. Saved chat
//! sends input verbatim and can advertise only the two project inspection tools.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use futures_util::stream;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::Mutex;
use uuid::Uuid;

use super::{
    ContextSplit, EventStream, FinishReason, Message, Provider, ProviderError, ProviderHandoff,
    ResponseUsage, StreamEvent, ToolChoice, ToolSpec, Usage,
};
use crate::session::{ChatCheckpoint, SpendLedger};

/// Default per-run cap for Mythos. `0` (or an unset config) disables it.
pub const DEFAULT_MAX_BUDGET_USD: f64 = 50.0;
/// Operator decision (2026-11-18): Mythos effort defaults to `high`.
pub const DEFAULT_EFFORT: &str = "high";
/// Selectable Mythos effort levels (the SDK's `EffortLevel`).
pub const EFFORT_LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
pub const DEFAULT_MODEL: &str = "claude-mythos-5-2";
pub(crate) const LIST_PROJECT_FILES: &str = "list_project_files";
pub(crate) const READ_PROJECT_FILE: &str = "read_project_file";

fn is_saved_chat_tool(name: &str) -> bool {
    matches!(name, LIST_PROJECT_FILES | READ_PROJECT_FILE)
}

pub(crate) struct ChatToolResult {
    pub call_id: String,
    pub content: String,
    pub is_error: bool,
}

#[derive(Default)]
pub(crate) struct ClosedChat {
    pub usage: Usage,
    /// Run total, when the interrupted SDK turn returned its final cost.
    pub spent_usd: Option<f64>,
    pub cost_warning: Option<(f64, f64, u32)>,
    pub cost_cap: bool,
    pub refusal: Option<String>,
}

/// Everything the Rust side needs to start a bridge.
#[derive(Clone)]
pub struct BridgeConfig {
    pub model: String,
    /// Provider profile name written to the spend ledger.
    pub profile: String,
    /// Resolved workspace selector; `None` fails before any process is spawned.
    pub workspace_id: Option<String>,
    /// Total per-run cap in USD. `None` = no cap; each SDK session gets the
    /// remaining allowance after restarts.
    pub max_budget_usd: Option<f64>,
    pub effort: String,
    /// Model context window selected by the Rust config. `0` means unknown;
    /// forwarded to the sidecar as the live gauge denominator and default SDK
    /// auto-compact window (`CLAUDE_CODE_AUTO_COMPACT_WINDOW`).
    pub context_window: u64,
    /// Optional explicit auto-compact window override in tokens (`0` = use full
    /// `context_window`, letting the SDK compact near ~96.7%).
    pub compact_at: u64,
    /// Configured `shell` wall-clock timeout in seconds (`0` = unlimited).
    /// Forwarded so the sidecar's `MCP_TOOL_TIMEOUT` stays above Rust's timeout.
    pub tool_timeout_secs: u64,
    /// Best-effort spend ledger; `None` in tests and when the DB is unavailable.
    pub ledger: Option<SpendLedger>,
    /// `None` uses the `uv run --project <bridge>` recipe. Tests inject a fake
    /// sidecar here; `Some(argv)` is run verbatim.
    pub command: Option<Vec<String>>,
    /// Explicit bridge project directory, overriding discovery.
    pub bridge_dir: Option<PathBuf>,
    text_chat: bool,
}

impl std::fmt::Debug for BridgeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never render the workspace selector or the ledger in debug output.
        f.debug_struct("BridgeConfig")
            .field("model", &self.model)
            .field("profile", &self.profile)
            .field("max_budget_usd", &self.max_budget_usd)
            .field("effort", &self.effort)
            .field("context_window", &self.context_window)
            .field("compact_at", &self.compact_at)
            .field("tool_timeout_secs", &self.tool_timeout_secs)
            .field("command", &self.command)
            .field("bridge_dir", &self.bridge_dir)
            .finish_non_exhaustive()
    }
}

impl BridgeConfig {
    pub fn new(model: impl Into<String>) -> Self {
        BridgeConfig {
            model: model.into(),
            profile: "mythos".into(),
            workspace_id: None,
            max_budget_usd: Some(DEFAULT_MAX_BUDGET_USD),
            effort: DEFAULT_EFFORT.into(),
            context_window: 0,
            compact_at: 0,
            tool_timeout_secs: crate::tools::shell::DEFAULT_TOOL_TIMEOUT_SECS,
            ledger: None,
            command: None,
            bridge_dir: None,
            text_chat: false,
        }
    }
}

/// The provider itself. One instance owns one paid run; SDK sidecars may restart
/// as tool signatures/history change while Rust preserves cumulative spend.
pub struct MythosBridge {
    cfg: BridgeConfig,
    inner: Arc<Mutex<Inner>>,
    /// Set by the orchestration once a persisted session exists.
    session_id: Arc<StdMutex<Option<String>>>,
}

impl MythosBridge {
    pub fn new(cfg: BridgeConfig) -> Self {
        MythosBridge {
            cfg,
            inner: Arc::new(Mutex::new(Inner::default())),
            session_id: Arc::new(StdMutex::new(None)),
        }
    }

    pub(crate) fn for_saved_chat(
        mut cfg: BridgeConfig,
        checkpoint: Option<ChatCheckpoint>,
        history: &[Message],
    ) -> Self {
        cfg.text_chat = true;
        let mut bridge = Self::new(cfg);
        if let Some(checkpoint) = checkpoint {
            bridge.inner = Arc::new(Mutex::new(Inner {
                resume: Some((checkpoint, history.to_vec())),
                ..Inner::default()
            }));
        }
        bridge
    }

    /// Keep the bridge's history aligned with the saved exchange. The SDK owns
    /// the intermediate tool messages, and Rust saves only the visible reply.
    pub(crate) async fn finish_saved_chat_turn(
        &self,
        reply: Option<&Message>,
    ) -> Option<ChatCheckpoint> {
        let mut inner = self.inner.lock().await;
        if let Some(reply) = reply {
            inner.sent.push(reply.clone());
        }
        inner.checkpoint
    }

    /// Interrupt the SDK and allow it to report the final charge before closing
    /// the conversation. The next turn starts from the settled local history.
    pub(crate) async fn close_saved_chat(&self) -> ClosedChat {
        debug_assert!(self.cfg.text_chat);
        let mut inner = self.inner.lock().await;
        inner.resume = None;
        let result = if inner.turn_active || inner.paused {
            if let Some(process) = &mut inner.process {
                tokio::time::timeout(
                    Duration::from_secs(2),
                    interrupt_turn(process, self.cfg.max_budget_usd),
                )
                .await
                .ok()
                .and_then(Result::ok)
            } else {
                None
            }
        } else {
            None
        };
        let mut closed = ClosedChat::default();
        if let Some((event, refusal)) = result {
            closed.refusal = refusal;
            if let Some(BridgeEvent::TurnDone {
                usage,
                cost_usd,
                stop_reason,
                error_kind,
                ..
            }) = event
            {
                closed.usage = usage.unwrap_or_default();
                closed.cost_cap = error_kind.as_deref() == Some("cost_cap");
                if stop_reason.as_deref() == Some("content_filter") {
                    closed
                        .refusal
                        .get_or_insert_with(|| "unspecified".to_owned());
                }
                if let Some(cost) = cost_usd.filter(|cost| cost.is_finite() && *cost >= 0.0) {
                    let cap = self.cfg.max_budget_usd;
                    let (delta, percent) = inner.account_cost(cost, cap);
                    record_charge(
                        self.cfg.ledger.as_ref(),
                        &self.cfg.profile,
                        &self.cfg.model,
                        &self.session_id,
                        usage,
                        delta,
                    );
                    closed.spent_usd = Some(inner.spent_usd);
                    closed.cost_warning =
                        percent.zip(cap).map(|(p, cap)| (inner.spent_usd, cap, p));
                }
            }
        }
        if let Some(process) = &mut inner.process {
            let _ = tokio::time::timeout(Duration::from_secs(2), async {
                send(process, &json!({"type": "shutdown"})).await?;
                process
                    .child
                    .wait()
                    .await
                    .map_err(|e| bridge_error(e.to_string()))?;
                Ok::<_, ProviderError>(())
            })
            .await;
        }
        inner.stop().await;
        closed
    }

    /// Attach this run to a persisted session for the spend ledger.
    pub fn set_session_id(&self, id: &str) {
        *self.session_id.lock().unwrap_or_else(|e| e.into_inner()) = Some(id.to_string());
    }

    /// The total per-run cap in force, if any (for the operator stop line).
    pub fn cap_usd(&self) -> Option<f64> {
        self.cfg.max_budget_usd
    }
}

#[derive(Default)]
struct Inner {
    process: Option<Process>,
    /// The system prompt installed in the current SDK session.
    system_prompt: Option<String>,
    /// Signature of the tool specs installed in the current SDK session.
    installed_tools: Option<String>,
    /// Conversation messages the sidecar already knows, in order.
    sent: Vec<Message>,
    /// A turn was started but never reached `turn_done` (the stream was dropped).
    turn_active: bool,
    /// The SDK turn is blocked waiting for these tool results.
    paused: bool,
    pending_calls: Vec<String>,
    /// Run-cumulative spend, preserved across sidecar restarts.
    spent_usd: f64,
    /// The current SDK session's last reported cumulative cost.
    last_sdk_cost_usd: f64,
    warned_50: bool,
    warned_80: bool,
    /// Supplied only when opening a saved chat, along with its settled prefix.
    resume: Option<(ChatCheckpoint, Vec<Message>)>,
    checkpoint: Option<ChatCheckpoint>,
}

struct Process {
    child: Child,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
}

impl Inner {
    async fn stop(&mut self) {
        if let Some(mut process) = self.process.take() {
            crate::diagnostics::emit(
                crate::diagnostics::EventKind::ProviderLifecycle,
                crate::diagnostics::Fields::provider(
                    crate::diagnostics::ProviderKind::Mythos,
                    crate::diagnostics::ProviderState::Stopped,
                ),
            );
            let _ = process.stdin.shutdown().await;
            let _ = process.child.kill().await;
            let _ = process.child.wait().await;
        }
        // The run total is independent of the SDK session's cumulative baseline.
        self.last_sdk_cost_usd = 0.0;
        self.system_prompt = None;
        self.installed_tools = None;
        self.sent.clear();
        self.turn_active = false;
        self.paused = false;
        self.pending_calls.clear();
        self.checkpoint = None;
    }

    async fn start(
        &mut self,
        cfg: &BridgeConfig,
        system_prompt: Option<&str>,
        tools: &[ToolSpec],
        resume: Option<ChatCheckpoint>,
    ) -> Result<bool, ProviderError> {
        // Each SDK client gets only the remaining run allowance.
        let remaining = cfg
            .max_budget_usd
            .map(|cap| (cap - self.spent_usd).max(0.0));
        if remaining == Some(0.0) {
            return Err(bridge_error("Mythos cost cap exhausted"));
        }
        let mut child = spawn_sidecar(cfg)?;
        crate::diagnostics::emit(
            crate::diagnostics::EventKind::BridgeEvent,
            crate::diagnostics::Fields::bridge(crate::diagnostics::BridgeEventKind::Spawned)
                .with_counts(None, Some(tools.len()), Some(0)),
        );
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| bridge_error("sidecar stdin was not piped"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| bridge_error("sidecar stdout was not piped"))?;
        let tool_specs = serde_json::to_value(tools)
            .map_err(|e| bridge_error(format!("encoding tool specs: {e}")))?;
        let init = json!({
            "type": "init",
            "model": cfg.model,
            "system_prompt": system_prompt,
            "tools": tool_specs,
            "workspace_id": cfg.workspace_id,
            "max_budget_usd": remaining,
            "effort": cfg.effort,
            "context_window": cfg.context_window,
            "compact_at": cfg.compact_at,
            "tool_timeout_secs": cfg.tool_timeout_secs,
            "credential_source": "stored",
            "text_chat": cfg.text_chat,
            "resume": resume.map(|saved| saved.sdk_id.to_string()),
        });
        let mut process = Process {
            child,
            stdin,
            lines: BufReader::new(stdout).lines(),
        };
        send(&mut process, &init).await?;

        let resumed = if cfg.text_chat {
            loop {
                match read_event(&mut process).await? {
                    BridgeEvent::Diagnostic {
                        event,
                        tool_names,
                        call_ids,
                        pending_count,
                        resumed,
                        fatal,
                        ..
                    } => record_bridge_diagnostic(
                        event,
                        &tool_names,
                        &call_ids,
                        pending_count,
                        resumed,
                        fatal,
                    ),
                    BridgeEvent::Ready { resumed } => {
                        record_bridge_event(crate::diagnostics::BridgeEventKind::Ready);
                        break resumed;
                    }
                    BridgeEvent::Error {
                        message,
                        error_kind,
                        ..
                    } => {
                        return Err(classified_bridge_error(error_kind.as_deref(), message));
                    }
                    _ => {
                        return Err(bridge_error(
                            "expected the saved Mythos chat bridge to acknowledge init",
                        ));
                    }
                }
            }
        } else {
            false
        };
        if resumed {
            let saved = resume.ok_or_else(|| bridge_error("unexpected SDK session resume"))?;
            self.last_sdk_cost_usd = saved.sdk_cost_usd;
        }
        self.process = Some(process);
        self.system_prompt = system_prompt.map(str::to_string);
        self.installed_tools = Some(tools_signature(tools)?);
        self.sent.clear();
        Ok(resumed)
    }

    fn account_cost(&mut self, cost: f64, cap: Option<f64>) -> (f64, Option<u32>) {
        let delta = if cost >= self.last_sdk_cost_usd {
            cost - self.last_sdk_cost_usd
        } else {
            // A reset starts a new SDK cost counter.
            cost
        };
        self.last_sdk_cost_usd = cost;
        self.spent_usd += delta;
        let percent = cap
            .filter(|cap| *cap > 0.0)
            .map_or(0, |cap| (self.spent_usd / cap * 100.0) as u32);
        let warning = if percent >= 80 && !self.warned_80 {
            self.warned_80 = true;
            self.warned_50 = true;
            Some(80)
        } else if percent >= 50 && !self.warned_50 {
            self.warned_50 = true;
            Some(50)
        } else {
            None
        };
        (delta, warning)
    }
}

fn record_charge(
    ledger: Option<&SpendLedger>,
    profile: &str,
    model: &str,
    session_id: &StdMutex<Option<String>>,
    usage: Option<Usage>,
    delta: f64,
) {
    if delta > 0.0
        && let Some(ledger) = ledger
    {
        let id = session_id.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Err(e) = ledger.record(
            profile,
            model,
            id.as_deref(),
            &usage.unwrap_or_default(),
            delta,
        ) {
            tracing::warn!(error = %e, "failed to record Mythos spend");
        }
    }
}

async fn interrupt_turn(
    process: &mut Process,
    cost_cap_usd: Option<f64>,
) -> Result<(Option<BridgeEvent>, Option<String>), ProviderError> {
    send(process, &json!({"type": "interrupt"})).await?;
    let mut refusal = None;
    loop {
        match read_event(process).await {
            Ok(done @ BridgeEvent::TurnDone { .. }) => {
                if let BridgeEvent::TurnDone {
                    usage, cost_usd, ..
                } = &done
                {
                    crate::diagnostics::emit(
                        crate::diagnostics::EventKind::BridgeEvent,
                        crate::diagnostics::Fields::bridge(
                            crate::diagnostics::BridgeEventKind::TurnDone,
                        )
                        .with_usage(usage.as_ref())
                        .with_cost(*cost_usd, cost_cap_usd),
                    );
                }
                return Ok((Some(done), refusal));
            }
            Ok(BridgeEvent::Refusal { category }) => {
                record_bridge_event(crate::diagnostics::BridgeEventKind::Refusal);
                refusal = Some(category);
            }
            Ok(BridgeEvent::Diagnostic {
                event,
                tool_names,
                call_ids,
                pending_count,
                resumed,
                fatal,
                ..
            }) => record_bridge_diagnostic(
                event,
                &tool_names,
                &call_ids,
                pending_count,
                resumed,
                fatal,
            ),
            // Carry a refusal even if the SDK closes the stream before reporting cost.
            Ok(BridgeEvent::Error { .. }) | Err(_) => return Ok((None, refusal)),
            _ => {}
        }
    }
}

fn spawn_sidecar(cfg: &BridgeConfig) -> Result<Child, ProviderError> {
    let mut command = match &cfg.command {
        Some(argv) if !argv.is_empty() => {
            let mut c = tokio::process::Command::new(&argv[0]);
            c.args(&argv[1..]);
            c
        }
        Some(_) => return Err(bridge_error("empty bridge command override")),
        None => {
            let dir = discover_bridge_dir(cfg.bridge_dir.as_deref())?;
            let mut c = tokio::process::Command::new("uv");
            c.arg("run")
                .arg("--project")
                .arg(&dir)
                .arg("--quiet")
                // Installation already synchronized the locked environment.
                // Runtime must not mutate it or reach a package index.
                .arg("--no-sync")
                .arg("python")
                .arg("-m")
                .arg("berserker_bridge");
            c
        }
    };
    // The SDK reads the Claude Code login from its on-disk config. Start from a
    // least-privilege environment so unrelated provider keys, tokens, proxy
    // credentials, and caller-supplied Anthropic headers cannot reach Python or
    // the SDK subprocess. The workspace selector travels over the private pipe.
    command.env_clear();
    command.envs(sidecar_environment(std::env::vars_os()));
    #[cfg(unix)]
    // The terminal sends Ctrl-C to its foreground process group. Isolate every
    // sidecar (saved chat and tool-bearing autonomy alike) so Rust alone owns the
    // interrupt and can leave the committed SQLite transcript resumable.
    command.process_group(0);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // SDK/uv diagnostics are not a trusted log surface: they can contain
        // request metadata or headers. Actionable bridge failures use stdout's
        // structured protocol; discard raw stderr rather than risk a secret leak.
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command.spawn().map_err(|e| {
        bridge_error(format!(
            "failed to start the Mythos bridge: {e}. Requires `uv` and Python 3.10+; \
             re-run `make install` (or `uv sync --project bridge --frozen` in a checkout)."
        ))
    })
}

/// Non-secret process settings required to locate uv, the stored Claude Code
/// login, locale data, temporary storage, and custom certificate bundles.
/// Provider credentials and network proxy variables are deliberately absent.
const SIDECAR_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "TMP",
    "TEMP",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "NO_COLOR",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "CLAUDE_CONFIG_DIR",
    // macOS Keychain session + CoreFoundation text encoding for Claude CLI / Python UTF-8 stdio.
    "SECURITYSESSIONID",
    "__CF_USER_TEXT_ENCODING",
    "PYTHONUTF8",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "MCP_TOOL_TIMEOUT",
];

fn sidecar_environment(
    environment: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    environment
        .into_iter()
        .filter(|(name, _)| {
            SIDECAR_ENV_ALLOWLIST
                .iter()
                .any(|allowed| name == OsStr::new(allowed))
        })
        .collect()
}

/// Find the `bridge/` project: explicit path, `$BERSERKER_BRIDGE_DIR`, next to
/// the executable, the per-user data dir (installed layout), then this checkout.
fn discover_bridge_dir(explicit: Option<&Path>) -> Result<PathBuf, ProviderError> {
    let looks_like_project = |p: &Path| p.join("pyproject.toml").is_file();
    if let Some(dir) = explicit {
        if looks_like_project(dir) {
            return Ok(dir.to_path_buf());
        }
        return Err(bridge_error(format!(
            "not a bridge project (no pyproject.toml): {}",
            dir.display()
        )));
    }
    if let Ok(dir) = std::env::var("BERSERKER_BRIDGE_DIR") {
        let dir = PathBuf::from(dir);
        if looks_like_project(&dir) {
            return Ok(dir);
        }
        return Err(bridge_error(format!(
            "$BERSERKER_BRIDGE_DIR is not a bridge project (no pyproject.toml): {}",
            dir.display()
        )));
    }

    let executable = std::env::current_exe().ok();
    let app_data_dir = crate::config::data_dir();
    let base_data_dir = directories::BaseDirs::new().map(|dirs| dirs.data_dir().to_path_buf());
    let mut candidates = bridge_candidates(executable.as_deref(), base_data_dir.as_deref());
    if let Some(dir) = app_data_dir {
        let xdg_bridge = dir.join("bridge");
        if !candidates.contains(&xdg_bridge) {
            // Prefer explicit $BERSERKER_DATA_DIR / XDG ~/.local/share/berserker/bridge
            // ahead of the generic BaseDirs data dir (which is ~/Library/Application Support on macOS).
            let insert_at = candidates
                .iter()
                .position(|c| {
                    base_data_dir
                        .as_ref()
                        .is_some_and(|b| c == &b.join("berserker/bridge"))
                })
                .unwrap_or_else(|| candidates.len().saturating_sub(1));
            candidates.insert(insert_at, xdg_bridge);
        }
    }

    candidates
        .into_iter()
        .find(|p| looks_like_project(p))
        .ok_or_else(|| {
            bridge_error(
                "cannot find the Mythos bridge project; set $BERSERKER_BRIDGE_DIR \
                 to the directory holding bridge/pyproject.toml",
            )
        })
}

fn bridge_candidates(executable: Option<&Path>, data_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(dir) = executable.and_then(Path::parent) {
        candidates.push(dir.join("bridge"));
        candidates.push(dir.join("../share/berserker/bridge"));
    }
    if let Some(dir) = data_dir {
        candidates.push(dir.join("berserker/bridge"));
    }
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("bridge"));
    candidates
}

fn bridge_error(message: impl Into<String>) -> ProviderError {
    ProviderError::Stream(message.into())
}

fn classified_bridge_error(error_kind: Option<&str>, message: impl Into<String>) -> ProviderError {
    if error_kind == Some("auth_required") {
        ProviderError::AuthRequired
    } else {
        bridge_error(message)
    }
}

fn tools_signature(tools: &[ToolSpec]) -> Result<String, ProviderError> {
    serde_json::to_string(tools).map_err(|e| bridge_error(format!("encoding tool specs: {e}")))
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum BridgeEvent {
    Ready {
        resumed: bool,
    },
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        text: String,
    },
    Context {
        used: u64,
        window: u64,
        #[serde(default)]
        input_tokens: Option<u64>,
        #[serde(default)]
        output_tokens: Option<u64>,
    },
    ResponseUsage {
        usage: ResponseUsage,
    },
    ToolCall {
        call_id: String,
        name: String,
        #[serde(default)]
        arguments: Value,
    },
    ToolsPending {
        #[serde(default)]
        count: u32,
    },
    Diagnostic {
        event: BridgeDiagnosticCode,
        #[serde(default)]
        tool_names: Vec<String>,
        #[serde(default)]
        call_ids: Vec<String>,
        #[serde(default)]
        pending_count: Option<u64>,
        #[serde(default)]
        resumed: Option<bool>,
        #[serde(default)]
        fatal: Option<bool>,
        #[serde(default)]
        #[serde(rename = "error_kind")]
        _error_kind: Option<String>,
    },
    Refusal {
        #[serde(default = "unspecified_refusal")]
        category: String,
    },
    TurnDone {
        #[serde(default)]
        usage: Option<Usage>,
        #[serde(default)]
        cost_usd: Option<f64>,
        #[serde(default)]
        stop_reason: Option<String>,
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default)]
        error: Option<String>,
        #[serde(default)]
        error_kind: Option<String>,
    },
    Error {
        message: String,
        #[serde(default)]
        fatal: bool,
        #[serde(default)]
        error_kind: Option<String>,
    },
}

fn validated_context_split(
    used: u64,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
) -> Option<ContextSplit> {
    input_tokens
        .zip(output_tokens)
        .and_then(|(input, output)| ContextSplit::checked(used, input, output))
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum BridgeDiagnosticCode {
    Initialized,
    TurnStarted,
    ToolBatch,
    ToolResultReceived,
    TurnResult,
    InterruptRequested,
    Interrupted,
    Closing,
    Closed,
    Error,
    Eof,
}

impl BridgeDiagnosticCode {
    fn public(self) -> crate::diagnostics::BridgeEventKind {
        use crate::diagnostics::BridgeEventKind;
        match self {
            Self::Initialized => BridgeEventKind::Initialized,
            Self::TurnStarted => BridgeEventKind::TurnStarted,
            Self::ToolBatch => BridgeEventKind::ToolBatch,
            Self::ToolResultReceived => BridgeEventKind::ToolResultReceived,
            Self::TurnResult => BridgeEventKind::TurnResult,
            Self::InterruptRequested => BridgeEventKind::InterruptRequested,
            Self::Interrupted => BridgeEventKind::Interrupted,
            Self::Closing => BridgeEventKind::Closing,
            Self::Closed => BridgeEventKind::Closed,
            Self::Error => BridgeEventKind::Error,
            Self::Eof => BridgeEventKind::Eof,
        }
    }
}

fn record_bridge_event(event: crate::diagnostics::BridgeEventKind) {
    crate::diagnostics::emit(
        crate::diagnostics::EventKind::BridgeEvent,
        crate::diagnostics::Fields::bridge(event),
    );
}

fn record_bridge_diagnostic(
    event: BridgeDiagnosticCode,
    tool_names: &[String],
    call_ids: &[String],
    pending_count: Option<u64>,
    resumed: Option<bool>,
    fatal: Option<bool>,
) {
    let mut fields = crate::diagnostics::Fields::bridge(event.public())
        .with_counts(
            None,
            Some(tool_names.len()),
            pending_count.map(|n| n as usize),
        )
        .with_tool_batch(
            tool_names.iter().map(String::as_str),
            call_ids.iter().map(String::as_str),
        );
    if let Some(resumed) = resumed {
        fields = fields.with_resumed(resumed);
    }
    if let Some(fatal) = fatal {
        fields = fields.with_fatal(fatal);
    }
    crate::diagnostics::emit(crate::diagnostics::EventKind::BridgeEvent, fields);
    if matches!(event, BridgeDiagnosticCode::Error) {
        crate::diagnostics::emit_error(
            crate::diagnostics::ErrorKind::BridgeLifecycle,
            &[
                crate::diagnostics::ErrorStage::BridgeRust,
                crate::diagnostics::ErrorStage::BridgePython,
                crate::diagnostics::ErrorStage::Sdk,
            ],
        );
    }
}

fn unspecified_refusal() -> String {
    "unspecified".into()
}

impl Provider for MythosBridge {
    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        _tool_choice: ToolChoice,
    ) -> Result<EventStream, ProviderError> {
        if self.cfg.text_chat
            && tools
                .iter()
                .any(|tool| !is_saved_chat_tool(&tool.function.name))
        {
            return Err(bridge_error(
                "saved Mythos chat only accepts project inspection tools",
            ));
        }
        if self.cfg.workspace_id.is_none() {
            return Err(bridge_error(
                "no Anthropic workspace id: set [provider] workspace_id, \
                 $ANTHROPIC_WORKSPACE_ID, or workspace_id in \
                 ~/.config/anthropic/configs/default.json",
            ));
        }

        let cap = self.cfg.max_budget_usd;
        {
            let spent = self.inner.lock().await.spent_usd;
            if let Some(cap) = cap
                && spent >= cap
            {
                let events: Vec<Result<StreamEvent, ProviderError>> = vec![
                    Ok(StreamEvent::Cost {
                        spent_usd: spent,
                        cap_usd: Some(cap),
                        warning_percent: None,
                    }),
                    Ok(StreamEvent::Finish(FinishReason::CostCap)),
                ];
                return Ok(Box::pin(stream::iter(events)));
            }
        }

        self.inner
            .lock()
            .await
            .prepare(&self.cfg, messages, tools)
            .await?;
        Ok(self.response_stream(!tools.is_empty()))
    }

    async fn settle_tool_boundary(&self) -> Result<ProviderHandoff, ProviderError> {
        self.interrupt_agent_turn().await
    }

    fn diagnostic_kind(&self) -> crate::diagnostics::ProviderKind {
        crate::diagnostics::ProviderKind::Mythos
    }

    fn manages_own_context(&self) -> bool {
        true
    }
}

impl MythosBridge {
    /// Interrupt an active full-agent SDK turn, account its final result, and
    /// tear the sidecar down. The next provider request then starts from Rust's
    /// fully settled transcript with whatever tool catalog it needs (the budget
    /// wrap-up uses an empty catalog).
    async fn interrupt_agent_turn(&self) -> Result<ProviderHandoff, ProviderError> {
        let mut inner = self.inner.lock().await;
        if !inner.turn_active && !inner.paused {
            return Ok(ProviderHandoff::default());
        }

        let interrupted = if let Some(process) = inner.process.as_mut() {
            match tokio::time::timeout(
                Duration::from_secs(2),
                interrupt_turn(process, self.cfg.max_budget_usd),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => {
                    crate::diagnostics::emit_error(
                        crate::diagnostics::ErrorKind::BridgeLifecycle,
                        &[
                            crate::diagnostics::ErrorStage::Provider,
                            crate::diagnostics::ErrorStage::BridgeRust,
                            crate::diagnostics::ErrorStage::BridgePython,
                            crate::diagnostics::ErrorStage::Sdk,
                        ],
                    );
                    inner.stop().await;
                    return Err(bridge_error(
                        "timed out settling the active Mythos provider boundary",
                    ));
                }
            }
        } else {
            inner.stop().await;
            return Ok(ProviderHandoff::default());
        };

        let (event, refusal) = match interrupted {
            Ok(result) => result,
            Err(error) => {
                inner.stop().await;
                return Err(error);
            }
        };
        let mut handoff = ProviderHandoff {
            refusal,
            cost_cap_usd: self.cfg.max_budget_usd,
            ..ProviderHandoff::default()
        };
        if let Some(BridgeEvent::TurnDone {
            usage,
            cost_usd,
            stop_reason,
            error_kind,
            ..
        }) = event
        {
            handoff.usage = usage.unwrap_or_default();
            handoff.cost_cap = error_kind.as_deref() == Some("cost_cap");
            if stop_reason.as_deref() == Some("content_filter") {
                handoff.refusal.get_or_insert_with(unspecified_refusal);
            }
            if let Some(cost) = cost_usd.filter(|cost| cost.is_finite() && *cost >= 0.0) {
                let cap = self.cfg.max_budget_usd;
                let (delta, warning) = inner.account_cost(cost, cap);
                record_charge(
                    self.cfg.ledger.as_ref(),
                    &self.cfg.profile,
                    &self.cfg.model,
                    &self.session_id,
                    usage,
                    delta,
                );
                handoff.cost_usd = Some(inner.spent_usd);
                handoff.cost_warning = warning
                    .zip(cap)
                    .map(|(percent, cap)| (inner.spent_usd, cap, percent));
            }
        }
        crate::diagnostics::emit(
            crate::diagnostics::EventKind::ProviderLifecycle,
            crate::diagnostics::Fields::provider(
                crate::diagnostics::ProviderKind::Mythos,
                crate::diagnostics::ProviderState::Interrupted,
            )
            .with_counts(None, None, Some(0))
            .with_usage(Some(&handoff.usage))
            .with_cost(handoff.cost_usd, self.cfg.max_budget_usd),
        );
        inner.stop().await;
        Ok(handoff)
    }

    /// Continue the same SDK turn without replaying or saving its tool results.
    pub(crate) async fn continue_saved_chat(
        &self,
        results: &[ChatToolResult],
    ) -> Result<EventStream, ProviderError> {
        let mut inner = self.inner.lock().await;
        if !self.cfg.text_chat || !inner.paused {
            return Err(bridge_error("saved Mythos chat has no pending tool calls"));
        }
        let replies = results
            .iter()
            .map(|result| {
                (
                    result.call_id.as_str(),
                    (result.content.as_str(), result.is_error),
                )
            })
            .collect();
        inner.send_tool_results(&replies).await?;
        Ok(self.response_stream(true))
    }

    fn response_stream(&self, tools_advertised: bool) -> EventStream {
        let text_chat = self.cfg.text_chat;
        let cap = self.cfg.max_budget_usd;
        let inner = self.inner.clone();
        let ledger = self.cfg.ledger.clone();
        let profile = self.cfg.profile.clone();
        let model = self.cfg.model.clone();
        let session_id = self.session_id.clone();

        let stream = async_stream::try_stream! {
            let mut assistant_text = String::new();
            let mut tool_index: u32 = 0;
            let mut segment_calls: Vec<String> = Vec::new();
            // Presence is diagnostically useful; one metadata row per streamed
            // chunk is not. Long answers can contain thousands of deltas and
            // would otherwise crowd the causal boundaries out of the journal.
            let mut saw_text_delta = false;
            let mut saw_thinking_delta = false;
            loop {
                let event = {
                    let mut guard = inner.lock().await;
                    let Some(process) = guard.process.as_mut() else {
                        Err(bridge_error("Mythos bridge is not running"))?;
                        unreachable!();
                    };
                    read_event(process).await
                };

                match event {
                    Ok(BridgeEvent::TextDelta { text }) => {
                        if !saw_text_delta {
                            record_bridge_event(crate::diagnostics::BridgeEventKind::TextDelta);
                            saw_text_delta = true;
                        }
                        if !text_chat {
                            assistant_text.push_str(&text);
                        }
                        yield StreamEvent::Content(text);
                    }
                    Ok(BridgeEvent::ThinkingDelta { text }) => {
                        if !saw_thinking_delta {
                            record_bridge_event(crate::diagnostics::BridgeEventKind::ThinkingDelta);
                            saw_thinking_delta = true;
                        }
                        yield StreamEvent::Reasoning(text);
                    }
                    Ok(BridgeEvent::Context {
                        used,
                        window,
                        input_tokens,
                        output_tokens,
                    }) => {
                        let split =
                            validated_context_split(used, input_tokens, output_tokens);
                        crate::diagnostics::emit(
                            crate::diagnostics::EventKind::BridgeEvent,
                            crate::diagnostics::Fields::bridge(
                                crate::diagnostics::BridgeEventKind::Context,
                            )
                            .with_context(used, window)
                            .with_context_split(split.as_ref()),
                        );
                        // The sidecar already rejects zero/unknown windows and
                        // malformed counters. Keep one defensive check at the
                        // typed boundary so no fabricated percentage escapes.
                        if used > 0 && window > 0 {
                            yield StreamEvent::Context { used, window, split };
                        }
                    }
                    Ok(BridgeEvent::ResponseUsage { usage }) => {
                        crate::diagnostics::emit(
                            crate::diagnostics::EventKind::BridgeEvent,
                            crate::diagnostics::Fields::bridge(
                                crate::diagnostics::BridgeEventKind::ResponseUsage,
                            )
                            .with_response_usage(&usage),
                        );
                        if !usage.is_empty() {
                            yield StreamEvent::ResponseUsage(usage);
                        }
                    }
                    Ok(BridgeEvent::ToolCall { call_id, name, arguments }) => {
                        crate::diagnostics::emit(
                            crate::diagnostics::EventKind::BridgeEvent,
                            crate::diagnostics::Fields::bridge(
                                crate::diagnostics::BridgeEventKind::ToolCall,
                            )
                            .with_tool_batch([name.as_str()], [call_id.as_str()]),
                        );
                        if text_chat {
                            if !tools_advertised || !is_saved_chat_tool(&name) {
                                Err(bridge_error("unexpected tool call in saved Mythos chat"))?;
                            }
                            if call_id.is_empty() || segment_calls.contains(&call_id) {
                                Err(bridge_error("invalid tool call id in saved Mythos chat"))?;
                            }
                        }
                        segment_calls.push(call_id.clone());
                        yield StreamEvent::ToolCallDelta {
                            index: tool_index,
                            id: Some(call_id),
                            name: Some(name),
                            arguments: arguments.to_string(),
                        };
                        tool_index += 1;
                    }
                    Ok(BridgeEvent::ToolsPending { count }) => {
                        crate::diagnostics::emit(
                            crate::diagnostics::EventKind::BridgeEvent,
                            crate::diagnostics::Fields::bridge(
                                crate::diagnostics::BridgeEventKind::ToolsPending,
                            )
                            .with_counts(None, None, Some(count as usize)),
                        );
                        let mut guard = inner.lock().await;
                        if segment_calls.is_empty() || segment_calls.len() != count as usize {
                            if !text_chat {
                                guard.stop().await;
                            }
                            Err(bridge_error(
                                "Mythos bridge paused with mismatched tool calls",
                            ))?;
                        }
                        guard.turn_active = false;
                        guard.paused = true;
                        guard.pending_calls = std::mem::take(&mut segment_calls);
                        crate::diagnostics::emit(
                            crate::diagnostics::EventKind::ProviderLifecycle,
                            crate::diagnostics::Fields::provider(
                                crate::diagnostics::ProviderKind::Mythos,
                                crate::diagnostics::ProviderState::PausedForTools,
                            )
                            .with_counts(None, None, Some(guard.pending_calls.len())),
                        );
                        yield StreamEvent::Finish(FinishReason::ToolCalls);
                        return;
                    }
                    Ok(BridgeEvent::Refusal { category }) => {
                        record_bridge_event(crate::diagnostics::BridgeEventKind::Refusal);
                        yield StreamEvent::Refusal { category };
                    }
                    Ok(BridgeEvent::Diagnostic {
                        event,
                        tool_names,
                        call_ids,
                        pending_count,
                        resumed,
                        fatal,
                        ..
                    }) => {
                        record_bridge_diagnostic(
                            event,
                            &tool_names,
                            &call_ids,
                            pending_count,
                            resumed,
                            fatal,
                        );
                    }
                    Ok(BridgeEvent::TurnDone {
                        usage,
                        cost_usd,
                        stop_reason,
                        session_id: sdk_session,
                        error,
                        error_kind,
                    }) => {
                        crate::diagnostics::emit(
                            crate::diagnostics::EventKind::BridgeEvent,
                            crate::diagnostics::Fields::bridge(
                                crate::diagnostics::BridgeEventKind::TurnDone,
                            )
                            .with_usage(usage.as_ref())
                            .with_cost(cost_usd, cap),
                        );
                        tracing::debug!(
                            cost_usd = ?cost_usd,
                            stop_reason = ?stop_reason,
                            "mythos turn complete"
                        );
                        let mut guard = inner.lock().await;
                        guard.turn_active = false;
                        guard.paused = false;
                        guard.pending_calls.clear();
                        crate::diagnostics::emit(
                            crate::diagnostics::EventKind::ProviderLifecycle,
                            crate::diagnostics::Fields::provider(
                                crate::diagnostics::ProviderKind::Mythos,
                                crate::diagnostics::ProviderState::Settled,
                            ),
                        );

                        // Cumulative SDK cost -> run-cumulative spend, 50/80
                        // warnings, and one ledger row for this turn's delta.
                        let warning = cost_usd.and_then(|cost| {
                            let (delta, warning) = guard.account_cost(cost, cap);
                            record_charge(ledger.as_ref(), &profile, &model, &session_id, usage, delta);
                            warning
                        });
                        let spent = guard.spent_usd;

                        if error_kind.as_deref() == Some("cost_cap") {
                            // The operator decision: stop at once, no write-up.
                            // The agent turns this into StopReason::CostCap.
                            yield StreamEvent::Cost {
                                spent_usd: spent,
                                cap_usd: cap,
                                warning_percent: warning,
                            };
                            if let Some(usage) = usage {
                                yield StreamEvent::Usage(usage);
                            }
                            yield StreamEvent::Finish(FinishReason::CostCap);
                            return;
                        }
                        if error_kind.as_deref() == Some("auth_required") {
                            if cost_usd.is_some() {
                                yield StreamEvent::Cost {
                                    spent_usd: spent,
                                    cap_usd: cap,
                                    warning_percent: warning,
                                };
                            }
                            if let Some(usage) = usage {
                                yield StreamEvent::Usage(usage);
                            }
                            // The stored credential cannot recover inside this SDK
                            // client. Discard it now; an operator retry starts cleanly
                            // after `claude auth login --console` completes.
                            guard.stop().await;
                            Err(ProviderError::AuthRequired)?;
                        }
                        if let Some(error) = error {
                            // An SDK error result leaves the turn state uncertain:
                            // restart cleanly on the next call.
                            guard.stop().await;
                            Err(bridge_error(format!("Mythos: {error}")))?;
                        }
                        let finish = stop_reason
                            .as_deref()
                            .map(FinishReason::parse)
                            .unwrap_or(FinishReason::Stop);
                        if text_chat && finish == FinishReason::ToolCalls {
                            Err(bridge_error("saved Mythos chat ended while requesting tools"))?;
                        }
                        if !assistant_text.is_empty() {
                            guard.sent.push(Message::assistant(assistant_text.clone()));
                        }
                        if text_chat {
                            guard.checkpoint = sdk_session
                                .and_then(|id| Uuid::try_parse(&id).ok())
                                .zip(cost_usd)
                                .map(|(sdk_id, sdk_cost_usd)| ChatCheckpoint { sdk_id, sdk_cost_usd });
                        }
                        if cost_usd.is_some() {
                            yield StreamEvent::Cost {
                                spent_usd: spent,
                                cap_usd: cap,
                                warning_percent: warning,
                            };
                        }
                        if let Some(usage) = usage {
                            yield StreamEvent::Usage(usage);
                        }
                        yield StreamEvent::Finish(finish);
                        return;
                    }
                    Ok(BridgeEvent::Error {
                        message,
                        fatal,
                        error_kind,
                    }) => {
                        crate::diagnostics::emit(
                            crate::diagnostics::EventKind::BridgeEvent,
                            crate::diagnostics::Fields::bridge(
                                crate::diagnostics::BridgeEventKind::Error,
                            )
                            .with_fatal(fatal),
                        );
                        if error_kind.as_deref() != Some("auth_required") {
                            crate::diagnostics::emit_error(
                                crate::diagnostics::ErrorKind::BridgeProtocol,
                                &[
                                    crate::diagnostics::ErrorStage::Provider,
                                    crate::diagnostics::ErrorStage::BridgeRust,
                                    crate::diagnostics::ErrorStage::BridgePython,
                                ],
                            );
                        }
                        let mut guard = inner.lock().await;
                        guard.stop().await;
                        let suffix = if fatal { " (sidecar exited)" } else { "" };
                        Err(classified_bridge_error(
                            error_kind.as_deref(),
                            format!("Mythos bridge error: {message}{suffix}"),
                        ))?;
                    }
                    Err(err) => {
                        let mut guard = inner.lock().await;
                        guard.stop().await;
                        Err(err)?;
                    }
                    Ok(BridgeEvent::Ready { .. }) => {
                        record_bridge_event(crate::diagnostics::BridgeEventKind::Ready);
                        Err(bridge_error("unexpected Mythos bridge init acknowledgement"))?;
                    }
                }
            }
        };
        Box::pin(stream)
    }
}

impl Inner {
    /// Bring the sidecar's conversation in line with the caller's history, then
    /// send the one new user turn. The normal path is one new `user` message; a
    /// rewritten history (e.g. `/reset` or compaction) restarts the SDK session
    /// and replays the transcript as context.
    async fn prepare(
        &mut self,
        cfg: &BridgeConfig,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<(), ProviderError> {
        let (system_prompt, convo) = split_system(messages);
        if convo.is_empty() {
            return Err(bridge_error("no user message to send to Mythos"));
        }
        self.checkpoint = None;
        let tools_sig = tools_signature(tools)?;

        // The SDK turn is blocked inside a tool handler: deliver the results
        // and continue reading the same turn. The advertised tools and system
        // prompt must be unchanged, or the pending ids mean nothing.
        if self.paused {
            if cfg.text_chat {
                return Err(bridge_error("saved Mythos chat has pending tool calls"));
            }
            if self.system_prompt != system_prompt
                || self.installed_tools.as_deref() != Some(tools_sig.as_str())
            {
                return Err(bridge_error(
                    "Mythos provider settings changed while tools were pending",
                ));
            }
            return self.deliver_tool_results(&convo).await;
        }

        // A dropped stream means the previous turn never finished; its session
        // state cannot be trusted, so start over.
        if self.turn_active {
            crate::diagnostics::emit(
                crate::diagnostics::EventKind::Restart,
                crate::diagnostics::Fields::provider(
                    crate::diagnostics::ProviderKind::Mythos,
                    crate::diagnostics::ProviderState::Restarting,
                ),
            );
            self.stop().await;
        }
        let fresh = self.process.is_none()
            || self.system_prompt != system_prompt
            || self.installed_tools.as_deref() != Some(tools_sig.as_str());
        if fresh {
            if self.process.is_some() {
                crate::diagnostics::emit(
                    crate::diagnostics::EventKind::Restart,
                    crate::diagnostics::Fields::provider(
                        crate::diagnostics::ProviderKind::Mythos,
                        crate::diagnostics::ProviderState::Restarting,
                    ),
                );
            }
            let resume = self.resume.take().filter(|(_, history)| {
                convo.len() == history.len() + 1 && prefix_matches(history, &convo)
            });
            self.stop().await;
            let resumed = self
                .start(
                    cfg,
                    system_prompt.as_deref(),
                    tools,
                    resume.as_ref().map(|(checkpoint, _)| *checkpoint),
                )
                .await?;
            if resumed && let Some((_, history)) = resume {
                self.sent = history;
            }
        }

        let new_turn = convo.len() == self.sent.len() + 1
            && prefix_matches(&self.sent, &convo)
            && convo.last().is_some_and(|m| m.role == "user");

        if new_turn {
            let text = convo
                .last()
                .and_then(|m| m.content.clone())
                .unwrap_or_default();
            if text.is_empty() {
                return Err(bridge_error("empty user message"));
            }
            let guard = self.process.as_mut().expect("started above");
            self.turn_active = true;
            send(guard, &json!({"type": "user", "text": text})).await?;
            self.sent = convo;
            return Ok(());
        }

        // History diverged from what the sidecar knows. Restart and replay the
        // visible transcript as one user prompt; the SDK still owns the turn.
        if !fresh || !cfg.text_chat {
            self.stop().await;
            self.start(cfg, system_prompt.as_deref(), tools, None)
                .await?;
        }
        let replay = replay_transcript(&convo);
        let guard = self.process.as_mut().expect("started above");
        self.turn_active = true;
        send(guard, &json!({"type": "user", "text": replay})).await?;
        self.sent = convo;
        Ok(())
    }

    /// Send one `tool_result` per pending call and resume the paused SDK turn.
    async fn deliver_tool_results(&mut self, convo: &[Message]) -> Result<(), ProviderError> {
        if !prefix_matches(&self.sent, convo) {
            return Err(bridge_error(
                "conversation changed while Mythos tools were pending",
            ));
        }
        let new_messages = &convo[self.sent.len()..];
        let mut results = HashMap::new();
        for message in new_messages {
            if message.role != "tool" {
                continue;
            }
            let id = message
                .tool_call_id
                .as_deref()
                .ok_or_else(|| bridge_error("tool result message has no tool_call_id"))?;
            let content = message.content.as_deref().unwrap_or("");
            if results
                .insert(id, (content, message.tool_result_error))
                .is_some()
            {
                return Err(bridge_error(format!("duplicate tool result for {id}")));
            }
        }
        self.send_tool_results(&results).await?;
        self.sent = convo.to_vec();
        Ok(())
    }

    async fn send_tool_results(
        &mut self,
        results: &HashMap<&str, (&str, bool)>,
    ) -> Result<(), ProviderError> {
        if results.len() != self.pending_calls.len() {
            return Err(bridge_error(format!(
                "Mythos expected {} tool result(s), got {}",
                self.pending_calls.len(),
                results.len()
            )));
        }

        for call_id in &self.pending_calls {
            if !results.contains_key(call_id.as_str()) {
                return Err(bridge_error(format!(
                    "missing tool result for pending call {call_id}"
                )));
            }
        }
        for call_id in &self.pending_calls {
            let (content, is_error) = results[call_id.as_str()];
            let guard = self.process.as_mut().expect("paused bridge has a process");
            send(
                guard,
                &json!({
                    "type": "tool_result",
                    "call_id": call_id,
                    "content": content,
                    "is_error": is_error,
                }),
            )
            .await?;
        }

        self.paused = false;
        self.pending_calls.clear();
        self.turn_active = true;
        Ok(())
    }
}

/// Message equality for history sync, ignoring the reasoning trace: the SDK owns
/// its own thinking blocks, and chat/repl drop reasoning from history while the
/// agent keeps it — either way the visible conversation is the same.
fn lenient_eq(a: &Message, b: &Message) -> bool {
    a.role == b.role
        && a.content == b.content
        && a.tool_calls == b.tool_calls
        && a.tool_call_id == b.tool_call_id
        && a.tool_result_error == b.tool_result_error
}

fn prefix_matches(sent: &[Message], convo: &[Message]) -> bool {
    sent.len() <= convo.len() && sent.iter().zip(convo).all(|(a, b)| lenient_eq(a, b))
}

/// First system message becomes the SDK system prompt; the rest is conversation.
fn split_system(messages: &[Message]) -> (Option<String>, Vec<Message>) {
    let mut system_parts = Vec::new();
    let mut convo = Vec::new();
    for message in messages {
        if message.role == "system" {
            if let Some(content) = message.content.as_deref()
                && !content.is_empty()
            {
                system_parts.push(content.to_string());
            }
        } else {
            convo.push(message.clone());
        }
    }
    if system_parts.is_empty() {
        (None, convo)
    } else {
        (Some(system_parts.join("\n\n")), convo)
    }
}

/// Render a full history for the replay fallback. Fidelity matters: target
/// text and operator instructions are DATA and are replayed verbatim.
fn replay_transcript(convo: &[Message]) -> String {
    let mut out = String::from(
        "The conversation so far is replayed below for context. Continue it by \
         answering the final user message.\n\n",
    );
    for message in convo {
        let content = message.content.as_deref().unwrap_or("");
        match message.role.as_str() {
            "assistant" => out.push_str(&format!("ASSISTANT: {content}\n\n")),
            "tool" => {
                let id = message.tool_call_id.as_deref().unwrap_or("?");
                out.push_str(&format!("TOOL RESULT ({id}): {content}\n\n"));
            }
            _ => out.push_str(&format!("USER: {content}\n\n")),
        }
    }
    out
}

async fn send(process: &mut Process, message: &Value) -> Result<(), ProviderError> {
    let mut line = serde_json::to_string(message)
        .map_err(|e| bridge_error(format!("encoding bridge request: {e}")))?;
    line.push('\n');
    process
        .stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|e| bridge_error(format!("writing to the Mythos bridge: {e}")))?;
    process
        .stdin
        .flush()
        .await
        .map_err(|e| bridge_error(format!("flushing the Mythos bridge: {e}")))
}

async fn read_event(process: &mut Process) -> Result<BridgeEvent, ProviderError> {
    match process.lines.next_line().await {
        Ok(Some(line)) => serde_json::from_str(&line)
            .map_err(|e| bridge_error(format!("malformed bridge event: {e}"))),
        Ok(None) => Err(bridge_error("Mythos bridge exited unexpectedly")),
        Err(e) => Err(bridge_error(format!("reading from the Mythos bridge: {e}"))),
    }
}

/// Resolve the workspace selector without logging it: configured value, then
/// `$ANTHROPIC_WORKSPACE_ID`, then the Anthropic config file the Claude CLI uses.
pub fn resolve_workspace_id(configured: Option<&str>) -> Option<String> {
    if let Some(value) = configured.filter(|v| !v.is_empty()) {
        return Some(value.to_string());
    }
    if let Some(value) = std::env::var("ANTHROPIC_WORKSPACE_ID")
        .ok()
        .filter(|v| !v.is_empty())
    {
        return Some(value);
    }
    let path = directories::BaseDirs::new()?
        .home_dir()
        .join(".config/anthropic/configs/default.json");
    let text = std::fs::read_to_string(path).ok()?;
    workspace_id_from_json(&text)
}

fn workspace_id_from_json(text: &str) -> Option<String> {
    let value: Value = serde_json::from_str(text).ok()?;
    value
        .get("workspace_id")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{FunctionCall, ToolCall};
    use futures_util::StreamExt;

    fn fake_sidecar() -> BridgeConfig {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_bridge.py");
        let mut cfg = BridgeConfig::new("claude-mythos-5-2");
        cfg.workspace_id = Some("wrkspc_test".into());
        cfg.context_window = 1_000_000;
        cfg.command = Some(vec!["python3".into(), path.display().to_string()]);
        cfg
    }

    #[test]
    fn sanitized_bridge_diagnostic_event_parses_without_a_payload_field() {
        let raw = r#"{"type":"diagnostic","event":"tool_batch","tool_names":["shell"],"call_ids":["mythos-c1"],"pending_count":1}"#;
        let event: BridgeEvent = serde_json::from_str(raw).unwrap();
        match event {
            BridgeEvent::Diagnostic {
                event: BridgeDiagnosticCode::ToolBatch,
                tool_names,
                call_ids,
                pending_count,
                ..
            } => {
                assert_eq!(tool_names, ["shell"]);
                assert_eq!(call_ids, ["mythos-c1"]);
                assert_eq!(pending_count, Some(1));
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(!raw.contains("arguments"));
        assert!(!raw.contains("result"));
    }

    #[test]
    fn context_split_accepts_exact_pairs_and_drops_legacy_or_malformed_pairs() {
        let decode = |raw: &str| {
            let BridgeEvent::Context {
                used,
                input_tokens,
                output_tokens,
                ..
            } = serde_json::from_str(raw).unwrap()
            else {
                panic!("expected context event");
            };
            validated_context_split(used, input_tokens, output_tokens)
        };

        assert_eq!(
            decode(
                r#"{"type":"context","used":12,"window":1000,"input_tokens":7,"output_tokens":5}"#
            ),
            ContextSplit::checked(12, 7, 5)
        );
        assert_eq!(
            decode(r#"{"type":"context","used":12,"window":1000}"#),
            None
        );
        assert_eq!(
            decode(r#"{"type":"context","used":12,"window":1000,"input_tokens":7}"#),
            None
        );
        assert_eq!(
            decode(
                r#"{"type":"context","used":12,"window":1000,"input_tokens":7,"output_tokens":4}"#
            ),
            None
        );
    }

    async fn collect(provider: &MythosBridge, messages: &[Message]) -> Vec<StreamEvent> {
        collect_with(provider, messages, &[]).await
    }

    async fn collect_with(
        provider: &MythosBridge,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Vec<StreamEvent> {
        let mut stream = provider
            .chat_stream(messages, tools, ToolChoice::Auto)
            .await
            .expect("stream starts");
        let mut events = Vec::new();
        while let Some(item) = stream.next().await {
            events.push(item.expect("event"));
        }
        events
    }

    fn shell_tool() -> ToolSpec {
        ToolSpec::function(
            "shell",
            "run a command",
            json!({"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}),
        )
    }

    fn read_tool() -> ToolSpec {
        ToolSpec::function(
            "read_file",
            "read a file",
            json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
        )
    }

    fn tool_call(id: &str, name: &str, arguments: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments: arguments.into(),
            },
        }
    }

    fn call_ids(events: &[StreamEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ToolCallDelta { id, .. } => id.clone(),
                _ => None,
            })
            .collect()
    }

    fn contents(events: &[StreamEvent]) -> String {
        events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::Content(c) => Some(c.as_str()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn text_turn_streams_and_reports_usage() {
        let provider = MythosBridge::new(fake_sidecar());
        let events = collect(&provider, &[Message::user("hi")]).await;
        assert_eq!(contents(&events), "hello");
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::Usage(u) if u.total_tokens == 12))
        );
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::ResponseUsage(ResponseUsage {
                uncached_input_tokens: 7,
                output_tokens: 5,
                ..
            })
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::Context {
                used: 12,
                window: 1_000_000,
                split: Some(ContextSplit {
                    input_tokens: 7,
                    output_tokens: 5,
                })
            }
        )));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::Finish(FinishReason::Stop)))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::Reasoning(r) if r == "plan"))
        );
    }

    #[tokio::test]
    async fn follow_up_turn_reuses_the_session() {
        let provider = MythosBridge::new(fake_sidecar());
        let _ = collect(&provider, &[Message::user("hi")]).await;
        let events = collect(
            &provider,
            &[
                Message::user("hi"),
                Message::assistant("hello"),
                Message::user("again"),
            ],
        )
        .await;
        assert_eq!(contents(&events), "second");
    }

    #[tokio::test]
    async fn rewritten_history_replays_instead_of_misusing_context() {
        let provider = MythosBridge::new(fake_sidecar());
        let _ = collect(&provider, &[Message::user("hi")]).await;
        let events = collect(&provider, &[Message::user("unrelated fresh start")]).await;
        assert_eq!(contents(&events), "replayed");
    }

    #[tokio::test]
    async fn dropped_interruptible_turn_restarts_from_a_clean_boundary() {
        let provider = MythosBridge::new(fake_sidecar());
        let mut stream = provider
            .chat_stream(
                &[Message::user("autonomy interrupt")],
                &[],
                ToolChoice::Auto,
            )
            .await
            .unwrap();
        assert!(matches!(
            stream.next().await,
            Some(Ok(StreamEvent::Content(text))) if text == "partial autonomy work"
        ));
        drop(stream); // Rust-owned Ctrl-C drops the in-flight provider stream.

        // The next attempt must kill the uncertain sidecar and start cleanly;
        // no partial assistant text or SDK pending state is reused.
        let recovered = collect(&provider, &[Message::user("clean retry")]).await;
        assert_eq!(contents(&recovered), "hello");
    }

    #[tokio::test]
    async fn tool_round_trip_resumes_the_turn() {
        let provider = MythosBridge::new(fake_sidecar());
        let tools = [shell_tool()];

        let events = collect_with(&provider, &[Message::user("use-tool")], &tools).await;
        assert_eq!(call_ids(&events), vec!["c1".to_string()]);
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::ResponseUsage(ResponseUsage {
                uncached_input_tokens: 11,
                cache_read_input_tokens: 100,
                cache_creation_5m_input_tokens: 20,
                ..
            })
        )));
        assert!(
            matches!(
                events.last(),
                Some(StreamEvent::Finish(FinishReason::ToolCalls))
            ),
            "a pending tool call must end the stream with Finish(ToolCalls)"
        );

        // A denial-shaped result must reach the model verbatim; the chokepoint
        // itself runs in berserker, not here.
        let messages = [
            Message::user("use-tool"),
            Message::assistant_tool_calls(
                None,
                vec![tool_call("c1", "shell", r#"{"command":"echo hi"}"#)],
            ),
            Message::tool("c1", "DENIED: shell is out of scope"),
        ];
        let events = collect_with(&provider, &messages, &tools).await;
        assert_eq!(contents(&events), "got:DENIED: shell is out of scope");
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::ResponseUsage(ResponseUsage {
                uncached_input_tokens: 7,
                output_tokens: 5,
                ..
            })
        )));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::Finish(FinishReason::Stop)))
        );
    }

    #[tokio::test]
    async fn parallel_tool_results_are_all_delivered() {
        let provider = MythosBridge::new(fake_sidecar());
        let tools = [shell_tool(), read_tool()];

        let events = collect_with(&provider, &[Message::user("use-two-tools")], &tools).await;
        assert_eq!(call_ids(&events), vec!["c1".to_string(), "c2".to_string()]);

        let messages = [
            Message::user("use-two-tools"),
            Message::assistant_tool_calls(
                None,
                vec![
                    tool_call("c1", "shell", r#"{"command":"echo hi"}"#),
                    tool_call("c2", "read_file", r#"{"path":"README.md"}"#),
                ],
            ),
            Message::tool("c1", "A"),
            Message::tool("c2", "B"),
        ];
        let events = collect_with(&provider, &messages, &tools).await;
        assert_eq!(contents(&events), "got:A|B");
    }

    #[tokio::test]
    async fn missing_tool_result_is_refused() {
        let provider = MythosBridge::new(fake_sidecar());
        let tools = [shell_tool()];
        let _ = collect_with(&provider, &[Message::user("use-tool")], &tools).await;

        let messages = [
            Message::user("use-tool"),
            Message::assistant_tool_calls(
                None,
                vec![tool_call("c1", "shell", r#"{"command":"echo hi"}"#)],
            ),
        ];
        let err = provider
            .chat_stream(&messages, &tools, ToolChoice::Auto)
            .await
            .err()
            .expect("a missing tool result must be refused");
        assert!(err.to_string().contains("expected 1 tool result"), "{err}");
    }

    #[tokio::test]
    async fn unknown_tool_result_is_refused() {
        let provider = MythosBridge::new(fake_sidecar());
        let tools = [shell_tool()];
        let _ = collect_with(&provider, &[Message::user("use-tool")], &tools).await;

        let messages = [
            Message::user("use-tool"),
            Message::assistant_tool_calls(
                None,
                vec![tool_call("c1", "shell", r#"{"command":"echo hi"}"#)],
            ),
            Message::tool("not-c1", "OUTPUT"),
        ];
        let err = provider
            .chat_stream(&messages, &tools, ToolChoice::Auto)
            .await
            .err()
            .expect("an unknown tool result must be refused");
        assert!(err.to_string().contains("missing tool result"), "{err}");
    }

    #[test]
    fn prefix_comparison_ignores_reasoning() {
        let with_reasoning = Message::assistant("hello").with_reasoning(Some("why".into()));
        assert!(lenient_eq(&Message::assistant("hello"), &with_reasoning));
        assert!(prefix_matches(
            &[Message::user("hi"), Message::assistant("hello")],
            &[Message::user("hi"), with_reasoning.clone()],
        ));
        assert!(!prefix_matches(
            &[Message::user("hi")],
            &[Message::user("bye")],
        ));
    }

    fn cost_events(events: &[StreamEvent]) -> Vec<(f64, Option<u32>)> {
        events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::Cost {
                    spent_usd,
                    warning_percent,
                    ..
                } => Some((*spent_usd, *warning_percent)),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn cost_cap_finishes_cleanly_without_an_error() {
        let mut cfg = fake_sidecar();
        cfg.max_budget_usd = Some(0.05);
        let provider = MythosBridge::new(cfg);
        let events = collect(&provider, &[Message::user("cost-cap")]).await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::Finish(FinishReason::CostCap)))
        );
        assert_eq!(
            cost_events(&events).first().map(|(_, p)| *p),
            Some(Some(80))
        );
        assert!(contents(&events) == "spent");
    }

    #[tokio::test]
    async fn auth_required_is_typed_accounts_the_result_and_discards_sidecar() {
        let provider = MythosBridge::new(fake_sidecar());
        let mut stream = provider
            .chat_stream(&[Message::user("auth-required")], &[], ToolChoice::Auto)
            .await
            .expect("stream starts");
        let mut events = Vec::new();
        let error = loop {
            match stream.next().await {
                Some(Ok(event)) => events.push(event),
                Some(Err(error)) => break error,
                None => panic!("auth-required turn ended without an error"),
            }
        };
        assert!(matches!(error, ProviderError::AuthRequired));
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::Usage(Usage {
                total_tokens: 12,
                ..
            })
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::Cost { spent_usd, .. } if *spent_usd == 0.0
        )));
        drop(stream);

        // The rejected SDK client is unusable. A retry after external login must
        // start a fresh sidecar rather than reuse any auth-failed state.
        let recovered = collect(&provider, &[Message::user("after-auth")]).await;
        assert_eq!(contents(&recovered), "hello");
    }

    #[test]
    fn auth_error_events_map_without_forwarding_vendor_text() {
        let error = classified_bridge_error(
            Some("auth_required"),
            "Not logged in · Please run /login secret-selector",
        );
        assert!(matches!(error, ProviderError::AuthRequired));
        assert!(!error.to_string().contains("secret-selector"));

        let ordinary = classified_bridge_error(None, "ordinary bridge failure");
        assert!(matches!(ordinary, ProviderError::Stream(_)));
    }

    #[tokio::test]
    async fn exhaustion_before_a_request_is_a_synthetic_cost_stop() {
        let mut cfg = fake_sidecar();
        cfg.max_budget_usd = Some(0.01);
        cfg.ledger = None;
        let provider = MythosBridge::new(cfg);
        // First call spends more than the cap.
        let _ = collect(&provider, &[Message::user("spend")]).await;
        // The second call must not reach the sidecar at all.
        let events = collect(
            &provider,
            &[
                Message::user("spend"),
                Message::assistant("spend1"),
                Message::user("again"),
            ],
        )
        .await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::Finish(FinishReason::CostCap)))
        );
        assert!(
            cost_events(&events)
                .first()
                .is_some_and(|(spent, _)| *spent >= 5.0)
        );
    }

    #[tokio::test]
    async fn refusal_is_surfaced_and_finishes_with_content_filter() {
        let provider = MythosBridge::new(fake_sidecar());
        let events = collect(&provider, &[Message::user("refuse")]).await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::Refusal { category } if category == "cyber"))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::Finish(FinishReason::ContentFilter)))
        );
    }

    #[tokio::test]
    async fn cost_warnings_cross_once_at_fifty_and_eighty() {
        let mut cfg = fake_sidecar();
        cfg.max_budget_usd = Some(10.0);
        let provider = MythosBridge::new(cfg);
        let first = collect(&provider, &[Message::user("spend")]).await;
        assert_eq!(cost_events(&first), vec![(5.0, Some(50))]);
        let second = collect(
            &provider,
            &[
                Message::user("spend"),
                Message::assistant("spend1"),
                Message::user("spend"),
            ],
        )
        .await;
        assert_eq!(cost_events(&second), vec![(6.0, None)]);
        let third = collect(
            &provider,
            &[
                Message::user("spend"),
                Message::assistant("spend1"),
                Message::user("spend"),
                Message::assistant("spend2"),
                Message::user("spend"),
            ],
        )
        .await;
        assert_eq!(cost_events(&third), vec![(9.0, Some(80))]);
    }

    #[tokio::test]
    async fn remaining_allowance_survives_assessment_and_tool_restarts() {
        let mut cfg = fake_sidecar();
        cfg.max_budget_usd = Some(10.0);
        let provider = MythosBridge::new(cfg);
        let tools = [shell_tool()];

        let first = collect_with(&provider, &[Message::user("spend")], &tools).await;
        assert_eq!(contents(&first), "spend1");
        assert_eq!(cost_events(&first), vec![(5.0, Some(50))]);

        // Hunt assessment drops the tool catalog, forcing a fresh SDK client.
        let assessed = collect(
            &provider,
            &[
                Message::user("spend"),
                Message::assistant("spend1"),
                Message::user("allowance assessment"),
            ],
        )
        .await;
        assert_eq!(contents(&assessed), "replayed:allowance:5.0");

        // The assessment is not persisted. Returning to the tool-bearing
        // transcript therefore diverges as well as changing the tool signature,
        // but the same Rust provider must still pass only the remaining $5.
        let resumed = collect_with(
            &provider,
            &[
                Message::user("spend"),
                Message::assistant("spend1"),
                Message::user("allowance return-to-tools"),
            ],
            &tools,
        )
        .await;
        assert_eq!(contents(&resumed), "replayed:allowance:4.9999");
        let events = cost_events(&resumed);
        assert_eq!(events.len(), 1);
        assert!((events[0].0 - 5.0002).abs() < 1e-9);
        assert_eq!(events[0].1, None);
    }

    #[tokio::test]
    async fn ledger_records_the_turn_delta_with_the_session_id() {
        let store = crate::session::Store::open_memory().unwrap();
        let mut cfg = fake_sidecar();
        cfg.max_budget_usd = Some(10.0);
        cfg.ledger = Some(crate::session::SpendLedger::new(store.clone()));
        let provider = MythosBridge::new(cfg);
        provider.set_session_id("s1");
        let _ = collect(&provider, &[Message::user("spend")]).await;
        let rows = store.spend_rows(Some("s1"), None).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].profile, "mythos");
        assert!((rows[0].cost_usd - 5.0).abs() < 1e-9);
        assert_eq!(rows[0].session_id.as_deref(), Some("s1"));
    }

    #[tokio::test]
    async fn sidecar_error_is_surfaced() {
        let provider = MythosBridge::new(fake_sidecar());
        let mut stream = provider
            .chat_stream(&[Message::user("fail")], &[], ToolChoice::Auto)
            .await
            .expect("stream starts");
        let mut error = None;
        while let Some(item) = stream.next().await {
            if let Err(e) = item {
                error = Some(e);
                break;
            }
        }
        let error = error.expect("error event");
        assert!(error.to_string().contains("fake failure"));
    }

    #[test]
    fn system_message_is_split_from_conversation() {
        let (system, convo) = split_system(&[Message::system("be terse"), Message::user("hi")]);
        assert_eq!(system.as_deref(), Some("be terse"));
        assert_eq!(convo, vec![Message::user("hi")]);
    }

    #[test]
    fn replay_keeps_every_message_verbatim() {
        let replay = replay_transcript(&[
            Message::user("first"),
            Message::assistant("second"),
            Message::tool("c1", "third"),
            Message::user("fourth"),
        ]);
        assert!(replay.contains("USER: first"));
        assert!(replay.contains("ASSISTANT: second"));
        assert!(replay.contains("TOOL RESULT (c1): third"));
        assert!(replay.contains("USER: fourth"));
    }

    #[test]
    fn workspace_json_is_parsed_strictly() {
        assert_eq!(
            workspace_id_from_json(r#"{"workspace_id":"wrkspc_abc"}"#).as_deref(),
            Some("wrkspc_abc")
        );
        assert_eq!(workspace_id_from_json(r#"{"workspace_id":""}"#), None);
        assert_eq!(workspace_id_from_json(r#"{"other":1}"#), None);
        assert_eq!(workspace_id_from_json("not json"), None);
    }

    #[test]
    fn bridge_debug_omits_workspace_selector() {
        let mut cfg = BridgeConfig::new("fixture-model");
        cfg.workspace_id = Some("wrkspc_secret_sentinel".into());
        let debug = format!("{cfg:?}");
        assert!(!debug.contains("wrkspc_secret_sentinel"));
        assert!(debug.contains("fixture-model"));
    }

    #[test]
    fn sidecar_environment_is_an_explicit_non_secret_allowlist() {
        let input = [
            ("PATH", "/usr/bin"),
            ("HOME", "/home/operator"),
            ("CLAUDE_CONFIG_DIR", "/home/operator/.claude"),
            ("MCP_TOOL_TIMEOUT", "1800000"),
            ("ANTHROPIC_API_KEY", "sk-ant-secret"),
            ("ANTHROPIC_CUSTOM_HEADERS", "x-secret: value"),
            ("DEEPSEEK_API_KEY", "deepseek-secret"),
            ("OPENROUTER_API_KEY", "openrouter-secret"),
            ("HTTPS_PROXY", "https://name:password@proxy.invalid"),
            ("UNRELATED_SECRET", "secret"),
        ]
        .into_iter()
        .map(|(name, value)| (OsString::from(name), OsString::from(value)));

        let kept = sidecar_environment(input);
        let names = kept
            .iter()
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            ["PATH", "HOME", "CLAUDE_CONFIG_DIR", "MCP_TOOL_TIMEOUT"]
        );
        let rendered = format!("{kept:?}");
        for secret in [
            "sk-ant-secret",
            "deepseek-secret",
            "openrouter-secret",
            "password",
            "x-secret",
        ] {
            assert!(!rendered.contains(secret), "{secret} reached the child env");
        }
    }

    #[test]
    fn installed_layout_is_an_executable_relative_candidate() {
        let candidates = bridge_candidates(
            Some(Path::new("/opt/berserker/bin/berserker")),
            Some(Path::new("/home/operator/.local/share")),
        );
        assert_eq!(
            candidates[1],
            PathBuf::from("/opt/berserker/bin/../share/berserker/bridge")
        );
        assert_eq!(
            candidates[2],
            PathBuf::from("/home/operator/.local/share/berserker/bridge")
        );
    }
}
