//! berserker — evildojo autonomous bug-bounty harness (CLI entry point).
//!
//! Phase 1 gave us a streaming provider layer, provider profiles, and a REPL.
//! Phase 2 adds the agent loop: `berserker run "<task>"` lets the model call
//! tools (starting with `shell`) and act, every call passing the structural
//! authorization chokepoint. The answer goes to stdout (streamed live, or
//! buffered with `--no-stream`); reasoning, tool activity, and diagnostics go to
//! stderr so the answer channel stays clean.
//!
//! The harness itself lives in the `berserker` library crate (`src/lib.rs`);
//! this binary is a thin shell that wires config → provider → command.

mod cli;

use std::io::{IsTerminal, Write as _};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use futures_util::StreamExt;
use tokio::io::{AsyncBufReadExt, BufReader};
use tracing_subscriber::EnvFilter;

use berserker::agent::{Agent, EventSink, StopReason, ToolProtocol};
use berserker::authorize::{Approver, EngagementPolicy};
use berserker::config::{self, Config, Overrides};
use berserker::pricing;
use berserker::provider::{
    FinishReason, Message, OpenAiCompatible, Provider, StreamEvent, ToolChoice, Usage,
};
use berserker::session::{SessionStatus, SqliteRecorder, Store};
use berserker::style::{self, Role};
use berserker::tools::edit::EditFileTool;
use berserker::tools::files::{ReadFileTool, WriteFileTool};
use berserker::tools::grep::GrepTool;
use berserker::tools::http::HttpFetchTool;
use berserker::tools::shell::ShellTool;
use berserker::tools::{ToolCtx, ToolRegistry};
use uuid::Uuid;

use crate::cli::{Cli, Commands};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_env("BERSERKER_LOG").unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let overrides = Overrides {
        profile: cli.profile,
        model: cli.model,
        base_url: cli.base_url,
        scope: cli.scope,
        bb_handle: cli.bb_handle,
        context_window: cli.context_window,
        compact_at: cli.compact_at,
    };
    let cfg = config::load(overrides)?;
    let stream = !cli.no_stream;

    match cli.command {
        Commands::Chat { prompt } => {
            tracing::info!(profile = cfg.profile.as_str(), model = %cfg.model, "chat");
            let provider = build_provider(&cfg)?;
            let outcome = stream_turn(&provider, &[Message::user(prompt)], stream).await?;
            report_usage(&cfg, outcome.usage);
        }
        Commands::Repl => {
            let provider = build_provider(&cfg)?;
            run_repl(&provider, &cfg, stream).await?;
        }
        Commands::Run { task, session } => {
            let provider = build_provider(&cfg)?;
            // `--session` persists the run: create the row up front and print the
            // id now, so even a crash on the first step leaves a resumable session.
            let persist = if session {
                let store = open_store()?;
                let id = Uuid::new_v4().to_string();
                store
                    .create_session(&id, &task, &cfg.model, cfg.profile.as_str())
                    .context("creating session")?;
                eprintln!("[session] {id} — resume with: berserker resume {id}");
                Some((store, id, 0usize))
            } else {
                None
            };
            run_agent(
                provider,
                &cfg,
                vec![Message::user(task)],
                stream,
                cli.prompted,
                persist,
            )
            .await?;
        }
        Commands::Resume { id, instruction } => {
            // Validate the session before building the provider, so a bad id (or a
            // read-only `sessions`-style mistake) fails helpfully without a key.
            let store = open_store()?;
            let meta = store
                .load_meta(&id)
                .context("loading session")?
                .ok_or_else(|| {
                    anyhow::anyhow!("no session with id '{id}' (see: berserker sessions)")
                })?;
            let mut messages = store.load_messages(&id).context("loading transcript")?;
            let persisted = messages.len();
            eprintln!(
                "[session] resuming {id} — {persisted} message(s), last step {}, status {}",
                meta.last_step,
                meta.status.as_str()
            );
            if let Some(instr) = instruction {
                messages.push(Message::user(instr));
            }
            let provider = build_provider(&cfg)?;
            run_agent(
                provider,
                &cfg,
                messages,
                stream,
                cli.prompted,
                Some((store, id, persisted)),
            )
            .await?;
        }
        Commands::Sessions => print_sessions(&open_store()?)?,
    }

    Ok(())
}

/// Build the provider client, failing fast if a key is required but absent.
fn build_provider(cfg: &Config) -> Result<OpenAiCompatible> {
    if cfg.api_key.is_none() && cfg.profile.requires_key() {
        let vars = cfg.profile.key_env_vars().join(" or ");
        anyhow::bail!(
            "no API key for profile '{}' — set {vars} (or BERSERKER_API_KEY)",
            cfg.profile.as_str()
        );
    }
    Ok(OpenAiCompatible::new(
        cfg.base_url.clone(),
        cfg.model.clone(),
        cfg.api_key.clone(),
    ))
}

/// Result of streaming one assistant turn to the terminal.
struct TurnOutcome {
    content: String,
    usage: Option<Usage>,
    cancelled: bool,
}

/// Stream one completion. The answer goes to stdout — live when `stream`, or
/// buffered and printed once at the end when not. Reasoning goes to stderr.
/// Cancellable with Ctrl-C. Used by `chat`/`repl`, which advertise no tools.
async fn stream_turn(
    provider: &OpenAiCompatible,
    messages: &[Message],
    stream: bool,
) -> Result<TurnOutcome> {
    let mut events = provider
        .chat_stream(messages, &[], ToolChoice::Auto)
        .await
        .context("starting completion stream")?;

    let mut content = String::new();
    let mut usage = None;
    let mut cancelled = false;
    let mut in_reasoning = false;

    let ctrlc = tokio::signal::ctrl_c();
    tokio::pin!(ctrlc);

    let mut out = std::io::stdout();
    loop {
        tokio::select! {
            item = events.next() => match item {
                Some(Ok(StreamEvent::Reasoning(r))) => {
                    if !in_reasoning {
                        eprint!("[thinking] ");
                        in_reasoning = true;
                    }
                    eprint!("{r}");
                    let _ = std::io::stderr().flush();
                }
                Some(Ok(StreamEvent::Content(c))) => {
                    if in_reasoning {
                        eprintln!();
                        in_reasoning = false;
                    }
                    content.push_str(&c);
                    if stream {
                        let _ = write!(out, "{c}");
                        let _ = out.flush();
                    }
                }
                Some(Ok(StreamEvent::Usage(u))) => usage = Some(u),
                Some(Ok(StreamEvent::Finish(reason))) => {
                    if reason == FinishReason::Length {
                        tracing::warn!("response truncated (finish=length)");
                    }
                }
                // No tools are advertised on this path; ignore any stray call.
                Some(Ok(StreamEvent::ToolCallDelta { .. })) => {}
                Some(Err(e)) => {
                    let _ = writeln!(out);
                    return Err(anyhow::Error::new(e)).context("while streaming completion");
                }
                None => break,
            },
            _ = &mut ctrlc => {
                cancelled = true;
                eprintln!("\n[cancelled]");
                break;
            }
        }
    }
    if in_reasoning {
        eprintln!();
    }
    if !stream && !cancelled {
        let _ = write!(out, "{content}"); // buffered: print the whole answer at once
    }
    let _ = writeln!(out); // newline after the answer
    let _ = out.flush();

    Ok(TurnOutcome {
        content,
        usage,
        cancelled,
    })
}

fn report_usage(cfg: &Config, usage: Option<Usage>) {
    if let Some(u) = usage {
        let cost = pricing::estimate_usd(&cfg.model, &u)
            .map(|c| format!(" · ~${c:.6} (est)"))
            .unwrap_or_default();
        eprintln!(
            "[tokens] prompt={} completion={} total={}{cost}",
            u.prompt_tokens, u.completion_tokens, u.total_tokens
        );
    }
}

/// Interactive multi-turn chat. History lives in memory; Ctrl-C cancels the
/// current generation; Ctrl-D or `/exit` quits; `/reset` clears history.
async fn run_repl(provider: &OpenAiCompatible, cfg: &Config, stream: bool) -> Result<()> {
    eprintln!(
        "berserker repl — profile={} model={}. /exit or Ctrl-D to quit, /reset to clear.",
        cfg.profile.as_str(),
        cfg.model
    );
    let mut history: Vec<Message> = Vec::new();
    let mut lines = BufReader::new(tokio::io::stdin()).lines();

    loop {
        eprint!("\nberserker> ");
        let _ = std::io::stderr().flush();

        let line = match lines.next_line().await? {
            Some(l) => l,
            None => {
                eprintln!();
                break; // EOF (Ctrl-D)
            }
        };
        let input = line.trim();
        match input {
            "" => continue,
            "/exit" | "/quit" => break,
            "/reset" => {
                history.clear();
                eprintln!("[history cleared]");
                continue;
            }
            _ => {}
        }

        history.push(Message::user(input.to_string()));
        let outcome = stream_turn(provider, &history, stream).await?;
        if !outcome.cancelled && !outcome.content.is_empty() {
            history.push(Message::assistant(outcome.content.clone()));
        } else {
            // Cancelled or empty — drop the user turn so history stays coherent.
            history.pop();
        }
        report_usage(cfg, outcome.usage);
    }
    Ok(())
}

/// Run one agentic task: the model may call tools to accomplish it. `messages` is
/// the starting transcript (a fresh task, or a resumed session's history). When
/// `persist` is `Some((store, id, persisted))`, the run is saved: any seed
/// messages past `persisted` are written, then a recorder persists every message
/// and checkpoint, and the final status is recorded.
async fn run_agent(
    provider: OpenAiCompatible,
    cfg: &Config,
    mut messages: Vec<Message>,
    stream: bool,
    prompted: bool,
    persist: Option<(Store, String, usize)>,
) -> Result<()> {
    tracing::info!(profile = cfg.profile.as_str(), model = %cfg.model, "run (agentic)");

    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(ShellTool));
    registry.register(Arc::new(ReadFileTool));
    registry.register(Arc::new(WriteFileTool));
    registry.register(Arc::new(EditFileTool));
    registry.register(Arc::new(GrepTool));
    registry.register(Arc::new(HttpFetchTool::new(
        cfg.bb_header.clone(),
        cfg.bb_handle.clone(),
    )));

    let workdir = std::env::current_dir()
        .context("resolving the working directory")?
        .canonicalize()
        .context("canonicalizing the working directory")?;
    let ctx = ToolCtx {
        workdir: workdir.clone(),
        shell: std::env::var("SHELL").unwrap_or_else(|_| "zsh".into()),
        default_timeout: Duration::from_secs(120),
    };
    let policy = EngagementPolicy::new(workdir, cfg.scope.clone());
    let mut agent = Agent::new(provider, registry, Box::new(policy), ctx)
        .with_approver(Box::new(StdinApprover))
        .with_context_window(cfg.context_window)
        .with_compact_at(cfg.compact_at);
    if prompted {
        agent = agent.with_protocol(ToolProtocol::Prompted);
    }

    // Persist the seed transcript (anything not already stored) and attach the
    // recorder, so every message the loop appends lands in the session DB.
    if let Some((store, id, persisted)) = &persist {
        for (i, m) in messages.iter().enumerate().skip(*persisted) {
            store
                .append_message(id, i as i64, m)
                .with_context(|| format!("persisting seed message {i}"))?;
        }
        store
            .set_status(id, SessionStatus::Running)
            .context("marking session running")?;
        let recorder = SqliteRecorder::new(store.clone(), id.clone(), messages.len() as i64);
        agent = agent.with_recorder(Box::new(recorder));
        // Resume an existing fold: send the saved digest + the raw tail after it,
        // instead of replaying (and re-summarizing) the folded prefix.
        if let Some(dg) = store.latest_digest(id).ok().flatten() {
            let covers = (dg.covers_through + 1).max(0) as usize;
            let wrapped = Message::user(berserker::prompt::wrap_digest(&dg.text));
            agent = agent.with_fold(covers, wrapped);
        }
    }

    let mut sink = TtySink::new(stream);
    let outcome = agent.run(&mut messages, &mut sink).await?;
    sink.finish();

    if let Some((store, id, _)) = &persist {
        let status = match outcome.stop {
            StopReason::Done => SessionStatus::Done,
            StopReason::MaxSteps => SessionStatus::MaxSteps,
        };
        store
            .set_status(id, status)
            .context("finalizing session status")?;
        store
            .set_last_step(id, outcome.steps as i64)
            .context("finalizing session step")?;
    }

    if outcome.stop == StopReason::MaxSteps {
        eprintln!(
            "[stopped] reached the tool-step budget after {} steps",
            outcome.steps
        );
    }
    if let Some((_, id, _)) = &persist {
        eprintln!("[session] {id} saved — resume with: berserker resume {id}");
    }
    report_usage(cfg, Some(outcome.usage));
    Ok(())
}

/// Open (creating the parent dir if needed) the session database.
fn open_store() -> Result<Store> {
    let path = sessions_db_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating data dir {}", parent.display()))?;
    }
    Store::open(&path).with_context(|| format!("opening session store {}", path.display()))
}

/// `$BERSERKER_DATA_DIR/sessions.db` if set, else the XDG data dir
/// (`~/.local/share/berserker/sessions.db`).
fn sessions_db_path() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("BERSERKER_DATA_DIR") {
        return Ok(PathBuf::from(dir).join("sessions.db"));
    }
    let dirs = directories::ProjectDirs::from("", "evildojo", "berserker")
        .context("resolving the data directory")?;
    Ok(dirs.data_dir().join("sessions.db"))
}

/// Print all saved sessions (most recently updated first) to stdout.
fn print_sessions(store: &Store) -> Result<()> {
    let sessions = store.list_sessions().context("listing sessions")?;
    if sessions.is_empty() {
        eprintln!("no saved sessions");
        return Ok(());
    }
    for s in sessions {
        println!(
            "{}  {:<9} step {:<4} {}  {}",
            s.id,
            s.status.as_str(),
            s.last_step,
            s.updated,
            one_line(&s.task, 60),
        );
    }
    Ok(())
}

/// Terminal sink for the agent loop: the answer → stdout (buffered iff
/// `--no-stream`); reasoning and tool activity → stderr, always live.
struct TtySink {
    in_reasoning: bool,
    wrote_answer: bool,
    stream: bool,
    color: bool,
    answer: String,
}

impl TtySink {
    fn new(stream: bool) -> Self {
        TtySink {
            in_reasoning: false,
            wrote_answer: false,
            stream,
            color: stderr_color(),
            answer: String::new(),
        }
    }
    fn end_reasoning(&mut self) {
        if self.in_reasoning {
            eprintln!();
            self.in_reasoning = false;
        }
    }
    fn finish(&mut self) {
        self.end_reasoning();
        if !self.stream {
            print!("{}", self.answer); // buffered: emit the whole answer at once
        }
        if self.wrote_answer {
            println!();
        }
        let _ = std::io::stdout().flush();
    }
}

impl EventSink for TtySink {
    fn on_reasoning(&mut self, text: &str) {
        if !self.in_reasoning {
            eprint!("{} ", style::paint(Role::Dim, "· [thinking]", self.color));
            self.in_reasoning = true;
        }
        eprint!("{text}");
        let _ = std::io::stderr().flush();
    }
    fn on_content(&mut self, text: &str) {
        self.end_reasoning();
        self.wrote_answer = true;
        if self.stream {
            print!("{text}");
            let _ = std::io::stdout().flush();
        } else {
            self.answer.push_str(text);
        }
    }
    fn on_tool_call(&mut self, name: &str, args: &str) {
        self.end_reasoning();
        let body = format!("{name} {}", one_line(args, 160));
        eprintln!("{}", style::line(Role::ToolCall, &body, self.color));
    }
    fn on_tool_result(&mut self, name: &str, result: &str, ok: bool) {
        let (role, body) = if ok {
            (Role::Ok, format!("{name}  {}", one_line(result, 200)))
        } else {
            (
                Role::Error,
                format!("{name} failed  {}", one_line(result, 200)),
            )
        };
        eprintln!("{}", style::line(role, &body, self.color));
    }
    fn on_blocked(&mut self, name: &str, reason: &str) {
        let body = format!("{name} blocked  {reason}");
        eprintln!("{}", style::line(Role::Blocked, &body, self.color));
    }
    fn on_context(&mut self, used: u64, threshold: Option<u64>, window: u64) {
        self.end_reasoning();
        // Percent is of the full window (0–100%); the fold marker shows where
        // compaction kicks in (`threshold` = min(ceiling, compact_at)).
        let fold = threshold
            .map(|t| format!(" · fold ≥ {}", fmt_tokens(t)))
            .unwrap_or_default();
        let body = if window > 0 {
            let pct = used
                .saturating_mul(100)
                .checked_div(window)
                .unwrap_or(0)
                .min(100);
            format!(
                "[context] {} / {} ({pct}%){fold}",
                fmt_tokens(used),
                fmt_tokens(window)
            )
        } else {
            format!("[context] {} tok{fold}", fmt_tokens(used))
        };
        eprintln!("{}", style::line(Role::Dim, &body, self.color));
    }
    fn on_compaction(&mut self, folded: usize, summary_tokens: u64) {
        self.end_reasoning();
        let body = format!(
            "[compacted] folded {folded} message(s) into a ~{}-token summary",
            fmt_tokens(summary_tokens)
        );
        eprintln!("{}", style::line(Role::Dim, &body, self.color));
    }
    fn on_trim(&mut self, dropped: usize) {
        self.end_reasoning();
        // Lossy last resort — surface it more prominently than a fold.
        let body = format!("[trimmed] dropped {dropped} oldest message(s) to fit the window");
        eprintln!("{}", style::line(Role::Error, &body, self.color));
    }
}

/// Whether to emit ANSI color on stderr (it is a TTY, and `NO_COLOR` is unset).
fn stderr_color() -> bool {
    std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

/// Collapse whitespace and truncate, for a one-line activity preview. The full
/// text still goes to the model; this is only what the operator sees scroll by.
fn one_line(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > max {
        let kept: String = flat.chars().take(max).collect();
        format!("{kept}…")
    } else {
        flat
    }
}

/// Compact token count for the `[context]` line: `840`→"840", `128000`→"128.0k",
/// `1048576`→"1.0M".
fn fmt_tokens(n: u64) -> String {
    if n < 1_000 {
        n.to_string()
    } else if n < 1_000_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    }
}

/// Terminal operator-approval handler for `Ask` decisions (today: a write
/// outside the workspace root). Prompts on stderr, reads yes/no from stdin.
struct StdinApprover;

#[async_trait::async_trait]
impl Approver for StdinApprover {
    async fn approve(&self, prompt: &str) -> bool {
        let body = format!("berserker needs approval: {prompt}");
        eprintln!("\n{}", style::line(Role::Prompt, &body, stderr_color()));
        eprint!("  allow this file for the rest of the session? [y/N] ");
        let _ = std::io::stderr().flush();
        let line = tokio::task::spawn_blocking(|| {
            let mut s = String::new();
            let _ = std::io::stdin().read_line(&mut s);
            s
        })
        .await
        .unwrap_or_default();
        matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    }
}
