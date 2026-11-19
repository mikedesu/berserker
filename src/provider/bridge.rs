//! Mythos through the Claude Agent SDK bridge (ROADMAP Slice 7e-i).
//!
//! berserker spawns a small Python sidecar ([`bridge/`](../../bridge)) that owns
//! the SDK conversation — model, system prompt, prompt caching, thinking-block
//! replay, compaction, and the per-run budget. This module is the Rust end of the
//! JSON-lines protocol: it starts and supervises the sidecar and maps its events
//! onto the existing [`Provider`] stream, so `chat`/`repl` need no special case.
//!
//! Tools are deliberately not wired yet (Slice 7e-ii): [`MythosBridge`] refuses a
//! request that advertises any tools, and the sidecar registers none with the SDK.
//! The SDK's built-in tools stay disabled and user/project Claude Code settings
//! are never loaded, so nothing can bypass berserker's permission chokepoint.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::Mutex;

use super::{
    EventStream, FinishReason, Message, Provider, ProviderError, StreamEvent, ToolChoice, ToolSpec,
    Usage,
};

/// Default per-run cap. Slice 7e-iii adds the flag, ledger, and warnings; the
/// sidecar enforces this one through the SDK's own `max_budget_usd`.
pub const DEFAULT_MAX_BUDGET_USD: f64 = 50.0;
/// Operator decision (2026-11-18): Mythos effort defaults to `high`.
pub const DEFAULT_EFFORT: &str = "high";
pub const DEFAULT_MODEL: &str = "claude-mythos-5-2";

/// Which credential the sidecar may use. 7e-i ships only the proven stored-Claude-
/// Code-login recipe; Slice 7e-iii/iv can widen it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialSource {
    Stored,
    Environment,
}

impl CredentialSource {
    fn as_str(self) -> &'static str {
        match self {
            CredentialSource::Stored => "stored",
            CredentialSource::Environment => "environment",
        }
    }
}

/// Everything the Rust side needs to start a bridge.
#[derive(Debug, Clone)]
pub struct BridgeConfig {
    pub model: String,
    /// Resolved workspace selector; `None` fails before any process is spawned.
    pub workspace_id: Option<String>,
    pub max_budget_usd: f64,
    pub effort: String,
    pub credential_source: CredentialSource,
    /// `None` uses the `uv run --project <bridge>` recipe. Tests inject a fake
    /// sidecar here; `Some(argv)` is run verbatim.
    pub command: Option<Vec<String>>,
    /// Explicit bridge project directory, overriding discovery.
    pub bridge_dir: Option<PathBuf>,
}

impl BridgeConfig {
    pub fn new(model: impl Into<String>) -> Self {
        BridgeConfig {
            model: model.into(),
            workspace_id: None,
            max_budget_usd: DEFAULT_MAX_BUDGET_USD,
            effort: DEFAULT_EFFORT.into(),
            credential_source: CredentialSource::Stored,
            command: None,
            bridge_dir: None,
        }
    }
}

/// The provider itself. One sidecar process per instance, one SDK session.
pub struct MythosBridge {
    cfg: BridgeConfig,
    inner: Arc<Mutex<Inner>>,
}

impl MythosBridge {
    pub fn new(cfg: BridgeConfig) -> Self {
        MythosBridge {
            cfg,
            inner: Arc::new(Mutex::new(Inner::default())),
        }
    }
}

#[derive(Default)]
struct Inner {
    process: Option<Process>,
    /// The system prompt installed in the current SDK session.
    system_prompt: Option<String>,
    /// Conversation messages the sidecar already knows, in order.
    sent: Vec<Message>,
    /// A turn was started but never reached `turn_done` (the stream was dropped).
    turn_active: bool,
}

struct Process {
    child: Child,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
}

impl Inner {
    async fn stop(&mut self) {
        if let Some(mut process) = self.process.take() {
            let _ = process.stdin.shutdown().await;
            let _ = process.child.kill().await;
            let _ = process.child.wait().await;
        }
        self.system_prompt = None;
        self.sent.clear();
        self.turn_active = false;
    }

    async fn start(
        &mut self,
        cfg: &BridgeConfig,
        system_prompt: Option<&str>,
    ) -> Result<(), ProviderError> {
        let mut child = spawn_sidecar(cfg)?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| bridge_error("sidecar stdin was not piped"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| bridge_error("sidecar stdout was not piped"))?;
        if let Some(stderr) = child.stderr.take() {
            // Drain stderr so a noisy CLI cannot block on a full pipe. Debug only:
            // stderr can carry SDK diagnostics, never content or key material.
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!(target: "berserker::bridge", "{line}");
                }
            });
        }

        let init = json!({
            "type": "init",
            "model": cfg.model,
            "system_prompt": system_prompt,
            "tools": [], // 7e-i: rejected by the sidecar if non-empty
            "workspace_id": cfg.workspace_id,
            "max_budget_usd": cfg.max_budget_usd,
            "effort": cfg.effort,
            "credential_source": cfg.credential_source.as_str(),
        });
        let mut process = Process {
            child,
            stdin,
            lines: BufReader::new(stdout).lines(),
        };
        send(&mut process, &init).await?;

        self.process = Some(process);
        self.system_prompt = system_prompt.map(str::to_string);
        self.sent.clear();
        Ok(())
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
                .arg("python")
                .arg("-m")
                .arg("berserker_bridge");
            c
        }
    };
    // The proven recipe: the SDK must fall back to the Claude Code login key,
    // not a possibly-unrelated env key. Never pass key material to the sidecar.
    command.env_remove("ANTHROPIC_API_KEY");
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command.spawn().map_err(|e| {
        bridge_error(format!(
            "failed to start the Mythos bridge: {e}. Requires `uv` and Python 3.10+; \
             run `uv sync --project bridge` once."
        ))
    })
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

    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("bridge"));
        candidates.push(dir.join("../share/berserker/bridge"));
    }
    if let Some(dirs) = directories::BaseDirs::new() {
        candidates.push(dirs.data_dir().join("berserker/bridge"));
    }
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("bridge"));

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

fn bridge_error(message: impl Into<String>) -> ProviderError {
    ProviderError::Stream(message.into())
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum BridgeEvent {
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        text: String,
    },
    ToolCall {
        call_id: String,
        name: String,
        #[serde(default)]
        arguments: Value,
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
    },
    Error {
        message: String,
        #[serde(default)]
        fatal: bool,
    },
}

impl Provider for MythosBridge {
    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        _tool_choice: ToolChoice,
    ) -> Result<EventStream, ProviderError> {
        if !tools.is_empty() {
            return Err(bridge_error(
                "Mythos tool use through the bridge lands in Slice 7e-ii; \
                 use `--mythos chat` or `--mythos repl` for now",
            ));
        }
        if self.cfg.workspace_id.is_none() {
            return Err(bridge_error(
                "no Anthropic workspace id: set [provider] workspace_id, \
                 $ANTHROPIC_WORKSPACE_ID, or workspace_id in \
                 ~/.config/anthropic/configs/default.json",
            ));
        }

        let mut inner = self.inner.lock().await;
        inner.prepare(&self.cfg, messages).await?;
        let inner = self.inner.clone();

        let stream = async_stream::try_stream! {
            let mut assistant_text = String::new();
            let mut tool_index: u32 = 0;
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
                        assistant_text.push_str(&text);
                        yield StreamEvent::Content(text);
                    }
                    Ok(BridgeEvent::ThinkingDelta { text }) => {
                        yield StreamEvent::Reasoning(text);
                    }
                    Ok(BridgeEvent::ToolCall { call_id, name, arguments }) => {
                        yield StreamEvent::ToolCallDelta {
                            index: tool_index,
                            id: Some(call_id),
                            name: Some(name),
                            arguments: arguments.to_string(),
                        };
                        tool_index += 1;
                    }
                    Ok(BridgeEvent::TurnDone {
                        usage,
                        cost_usd,
                        stop_reason,
                        session_id,
                        error,
                    }) => {
                        tracing::debug!(
                            cost_usd = ?cost_usd,
                            session_id = ?session_id,
                            stop_reason = ?stop_reason,
                            "mythos turn complete"
                        );
                        let mut guard = inner.lock().await;
                        guard.turn_active = false;
                        if let Some(error) = error {
                            // An SDK error result leaves the turn state uncertain:
                            // restart cleanly on the next call.
                            guard.stop().await;
                            Err(bridge_error(format!("Mythos: {error}")))?;
                        }
                        if !assistant_text.is_empty() {
                            guard.sent.push(Message::assistant(assistant_text.clone()));
                        }
                        if let Some(usage) = usage {
                            yield StreamEvent::Usage(usage);
                        }
                        yield StreamEvent::Finish(
                            stop_reason
                                .as_deref()
                                .map(FinishReason::parse)
                                .unwrap_or(FinishReason::Stop),
                        );
                        return;
                    }
                    Ok(BridgeEvent::Error { message, fatal }) => {
                        let mut guard = inner.lock().await;
                        guard.stop().await;
                        let suffix = if fatal { " (sidecar exited)" } else { "" };
                        Err(bridge_error(format!("Mythos bridge error: {message}{suffix}")))?;
                    }
                    Err(err) => {
                        let mut guard = inner.lock().await;
                        guard.stop().await;
                        Err(err)?;
                    }
                }
            }
        };
        Ok(Box::pin(stream))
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
    ) -> Result<(), ProviderError> {
        let (system_prompt, convo) = split_system(messages);
        if convo.is_empty() {
            return Err(bridge_error("no user message to send to Mythos"));
        }

        // A dropped stream means the previous turn never finished; its session
        // state cannot be trusted, so start over.
        if self.turn_active {
            self.stop().await;
        }
        if self.process.is_none() || self.system_prompt != system_prompt {
            self.stop().await;
            self.start(cfg, system_prompt.as_deref()).await?;
        }

        let new_turn = convo.len() == self.sent.len() + 1
            && convo.starts_with(&self.sent)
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
            send(guard, &json!({"type": "user", "text": text})).await?;
            self.sent = convo;
            self.turn_active = true;
            return Ok(());
        }

        // History diverged from what the sidecar knows. Restart and replay the
        // visible transcript as one user prompt; the SDK still owns the turn.
        self.stop().await;
        self.start(cfg, system_prompt.as_deref()).await?;
        let replay = replay_transcript(&convo);
        let guard = self.process.as_mut().expect("started above");
        send(guard, &json!({"type": "user", "text": replay})).await?;
        self.sent = convo;
        self.turn_active = true;
        Ok(())
    }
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
    use futures_util::StreamExt;

    fn fake_sidecar() -> BridgeConfig {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_bridge.py");
        let mut cfg = BridgeConfig::new("claude-mythos-5-2");
        cfg.workspace_id = Some("wrkspc_test".into());
        cfg.command = Some(vec!["python3".into(), path.display().to_string()]);
        cfg
    }

    async fn collect(provider: &MythosBridge, messages: &[Message]) -> Vec<StreamEvent> {
        let mut stream = provider
            .chat_stream(messages, &[], ToolChoice::Auto)
            .await
            .expect("stream starts");
        let mut events = Vec::new();
        while let Some(item) = stream.next().await {
            events.push(item.expect("event"));
        }
        events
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
    async fn tool_specs_are_refused_before_any_process_starts() {
        let provider = MythosBridge::new(fake_sidecar());
        let tools = [ToolSpec::function("shell", "run a command", json!({}))];
        let err = provider
            .chat_stream(&[Message::user("hi")], &tools, ToolChoice::Auto)
            .await
            .err()
            .expect("tools must be refused");
        assert!(err.to_string().contains("7e-ii"));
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
}
