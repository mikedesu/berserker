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
use berserker::style::{self, Role};
use berserker::tools::edit::EditFileTool;
use berserker::tools::files::{ReadFileTool, WriteFileTool};
use berserker::tools::grep::GrepTool;
use berserker::tools::http::HttpFetchTool;
use berserker::tools::shell::ShellTool;
use berserker::tools::{ToolCtx, ToolRegistry};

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
    };
    let cfg = config::load(overrides)?;
    let provider = build_provider(&cfg)?;
    let stream = !cli.no_stream;

    match cli.command {
        Commands::Chat { prompt } => {
            tracing::info!(profile = cfg.profile.as_str(), model = %cfg.model, "chat");
            let outcome = stream_turn(&provider, &[Message::user(prompt)], stream).await?;
            report_usage(&cfg, outcome.usage);
        }
        Commands::Repl => run_repl(&provider, &cfg, stream).await?,
        Commands::Run { task } => run_agent(provider, &cfg, task, stream, cli.prompted).await?,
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

/// Run one agentic task: the model may call tools to accomplish it.
async fn run_agent(
    provider: OpenAiCompatible,
    cfg: &Config,
    task: String,
    stream: bool,
    prompted: bool,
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
        .with_approver(Box::new(StdinApprover));
    if prompted {
        agent = agent.with_protocol(ToolProtocol::Prompted);
    }

    let mut messages = vec![Message::user(task)];
    let mut sink = TtySink::new(stream);
    let outcome = agent.run(&mut messages, &mut sink).await?;
    sink.finish();

    if outcome.stop == StopReason::MaxSteps {
        eprintln!(
            "[stopped] reached the tool-step budget after {} steps",
            outcome.steps
        );
    }
    report_usage(cfg, Some(outcome.usage));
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
