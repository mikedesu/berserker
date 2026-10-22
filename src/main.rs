//! berserker — evildojo autonomous bug-bounty harness.
//!
//! Phase 0: prove the provider contract end to end — load config, authenticate,
//! send one prompt to a DeepSeek (OpenAI-compatible) endpoint, print the reply.

mod cli;
mod config;
mod provider;

use anyhow::{Context, Result};
use clap::Parser;
use tracing_subscriber::EnvFilter;

use crate::cli::{Cli, Commands};
use crate::provider::{Message, Provider};

#[tokio::main]
async fn main() -> Result<()> {
    // Logs go to stderr so stdout stays clean for the model's output.
    // Control verbosity with BERSERKER_LOG (e.g. BERSERKER_LOG=info).
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_env("BERSERKER_LOG").unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();

    match cli.command {
        Commands::Chat { prompt } => {
            let cfg = config::load(cli.model, cli.base_url)?;
            let api_key = cfg.api_key.clone().context(
                "no API key found — set DEEPSEEK_API_KEY (or BERSERKER_API_KEY) in your environment",
            )?;
            tracing::info!(base_url = %cfg.base_url, model = %cfg.model, "chat (one-shot)");

            let provider = Provider::new(cfg.base_url, cfg.model, api_key);
            let (content, usage) = provider.chat_once(vec![Message::user(prompt)]).await?;

            println!("{content}");
            if let Some(u) = usage {
                eprintln!(
                    "\n[tokens] prompt={} completion={} total={}",
                    u.prompt_tokens, u.completion_tokens, u.total_tokens
                );
            }
        }
    }

    Ok(())
}
