//! Command-line surface. Kept deliberately small for Phase 0: one subcommand.

use clap::{Parser, Subcommand};

#[derive(Parser, Debug)]
#[command(
    name = "berserker",
    version,
    about = "evildojo autonomous bug-bounty harness (provider-agnostic, DeepSeek-first)"
)]
pub struct Cli {
    /// Override the model (otherwise: config file, then env, then default).
    #[arg(long, global = true)]
    pub model: Option<String>,

    /// Override the provider base URL (otherwise: config file, then env, then default).
    #[arg(long, global = true)]
    pub base_url: Option<String>,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Send a single prompt to the model and print the reply.
    Chat {
        /// The prompt to send.
        prompt: String,
    },
}
