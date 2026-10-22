//! berserker — evildojo autonomous bug-bounty harness.
//!
//! Phase 1: a provider abstraction with SSE streaming, named provider profiles,
//! retry/backoff, and a multi-turn REPL. Content streams to stdout; reasoning
//! and diagnostics go to stderr so the answer channel stays clean.

mod cli;
mod config;
mod pricing;
mod provider;

use std::io::Write as _;

use anyhow::{Context, Result};
use clap::Parser;
use futures_util::StreamExt;
use tokio::io::{AsyncBufReadExt, BufReader};
use tracing_subscriber::EnvFilter;

use crate::cli::{Cli, Commands};
use crate::config::{Config, Overrides};
use crate::provider::{Message, OpenAiCompatible, Provider, StreamEvent, Usage};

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
    };
    let cfg = config::load(overrides)?;
    let provider = build_provider(&cfg)?;

    match cli.command {
        Commands::Chat { prompt } => {
            tracing::info!(profile = cfg.profile.as_str(), model = %cfg.model, "chat (stream)");
            let outcome = stream_turn(&provider, &[Message::user(prompt)]).await?;
            report_usage(&cfg, outcome.usage);
        }
        Commands::Repl => run_repl(&provider, &cfg).await?,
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

/// Stream one completion to stdout (answer) / stderr (reasoning), cancellable
/// with Ctrl-C. Returns the accumulated content + usage.
async fn stream_turn(provider: &OpenAiCompatible, messages: &[Message]) -> Result<TurnOutcome> {
    let mut stream = provider
        .chat_stream(messages)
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
            item = stream.next() => match item {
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
                    let _ = write!(out, "{c}");
                    let _ = out.flush();
                }
                Some(Ok(StreamEvent::Usage(u))) => usage = Some(u),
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
    let _ = writeln!(out); // newline after the streamed answer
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
async fn run_repl(provider: &OpenAiCompatible, cfg: &Config) -> Result<()> {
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
        let outcome = stream_turn(provider, &history).await?;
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
