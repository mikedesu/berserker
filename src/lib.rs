//! berserker — evildojo's from-scratch, provider-agnostic agent harness for
//! autonomous bug-bounty hunting and security research.
//!
//! This library owns the whole stack — the provider client, the agent loop, the
//! tool system, the authorization chokepoint, config, and cost accounting —
//! behind a thin `berserker` CLI (`src/main.rs`). It stays one crate with
//! modules until a boundary has earned a split into the `bsk-*` workspace crates
//! (see `CLAUDE.md` §3).

pub mod agent;
pub mod authorize;
pub mod autonomy;
pub mod config;
pub mod context;
pub mod context_state;
pub mod cred_broker;
pub mod diagnostics;
pub mod history;
pub mod hooks;
pub mod logging;
pub mod markdown;
pub mod memory;
pub mod mythos_chat;
pub mod pricing;
pub mod prompt;
pub mod provider;
pub mod redact;
pub mod sandbox;
pub mod schedule;
pub mod session;
pub mod skills;
pub mod slash;
pub mod style;
pub mod theme;
pub mod tools;
pub mod triage;
pub mod tui;
