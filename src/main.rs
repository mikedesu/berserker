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
use berserker::logging::{LogSink, TeeSink};
use berserker::memory;
use berserker::pricing;
use berserker::provider::{
    FinishReason, Message, OpenAiCompatible, Provider, StreamEvent, ToolChoice, Usage,
};
use berserker::redact::{self, RedactStyle, RedactionChannel};
use berserker::session::{Recorder, SessionStatus, SqliteRecorder, Store};
use berserker::style::{self, Role};
use berserker::tools::edit::EditFileTool;
use berserker::tools::files::{ReadFileTool, WriteFileTool};
use berserker::tools::grep::GrepTool;
use berserker::tools::http::HttpFetchTool;
use berserker::tools::remember::RememberTool;
use berserker::tools::shell::ShellTool;
use berserker::tools::{ToolCtx, ToolRegistry};
use uuid::Uuid;

use crate::cli::{Cli, Commands, PromptCmd};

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
        rate: cli.rate,
    };
    let cfg = config::load(overrides)?;
    let stream = !cli.no_stream;
    let display = DisplayOpts {
        stream,
        quiet: cli.quiet,
        no_thinking: cli.no_thinking,
        no_tools: cli.no_tools,
    };
    // Redacted livestream mode: the single chokepoint every display sink routes
    // through. Off = passes text through unchanged; on = masks/pseudonymizes
    // (the model + session store always keep full fidelity).
    let channel = make_channel(
        cli.redacted,
        cli.redact_style.as_deref(),
        cli.redact_words.as_deref(),
        &cfg,
    )?;

    match cli.command {
        Commands::Chat { prompt } => {
            tracing::info!(profile = cfg.profile.as_str(), model = %cfg.model, "chat");
            let provider = build_provider(&cfg)?;
            channel.note_operator_input(&prompt);
            let outcome =
                stream_turn(&provider, &[Message::user(prompt)], stream, &channel).await?;
            report_usage(&cfg, outcome.usage);
        }
        Commands::Repl => {
            let provider = build_provider(&cfg)?;
            run_repl(&provider, &cfg, stream, &channel).await?;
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
                RunOpts {
                    display,
                    prompted: cli.prompted,
                    remember: cli.remember,
                    channel: channel.clone(),
                    tui: !cli.no_tui,
                    markdown: !cli.no_markdown,
                    log_path: cli.log.clone(),
                },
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
                RunOpts {
                    display,
                    prompted: cli.prompted,
                    remember: cli.remember,
                    channel: channel.clone(),
                    tui: !cli.no_tui,
                    markdown: !cli.no_markdown,
                    log_path: cli.log.clone(),
                },
                Some((store, id, persisted)),
            )
            .await?;
        }
        Commands::Sessions => print_sessions(&open_store()?)?,
        Commands::Prompt { action } => run_prompt(action)?,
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

/// Build the redaction chokepoint, seeding program-name detection from the
/// engagement scope and adding any operator word list. Always returns a channel
/// (so the runtime toggle in a later slice can activate it); it starts **on**
/// iff `--redacted`, and when off it passes every string through unchanged.
/// Shared (via `Arc`) across every display sink.
fn make_channel(
    redacted: bool,
    style: Option<&str>,
    words_path: Option<&std::path::Path>,
    cfg: &Config,
) -> Result<Arc<RedactionChannel>> {
    let style = match style {
        Some(s) => RedactStyle::parse(s)
            .ok_or_else(|| anyhow::anyhow!("unknown --redact-style '{s}' (mask | pseudonym)"))?,
        None => RedactStyle::default(),
    };
    let words = match words_path {
        Some(p) => redact::parse_wordlist(
            &std::fs::read_to_string(p)
                .with_context(|| format!("reading redaction word list {}", p.display()))?,
        ),
        None => Vec::new(),
    };
    if redacted {
        eprintln!(
            "{}",
            style::line(
                Role::Prompt,
                "REDACTED output mode (sticky) — streaming redacted; model + session keep full fidelity",
                stderr_color(),
            )
        );
    }
    let redactor = redact::build_for(&cfg.scope, &words);
    Ok(Arc::new(RedactionChannel::new(redactor, style, redacted)))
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
///
/// When `channel` is redacting, output is **forced to buffer** (token-by-token
/// streaming can't be safely redacted — a sensitive token could split across two
/// chunks) and the complete reasoning block and answer are redacted before they
/// are shown. The returned `content` stays **raw** — history/model fidelity is
/// never redacted; only the display is.
async fn stream_turn(
    provider: &OpenAiCompatible,
    messages: &[Message],
    stream: bool,
    channel: &RedactionChannel,
) -> Result<TurnOutcome> {
    let mut events = provider
        .chat_stream(messages, &[], ToolChoice::Auto)
        .await
        .context("starting completion stream")?;

    // Redaction forces buffering so a token can never leak split across chunks.
    let live_reasoning = !channel.is_on();
    let live_content = stream && !channel.is_on();

    let mut content = String::new();
    let mut reasoning = String::new();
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
                    if live_reasoning {
                        if !in_reasoning {
                            eprint!("[thinking] ");
                            in_reasoning = true;
                        }
                        eprint!("{r}");
                        let _ = std::io::stderr().flush();
                    } else {
                        reasoning.push_str(&r); // buffered, masked + emitted whole below
                    }
                }
                Some(Ok(StreamEvent::Content(c))) => {
                    if in_reasoning {
                        eprintln!();
                        in_reasoning = false;
                    }
                    content.push_str(&c);
                    if live_content {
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
    // Buffered reasoning (redacted mode): emit the whole block, masked, as one
    // `[thinking] … [/thinking]` so a split token can't leak.
    if !live_reasoning && !cancelled && !reasoning.is_empty() {
        eprintln!(
            "[thinking]\n{}\n[/thinking]",
            channel.render(reasoning.trim_end())
        );
    }
    if !live_content && !cancelled {
        // Buffered: print the whole answer at once (redacted in redacted mode).
        let _ = write!(out, "{}", channel.render(&content));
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
        let body = format!(
            "[tokens] prompt={} completion={} total={}{cost}",
            u.prompt_tokens, u.completion_tokens, u.total_tokens
        );
        eprintln!("{}", style::paint(Role::Usage, &body, stderr_color()));
    }
}

/// Interactive multi-turn chat. History lives in memory; Ctrl-C cancels the
/// current generation; Ctrl-D or `/exit` quits; `/reset` clears history.
async fn run_repl(
    provider: &OpenAiCompatible,
    cfg: &Config,
    stream: bool,
    channel: &RedactionChannel,
) -> Result<()> {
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
        channel.note_operator_input(input);
        let outcome = stream_turn(provider, &history, stream, channel).await?;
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
    opts: RunOpts,
    persist: Option<(Store, String, usize)>,
) -> Result<()> {
    let RunOpts {
        display,
        prompted,
        remember,
        channel,
        tui,
        markdown,
        log_path,
    } = opts;
    tracing::info!(profile = cfg.profile.as_str(), model = %cfg.model, "run (agentic)");

    // Session log (`--log`): a redacted plain-text transcript teed alongside the
    // live display. Opened fail-fast (an explicit --log that can't be created is a
    // hard error, before any model call); the current task (last user turn) is
    // logged up front, matching what the display shows as the seed.
    let mut log = match &log_path {
        Some(p) => Some(LogSink::open(p, channel.clone(), &cfg.model)?),
        None => None,
    };
    if let Some(l) = log.as_mut()
        && let Some(last) = messages.last()
        && last.role == "user"
        && let Some(c) = last.content.as_deref()
    {
        l.log_user(c);
    }

    // Redacted mode: register the operator's own input turns (the seed task + any
    // resumed user history) with the channel, so a prompt the model quotes back in
    // its reasoning/answer is masked in agent output too — not just in the echo of
    // the operator's own turn. A no-op when redaction is off. The TUI registers
    // typed follow-ups per turn on this same (shared) channel.
    for m in &messages {
        if m.role == "user"
            && let Some(c) = m.content.as_deref()
        {
            channel.note_operator_input(c);
        }
    }

    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(ShellTool));
    registry.register(Arc::new(ReadFileTool));
    registry.register(Arc::new(WriteFileTool));
    registry.register(Arc::new(EditFileTool));
    registry.register(Arc::new(GrepTool));
    registry.register(Arc::new(HttpFetchTool::new(
        cfg.bb_header.clone(),
        cfg.bb_handle.clone(),
        cfg.rate,
    )));
    // Opt-in: the agent may persist facts to the memory layer (higher-privilege,
    // survives sessions) only when the operator enables it.
    if remember {
        match memory::memory_dir() {
            Some(dir) => registry.register(Arc::new(RememberTool::new(dir))),
            None => eprintln!("[remember] no memory directory available; --remember disabled"),
        }
    }

    let workdir = std::env::current_dir()
        .context("resolving the working directory")?
        .canonicalize()
        .context("canonicalizing the working directory")?;
    let ctx = ToolCtx {
        workdir: workdir.clone(),
        shell: std::env::var("SHELL").unwrap_or_else(|_| "zsh".into()),
        default_timeout: Duration::from_secs(120),
    };
    let policy = EngagementPolicy::new(workdir);
    let mut agent = Agent::new(provider, registry, Box::new(policy), ctx)
        .with_approver(Box::new(StdinApprover))
        .with_context_window(cfg.context_window)
        .with_compact_at(cfg.compact_at);
    if prompted {
        agent = agent.with_protocol(ToolProtocol::Prompted);
    }

    // Editable body (BERSERKER.md) + persistent memory (memory/*.md), read fresh
    // each run and injected between the body and the code-owned safety tails.
    let (body, mem) = load_prompt_layers();
    agent = agent.with_system(berserker::prompt::SystemPrompt::new(body).with_memory(mem));

    // Persist the seed transcript (anything not already stored) and attach the
    // recorder, so every message the loop appends lands in the session DB. The
    // recorder is an `Arc` so the TUI can keep a handle to record typed follow-up
    // turns at the same sequence the loop uses.
    let mut turn_recorder: Option<Arc<dyn Recorder>> = None;
    if let Some((store, id, persisted)) = &persist {
        for (i, m) in messages.iter().enumerate().skip(*persisted) {
            store
                .append_message(id, i as i64, m)
                .with_context(|| format!("persisting seed message {i}"))?;
        }
        store
            .set_status(id, SessionStatus::Running)
            .context("marking session running")?;
        let recorder: Arc<dyn Recorder> = Arc::new(SqliteRecorder::new(
            store.clone(),
            id.clone(),
            messages.len() as i64,
        ));
        agent = agent.with_recorder(recorder.clone());
        turn_recorder = Some(recorder);
        // Capture the prompt body in effect for this run into version history
        // (dedups; non-fatal), so versions correlate with the sessions that used
        // them. Read commands never auto-snapshot, so `prompt diff` still shows
        // working-copy edits.
        if let Err(e) = store.snapshot_body(&effective_body(), None) {
            tracing::warn!(error = %e, "failed to snapshot prompt body");
        }
        // Resume an existing fold: send the saved digest + the raw tail after it,
        // instead of replaying (and re-summarizing) the folded prefix.
        if let Some(dg) = store.latest_digest(id).ok().flatten() {
            let covers = (dg.covers_through + 1).max(0) as usize;
            let wrapped = Message::user(berserker::prompt::wrap_digest(&dg.text));
            agent = agent.with_fold(covers, wrapped);
        }
    }

    // Default to the full-screen TUI for the agentic loop, but fall back to the
    // plain streaming sink when stdout is not a terminal (pipes/redirects stay
    // clean + capturable). Redacted mode now uses the TUI too (Slice 4d): the
    // whole surface masks via the shared `channel`, so there is no full-fidelity
    // frame to leak — the `--no-tui`/non-TTY path keeps the redacting CLI sink.
    let use_tui = tui && std::io::stdout().is_terminal();
    if use_tui {
        // The TUI is multi-turn: it runs the initial task, then takes typed
        // follow-ups until the operator quits. It returns a summary across turns.
        let summary = berserker::tui::run(
            &agent,
            &mut messages,
            turn_recorder,
            markdown,
            channel.clone(),
            cfg.model.clone(),
            log,
        )
        .await?;
        if let Some((store, id, _)) = &persist {
            if let Some(stop) = summary.last_stop {
                let status = match stop {
                    StopReason::Done => SessionStatus::Done,
                    StopReason::MaxSteps => SessionStatus::MaxSteps,
                };
                store
                    .set_status(id, status)
                    .context("finalizing session status")?;
            }
            eprintln!("[session] {id} saved — resume with: berserker resume {id}");
        }
        if summary.last_stop == Some(StopReason::MaxSteps) {
            eprintln!("[stopped] a turn reached the tool-step budget");
        }
        report_usage(cfg, Some(summary.usage));
        return Ok(());
    }

    let mut sink = TtySink::new(display, channel);
    // Tee the loop through the log when one is open (so the plain CLI sink and the
    // transcript get the same events); otherwise drive the display sink directly.
    let outcome = match log.as_mut() {
        Some(l) => {
            let mut tee = TeeSink {
                display: &mut sink,
                log: l,
            };
            agent.run(&mut messages, &mut tee).await?
        }
        None => agent.run(&mut messages, &mut sink).await?,
    };
    sink.finish();
    if let Some(l) = log.as_mut() {
        l.log_tokens(&outcome.usage, &cfg.model);
        l.flush_turn();
    }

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

/// Load the editable system-prompt body and the persistent-memory layer from
/// disk (fresh each run). Falls back to the built-in default body; a load error
/// or truncation is a warning, never fatal.
fn load_prompt_layers() -> (String, Option<String>) {
    let body = memory::body_path()
        .and_then(|p| warn_layer("BERSERKER.md", memory::load_body(&p)))
        .map(|l| l.text)
        .unwrap_or_else(|| berserker::prompt::DEFAULT_BODY.to_string());
    let mem = memory::memory_dir()
        .and_then(|d| warn_layer("memory", memory::load_memory(&d)))
        .map(|l| l.text);
    (body, mem)
}

/// Surface a truncation warning / load error for a prompt layer, mapping it to
/// the loaded value (or `None`).
fn warn_layer(label: &str, r: std::io::Result<Option<memory::Loaded>>) -> Option<memory::Loaded> {
    match r {
        Ok(Some(loaded)) => {
            if loaded.truncated {
                eprintln!("[{label}] truncated to fit the prompt byte budget");
            }
            Some(loaded)
        }
        Ok(None) => None,
        Err(e) => {
            tracing::warn!(layer = label, error = %e, "failed to load prompt layer");
            None
        }
    }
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

/// What to show while a task runs: streaming vs buffered, and which parts of the
/// stderr activity log are visible. `quiet` hides the whole log (answer only);
/// `no_thinking`/`no_tools` hide those channels individually. They compose.
#[derive(Debug, Clone, Copy)]
struct DisplayOpts {
    stream: bool,
    quiet: bool,
    no_thinking: bool,
    no_tools: bool,
}

/// Everything the agentic `run`/`resume` path needs beyond the transcript: how to
/// display activity, the tool-call protocol, whether the `remember` tool is live,
/// and the redaction chokepoint. Bundled so `run_agent` stays readable.
struct RunOpts {
    display: DisplayOpts,
    prompted: bool,
    remember: bool,
    channel: Arc<RedactionChannel>,
    /// Use the full-screen TUI when possible (default; `--no-tui` turns it off).
    tui: bool,
    /// Render TUI answers as formatted markdown (default; `--no-markdown` off).
    markdown: bool,
    /// Tee the session to a plain-text transcript file (`--log <FILE>`).
    log_path: Option<PathBuf>,
}

/// The current editable body: the raw `BERSERKER.md` contents if present and
/// non-empty, otherwise the built-in default. Raw — versioning tracks the source
/// file, while the per-run prompt uses the sanitized/capped load in
/// [`load_prompt_layers`].
fn effective_body() -> String {
    memory::body_path()
        .and_then(|p| std::fs::read(&p).ok())
        .map(|b| String::from_utf8_lossy(&b).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| berserker::prompt::DEFAULT_BODY.to_string())
}

/// `berserker prompt …` — inspect and manage versions of the editable prompt
/// body. Needs no provider/key (local SQLite + the BERSERKER.md file only).
fn run_prompt(action: PromptCmd) -> Result<()> {
    let store = open_store()?;
    let current = effective_body();

    match action {
        PromptCmd::Log => {
            let versions = store
                .list_prompt_versions()
                .context("listing prompt versions")?;
            if versions.is_empty() {
                let has_file = memory::body_path().map(|p| p.exists()).unwrap_or(false);
                let src = if has_file {
                    "BERSERKER.md"
                } else {
                    "the built-in default"
                };
                eprintln!("no saved prompt versions yet (current body: {src})");
                eprintln!("save one with: berserker prompt save");
                return Ok(());
            }
            let latest = versions.last().map(|v| v.version).unwrap_or(0);
            for v in &versions {
                let marker = if v.version == latest { "*" } else { " " };
                let note = v
                    .note
                    .as_deref()
                    .map(|n| format!("  ({n})"))
                    .unwrap_or_default();
                println!(
                    "{marker} v{:<3} {}  {}{note}",
                    v.version,
                    v.created,
                    one_line(&v.body, 56)
                );
            }
            if versions.last().is_some_and(|v| v.body != current) {
                eprintln!(
                    "\nworking copy (BERSERKER.md) has unsaved changes vs v{latest} — `berserker prompt diff` to view, `prompt save` to keep"
                );
            }
        }
        PromptCmd::Show { version } => {
            let body = match version {
                Some(v) => version_body(&store, v)?,
                None => current,
            };
            print!("{body}");
            if !body.ends_with('\n') {
                println!();
            }
        }
        PromptCmd::Diff { a, b } => {
            let (left, right) = match (a, b) {
                (None, None) => {
                    let base = store
                        .latest_prompt_version()
                        .context("loading latest version")?
                        .map(|v| v.body)
                        .unwrap_or_else(|| berserker::prompt::DEFAULT_BODY.to_string());
                    (base, current)
                }
                (Some(a), None) => (version_body(&store, a)?, current),
                (Some(a), Some(b)) => (version_body(&store, a)?, version_body(&store, b)?),
                (None, Some(b)) => (current, version_body(&store, b)?),
            };
            if left == right {
                eprintln!("(no differences)");
            } else {
                print!("{}", berserker::prompt::prompt_diff(&left, &right));
            }
        }
        PromptCmd::Save { note } => match store
            .snapshot_body(&current, note.as_deref())
            .context("saving prompt version")?
        {
            Some(v) => eprintln!("[prompt] saved v{v}"),
            None => eprintln!("[prompt] no change since the latest version"),
        },
        PromptCmd::Revert { version } => {
            let body = version_body(&store, version)?;
            let path = memory::body_path()
                .ok_or_else(|| anyhow::anyhow!("no config directory for BERSERKER.md"))?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            std::fs::write(&path, &body).with_context(|| format!("writing {}", path.display()))?;
            store
                .snapshot_body(&body, Some(&format!("revert to v{version}")))
                .context("recording revert")?;
            eprintln!(
                "[prompt] reverted BERSERKER.md to v{version} ({})",
                path.display()
            );
        }
        PromptCmd::Path => match memory::body_path() {
            Some(p) => println!("{}", p.display()),
            None => eprintln!("no config directory available"),
        },
    }
    Ok(())
}

/// Load a specific prompt version's body, or a helpful error if it is absent.
fn version_body(store: &Store, version: i64) -> Result<String> {
    store
        .get_prompt_version(version)
        .context("loading prompt version")?
        .map(|v| v.body)
        .ok_or_else(|| anyhow::anyhow!("no prompt version v{version} (see: berserker prompt log)"))
}

/// Terminal sink for the agent loop. stdout carries only the model's final
/// answer (raw, no marker — streamed live, or buffered with `--no-stream`); stderr
/// carries the activity log (reasoning, tool calls/results, context). Reasoning is
/// wrapped in explicit `[thinking]` / `[/thinking]` tags, so the answer that
/// follows — outside those tags — is unmistakable without decorating it. With
/// `--no-stream` there is no live model-token streaming: each thinking block is
/// emitted whole (not token by token) and the answer is buffered to the end.
///
/// Visibility is gated per channel: `--quiet` shows only the answer;
/// `--no-thinking` and `--no-tools` hide those channels. The answer is never
/// hidden — it is the deliverable.
struct TtySink {
    /// Streaming only: inside an open `[thinking]` block (tokens printing live).
    in_reasoning: bool,
    wrote_answer: bool,
    stream: bool,
    quiet: bool,
    show_thinking: bool,
    show_tools: bool,
    color: bool,
    answer: String,
    /// `--no-stream` / redacted only: the current thinking block, buffered then
    /// emitted whole.
    reasoning: String,
    /// The redaction chokepoint: every displayed string routes through it before
    /// it is shown (a no-op when off). When redacting, it also forces buffering.
    channel: Arc<RedactionChannel>,
}

impl TtySink {
    fn new(d: DisplayOpts, channel: Arc<RedactionChannel>) -> Self {
        // Redaction forces buffering: token-by-token streaming can't be safely
        // redacted (a sensitive token could split across two chunks).
        let stream = d.stream && !channel.is_on();
        TtySink {
            in_reasoning: false,
            wrote_answer: false,
            stream,
            quiet: d.quiet,
            show_thinking: !d.quiet && !d.no_thinking,
            show_tools: !d.quiet && !d.no_tools,
            color: stderr_color(),
            answer: String::new(),
            reasoning: String::new(),
            channel,
        }
    }
    /// Render `s` for display through the redaction chokepoint (a no-op when off).
    fn red(&self, s: &str) -> String {
        self.channel.render(s)
    }
    fn open_tag(&self) -> String {
        style::paint(Role::Dim, "[thinking]", self.color)
    }
    fn close_tag(&self) -> String {
        style::paint(Role::Dim, "[/thinking]", self.color)
    }
    /// Close the current thinking block (if any) before non-thinking output, so
    /// `[/thinking]` always precedes the answer / a tool line / a context line.
    fn end_reasoning(&mut self) {
        if self.stream {
            if self.in_reasoning {
                eprintln!("\n{}", self.close_tag());
                self.in_reasoning = false;
            }
        } else if !self.reasoning.is_empty() {
            // Buffered (no-stream or redacted): emit the whole block as one
            // `[thinking] … [/thinking]`, masked when redacting.
            let body = self.red(self.reasoning.trim_end());
            eprintln!("{}\n{}\n{}", self.open_tag(), body, self.close_tag());
            self.reasoning.clear();
        }
    }
    fn finish(&mut self) {
        self.end_reasoning();
        if !self.stream && !self.answer.is_empty() {
            // Buffered: emit the whole answer at once (masked when redacting).
            print!("{}", self.red(&self.answer));
        }
        if self.wrote_answer {
            println!();
        }
        let _ = std::io::stdout().flush();
    }
}

impl EventSink for TtySink {
    fn on_reasoning(&mut self, text: &str) {
        if !self.show_thinking {
            return;
        }
        if self.stream {
            // `stream` is false whenever redaction is on, so this live, unmasked
            // path only runs when there is nothing to redact.
            if !self.in_reasoning {
                eprintln!("{}", self.open_tag());
                self.in_reasoning = true;
            }
            eprint!("{text}");
            let _ = std::io::stderr().flush();
        } else {
            // No-stream or redacted: buffer; `end_reasoning` masks + emits whole.
            self.reasoning.push_str(text);
        }
    }
    fn on_content(&mut self, text: &str) {
        self.end_reasoning();
        self.wrote_answer = true;
        if self.stream {
            // Live, unmasked path — only reached when redaction is off (see above).
            print!("{text}");
            let _ = std::io::stdout().flush();
        } else {
            // No-stream or redacted: buffer; `finish` masks + emits whole.
            self.answer.push_str(text);
        }
    }
    fn on_tool_call(&mut self, name: &str, args: &str) {
        self.end_reasoning();
        if !self.show_tools {
            return;
        }
        // Mask before truncating, so a token clipped at the preview edge can't leak.
        let args = self.red(args);
        let body = format!("{name} {}", one_line(&args, 100));
        eprintln!("{}", style::line(Role::ToolCall, &body, self.color));
    }
    fn on_tool_result(&mut self, name: &str, result: &str, ok: bool) {
        if !self.show_tools {
            return;
        }
        // Mask before summarizing/truncating. Keep the activity log scannable:
        // summarize a large/multi-line result (size · lines) instead of splatting
        // it; show short output inline. A failure shows its (bounded) text — the
        // operator needs to see why.
        let result = self.red(result);
        let (role, body) = if ok {
            (Role::Ok, format!("{name}  {}", summarize_result(&result)))
        } else {
            (
                Role::Error,
                format!("{name} failed  {}", one_line(result.trim(), 200)),
            )
        };
        eprintln!("{}", style::line(role, &body, self.color));
    }
    fn on_blocked(&mut self, name: &str, reason: &str) {
        self.end_reasoning();
        // A gate block is a safety signal, shown unless fully quiet (not tied to
        // --no-tools, which only hides routine tool chatter).
        if self.quiet {
            return;
        }
        let body = format!("{name} blocked  {}", self.red(reason));
        eprintln!("{}", style::line(Role::Blocked, &body, self.color));
    }
    fn on_context(&mut self, used: u64, threshold: Option<u64>, window: u64) {
        self.end_reasoning();
        if self.quiet {
            return;
        }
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
        if self.quiet {
            return;
        }
        let body = format!(
            "[compacted] folded {folded} message(s) into a ~{}-token summary",
            fmt_tokens(summary_tokens)
        );
        eprintln!("{}", style::line(Role::Dim, &body, self.color));
    }
    fn on_trim(&mut self, dropped: usize) {
        self.end_reasoning();
        if self.quiet {
            return;
        }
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

/// A scannable one-line summary of a tool result for the activity log. Short,
/// single-line output is shown inline; anything larger collapses to `size · N
/// lines` so many tool calls don't flood the console. The full result still goes
/// to the model — this is only what the operator sees scroll by.
fn summarize_result(result: &str) -> String {
    let trimmed = result.trim();
    if trimmed.is_empty() {
        return "(no output)".to_string();
    }
    let lines = trimmed.lines().count();
    if lines <= 1 && trimmed.len() <= 120 {
        one_line(trimmed, 120)
    } else {
        format!("({} · {lines} lines)", fmt_bytes(trimmed.len()))
    }
}

/// Human-readable byte count: `512`→"512 B", `2048`→"2.0 KB", `3145728`→"3.0 MB".
fn fmt_bytes(n: usize) -> String {
    if n < 1024 {
        format!("{n} B")
    } else if n < 1024 * 1024 {
        format!("{:.1} KB", n as f64 / 1024.0)
    } else {
        format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarize_short_single_line_is_inline() {
        assert_eq!(summarize_result("a.rs b.rs c.rs"), "a.rs b.rs c.rs");
    }

    #[test]
    fn summarize_empty_is_labelled() {
        assert_eq!(summarize_result("   \n  "), "(no output)");
    }

    #[test]
    fn summarize_multiline_collapses_to_size_and_lines() {
        let out = "line1\nline2\nline3\nline4";
        let s = summarize_result(out);
        assert!(s.starts_with('('), "{s}");
        assert!(s.contains("4 lines"), "{s}");
        assert!(!s.contains("line2"), "large output must not splat: {s}");
    }

    #[test]
    fn summarize_long_single_line_collapses() {
        // A single very long line (no newlines) still collapses rather than
        // flooding the activity log.
        let out = "x".repeat(500);
        let s = summarize_result(&out);
        assert!(s.starts_with('('), "{s}");
        assert!(s.contains("1 lines"), "{s}");
    }

    #[test]
    fn fmt_bytes_scales() {
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(2048), "2.0 KB");
        assert_eq!(fmt_bytes(3 * 1024 * 1024), "3.0 MB");
    }

    fn opts(quiet: bool, no_thinking: bool, no_tools: bool) -> DisplayOpts {
        DisplayOpts {
            stream: true,
            quiet,
            no_thinking,
            no_tools,
        }
    }

    /// A redaction channel over `acme.com`, on or off, mask style.
    fn chan(on: bool) -> Arc<RedactionChannel> {
        Arc::new(RedactionChannel::new(
            redact::build_for(&["acme.com".to_string()], &[]),
            RedactStyle::Mask,
            on,
        ))
    }

    #[test]
    fn default_shows_thinking_and_tools() {
        let s = TtySink::new(opts(false, false, false), chan(false));
        assert!(s.show_thinking && s.show_tools && !s.quiet);
    }

    #[test]
    fn quiet_hides_both_channels() {
        let s = TtySink::new(opts(true, false, false), chan(false));
        assert!(!s.show_thinking && !s.show_tools && s.quiet);
    }

    #[test]
    fn no_thinking_keeps_tools_and_vice_versa() {
        let t = TtySink::new(opts(false, true, false), chan(false));
        assert!(!t.show_thinking && t.show_tools);
        let u = TtySink::new(opts(false, false, true), chan(false));
        assert!(u.show_thinking && !u.show_tools);
    }

    #[test]
    fn redaction_forces_buffering_but_off_streams() {
        // `opts` sets stream=true. An on channel must still force buffered output
        // (a token could leak split across stream chunks); an off channel streams.
        let on = TtySink::new(opts(false, false, false), chan(true));
        assert!(!on.stream, "redaction must force buffering");
        let off = TtySink::new(opts(false, false, false), chan(false));
        assert!(off.stream, "non-redacted runs still stream live");
    }

    #[test]
    fn red_masks_only_when_channel_on() {
        let on = TtySink::new(opts(false, false, false), chan(true));
        let out = on.red("fetch https://acme.com/login as admin@acme.com");
        assert!(!out.contains("acme.com"), "host/email leaked: {out}");
        assert!(!out.contains("http"), "url leaked: {out}");

        let off = TtySink::new(opts(false, false, false), chan(false));
        assert_eq!(off.red("https://acme.com"), "https://acme.com");
    }
}
