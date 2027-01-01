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

use std::collections::HashSet;
use std::io::{IsTerminal, Write as _};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::io::{AsyncBufReadExt, BufReader};
use tracing_subscriber::EnvFilter;

use berserker::agent::{
    Agent, AgentError, CompactSignals, ContinuationReason, EventSink, RunOutcome, StopReason,
    ToolProtocol,
};
use berserker::authorize::{Approver, DenyingApprover, EngagementPolicy};
use berserker::autonomy::{self, Budget, BudgetHit, Terminal, Tracker};
use berserker::config::{self, Config, Overrides};
use berserker::context_state::WorldStateConfig;
use berserker::cred_broker::CredProxyServer;
use berserker::diagnostics::{
    self, CommandKind as DiagnosticCommand, Destination as DiagnosticDestination, ErrorKind,
    ErrorStage, StopKind as DiagnosticStop,
};
use berserker::logging::{LogSink, TeeSink};
use berserker::memory;
use berserker::pricing;
use berserker::provider::{
    AnyProvider, BridgeConfig, Message, MythosBridge, OpenAiCompatible, Profile, ReasoningReplay,
    Usage, llama, resolve_workspace_id,
};
use berserker::redact::{self, RedactStyle, RedactionChannel};
use berserker::sandbox::{self, WriteSandbox};
use berserker::schedule::{self, ScheduleArgs};
use berserker::session::{
    ParkedStatus, Recorder, Schedule, ScheduleStatus, SessionStatus, SpendLedger, SqliteRecorder,
    Store, current_utc_month,
};
use berserker::skills::{self, SkillMeta};
use berserker::style::{self, Role};
use berserker::tools::bbs::{BbsClient, BbsPostTool, BbsReadTool, BbsSearchTool, BbsVoteTool};
use berserker::tools::compact::{CompactTool, ContextUsageTool};
use berserker::tools::edit::EditFileTool;
use berserker::tools::files::{ReadFileTool, WriteFileTool};
use berserker::tools::grep::GrepTool;
use berserker::tools::history_notes::register_history_notes_tools;
use berserker::tools::http::{HttpFetchTool, RateDial, SetRateTool};
use berserker::tools::kiroku::{
    KirokuClient, discover_kiroku_bin, kiroku_note, kiroku_only_note, register_kiroku_tools,
    resolve_kiroku_agent_id, strip_kiroku_protocol,
};
use berserker::tools::park::ParkTool;
use berserker::tools::remember::RememberTool;
use berserker::tools::shell::ShellTool;
use berserker::tools::skill::SkillTool;
use berserker::tools::telegram::{
    GLOBAL_CHANNEL, Notifier, NotifyEvent, PollerGuard, TgClient, TgHistoryTool, TgNotifyTool,
    spawn_telegram_poller,
};
use berserker::tools::{ToolCtx, ToolRegistry};
use berserker::triage::{self, Verdict};
use uuid::Uuid;

use crate::cli::{Cli, Commands, PromptCmd, ScheduleCmd};

fn main() -> Result<()> {
    let result = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run());
    match &result {
        Ok(()) => diagnostics::finish(DiagnosticStop::Done),
        Err(_) => {
            diagnostics::emit_error(
                ErrorKind::Unknown,
                &[ErrorStage::Process, ErrorStage::Orchestrator],
            );
            diagnostics::finish(DiagnosticStop::Failed);
            if let Some(status) = diagnostics::status() {
                eprintln!("[debug] {}", status.startup_line());
            }
        }
    }
    result
}

async fn run() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_env("BERSERKER_LOG").unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    if let Some(command) = diagnostic_command(&cli.command) {
        let destination = if cli.no_debug_log {
            DiagnosticDestination::Disabled
        } else if let Some(path) = &cli.debug_log {
            DiagnosticDestination::Explicit(path.clone())
        } else {
            DiagnosticDestination::Automatic
        };
        let status = diagnostics::initialize(destination, command, cli.redacted)
            .context("initializing diagnostic journal")?;
        eprintln!("[debug] {}", status.startup_line());
    }
    let model_facing = diagnostic_command(&cli.command).is_some();
    // `--mythos` / `--deepseek` / `--llama` are sugar in one clap group with `--profile`
    // (mutually exclusive), so at most one of these is set.
    let profile = if cli.mythos {
        Some("mythos".to_string())
    } else if cli.deepseek {
        Some("deepseek".to_string())
    } else if cli.llama {
        Some("llama".to_string())
    } else {
        cli.profile.clone()
    };
    let overrides = Overrides {
        profile,
        model: cli.model.clone(),
        base_url: cli.base_url.clone(),
        max_cost_usd: cli.max_cost,
        effort: cli.effort.clone(),
        scope: cli.scope,
        bb_handle: cli.bb_handle,
        context_window: cli.context_window,
        compact_at: cli.compact_at,
        context_mode: cli.context_mode.clone(),
        compact_model: None,
        max_tool_rounds: cli.max_tool_rounds,
        tool_timeout_secs: cli.tool_timeout,
        rate: cli.rate,
        skills_dirs: cli.skills_dir,
        allow_write: cli.allow_write,
        slayer: cli.slayer,
        agent_bbs: cli.agent_bbs,
        bbs_user: cli.bbs_user,
        tg_channel: cli.tg_channel,
        tg_url: cli.tg_url,
        no_telegram: cli.no_telegram,
        tg_inbound: cli.tg_inbound,
        tg_poll: cli.tg_poll,
        no_project_context: cli.no_project_context,
        no_kiroku: cli.no_kiroku,
        kiroku_agent: cli.kiroku_agent,
        kiroku_only: cli.kiroku_only,
        no_hooks: cli.no_hooks,
        cred_proxy: cli.cred_proxy,
    };
    let mut cfg = config::load(overrides)?;
    if cfg.profile != Profile::Mythos && cli.max_cost.is_some() {
        anyhow::bail!("--max-cost applies only to --mythos (HTTP profiles have no cost cap)");
    }
    if !matches!(cfg.profile, Profile::Deepseek | Profile::Mythos) && cli.effort.is_some() {
        anyhow::bail!("--effort applies only to --deepseek or --mythos");
    }
    if model_facing {
        resolve_llama_config(&mut cfg).await?;
    }
    let stream = !cli.no_stream;

    // Install the active theme (Phase 6a) before anything renders or the redactor is built:
    // a built-in palette (`--theme`) overlaid with `<config>/theme.toml` role overrides,
    // fail-safe to the evildojo default. Drives the CLI sink, the TUI, and the mask glyph.
    style::init(berserker::theme::Theme::load(
        memory::config_dir().as_deref(),
        cli.theme.as_deref(),
    ));

    // Redacted livestream mode: the single chokepoint every display sink routes
    // through. Off = passes text through unchanged; on = masks/pseudonymizes
    // (the model + session store always keep full fidelity). The mask glyph comes from
    // the active theme (`redacted_glyph`), so `style::init` must run first.
    let channel = make_channel(
        cli.redacted,
        cli.redact_style.as_deref(),
        cli.redact_words.as_deref(),
        &cfg,
    )?;
    // Redacted mode hides [thinking] by default — reasoning is the leakiest surface for a
    // livestream — unless `--thinking` forces it; `--no-thinking` always hides. Built after
    // the channel so the redacted default can see `is_on()`.
    let display = DisplayOpts {
        stream,
        quiet: cli.quiet,
        no_thinking: cli.no_thinking || (channel.is_on() && !cli.thinking),
        no_tools: cli.no_tools,
    };

    // Startup banner (Phase 6b, from the active theme): shown for the interactive /
    // agentic entry points on a real terminal, suppressed for utility subcommands, piped
    // stderr, and `--quiet`. Skipped when the full-screen TUI will run — it renders the
    // banner in its conversation pane (`tui::run` → `push_banner`); a stderr copy here
    // would be restored "behind" the TUI on exit (double banner). So this stderr copy is
    // only for the plain paths (chat/repl, `--no-tui`, piped stdout).
    let use_tui = tui_will_render(&cli.command, cli.no_tui);
    if banner_wanted(&cli.command) && !cli.quiet && std::io::stderr().is_terminal() && !use_tui {
        for l in berserker::style::active().banner.lines() {
            eprintln!("{}", style::paint(Role::Dim, l, stderr_color()));
        }
    }

    // Bare `berserker` (no subcommand) ⇒ an interactive session: the full-screen TUI on a
    // terminal, or the plain REPL when piped / `--no-tui`. (clap errored before; running
    // the tool with no args should just start a chat.)
    let command = match cli.command {
        Some(c) => c,
        None => {
            let provider = build_provider(&cfg)?;
            // Auto-persist bare interactive sessions for Mythos, llama.cpp, and
            // DeepSeek so conversations survive exit, remain resumable, and feed
            // Kiroku transcript extraction cleanly.
            let persist = if should_auto_persist_interactive(cfg.profile) {
                let store = open_store()?;
                let id = create_interactive_session(&store, &cfg)?;
                if !display.quiet {
                    eprintln!(
                        "[session] {id} — resume with: {}",
                        resume_command_for(cfg.profile, &id)
                    );
                }
                Some((store, id, 0usize))
            } else {
                None
            };
            if use_tui {
                run_agent(
                    provider,
                    &cfg,
                    Vec::new(),
                    RunOpts {
                        display,
                        prompted: cli.prompted,
                        remember: !cli.no_remember,
                        read_only: cli.read_only,
                        channel: channel.clone(),
                        tui: true,
                        markdown: !cli.no_markdown,
                        log_path: cli.log.clone(),
                    },
                    persist,
                )
                .await?;
            } else {
                run_agent_repl(
                    provider,
                    &cfg,
                    Vec::new(),
                    RunOpts {
                        display,
                        prompted: cli.prompted,
                        remember: !cli.no_remember,
                        read_only: cli.read_only,
                        channel: channel.clone(),
                        tui: false,
                        markdown: false,
                        log_path: cli.log.clone(),
                    },
                    persist,
                )
                .await?;
            }
            return Ok(());
        }
    };

    match command {
        Commands::Chat { prompt } => {
            let provider = build_provider(&cfg)?;
            run_agent(
                provider,
                &cfg,
                vec![Message::user(prompt)],
                RunOpts {
                    display,
                    prompted: cli.prompted,
                    remember: !cli.no_remember,
                    read_only: cli.read_only,
                    channel: channel.clone(),
                    tui: false,
                    markdown: false,
                    log_path: cli.log.clone(),
                },
                None,
            )
            .await?;
        }
        Commands::Repl => {
            let provider = build_provider(&cfg)?;
            run_agent_repl(
                provider,
                &cfg,
                Vec::new(),
                RunOpts {
                    display,
                    prompted: cli.prompted,
                    remember: !cli.no_remember,
                    read_only: cli.read_only,
                    channel: channel.clone(),
                    tui: false,
                    markdown: false,
                    log_path: cli.log.clone(),
                },
                None,
            )
            .await?;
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
                    remember: !cli.no_remember,
                    read_only: cli.read_only,
                    channel: channel.clone(),
                    tui: !cli.no_tui,
                    markdown: !cli.no_markdown,
                    log_path: cli.log.clone(),
                },
                persist,
            )
            .await?;
        }
        Commands::Loop {
            task,
            interval,
            max_iterations,
            max_wall,
            deadline,
        } => {
            // Parse the budget before building the provider, so a bad duration /
            // timestamp fails without needing an API key.
            let budget = parse_loop_budget(max_iterations, max_wall, deadline)?;
            let provider = build_provider(&cfg)?;
            run_loop(
                provider,
                &cfg,
                task,
                LoopOpts {
                    budget,
                    interval,
                    display,
                    prompted: cli.prompted,
                    remember: !cli.no_remember,
                    read_only: cli.read_only,
                    channel: channel.clone(),
                    log_path: cli.log.clone(),
                    tui: !cli.no_tui,
                    markdown: !cli.no_markdown,
                },
            )
            .await?;
        }
        Commands::Hunt {
            goal,
            interval,
            max_iterations,
            max_wall,
            deadline,
        } => {
            // Parse the budget before building the provider, so a bad duration /
            // timestamp fails without needing an API key.
            let budget = parse_loop_budget(max_iterations, max_wall, deadline)?;
            let provider = build_provider(&cfg)?;
            run_hunt(
                provider,
                &cfg,
                goal,
                HuntOpts {
                    budget,
                    interval,
                    display,
                    prompted: cli.prompted,
                    remember: !cli.no_remember,
                    read_only: cli.read_only,
                    channel: channel.clone(),
                    log_path: cli.log.clone(),
                    tui: !cli.no_tui,
                    markdown: !cli.no_markdown,
                },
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
            resume_route(cfg.profile, &meta.profile, &id)?;
            let promoted = if store
                .mythos_chat_needs_promotion(&id)
                .context("checking legacy Mythos session state")?
            {
                store
                    .promote_mythos_chat(&id)
                    .context("promoting saved Mythos chat")?
            } else {
                false
            };
            if promoted && !display.quiet {
                eprintln!("[session] promoted legacy Mythos chat {id} to the full-tool agent path");
            }
            let mut messages = store.load_messages(&id).context("loading transcript")?;
            let persisted = messages.len();
            eprintln!(
                "[session] resuming {id} — {persisted} message(s), last step {}, status {}",
                meta.last_step,
                meta.status.as_str()
            );
            // Settle actions a prior autonomous run parked for this session (the
            // operator approves/dismisses each; the decision becomes a transcript
            // turn). These sit after `persisted`, so `run_agent` persists them.
            for turn in settle_parked_on_resume(&store, &id).await {
                messages.push(turn);
            }
            let has_instruction = instruction.is_some();
            if let Some(instr) = instruction {
                messages.push(Message::user(instr));
            }
            let provider = build_provider(&cfg)?;
            let opts = RunOpts {
                display,
                prompted: cli.prompted,
                remember: !cli.no_remember,
                read_only: cli.read_only,
                channel: channel.clone(),
                tui: !cli.no_tui,
                markdown: !cli.no_markdown,
                log_path: cli.log.clone(),
            };
            // With no instruction, resume is an interactive conversation. On a
            // terminal the normal TUI opens idle for a settled transcript; the
            // plain path needs its own full-agent REPL instead of issuing a
            // provider call against an already-completed exchange.
            if !use_tui && !has_instruction {
                run_agent_repl(provider, &cfg, messages, opts, Some((store, id, persisted)))
                    .await?;
            } else {
                run_agent(provider, &cfg, messages, opts, Some((store, id, persisted))).await?;
            }
        }
        Commands::Sessions => print_sessions(&open_store()?)?,
        Commands::Spend { session, all } => run_spend(session.as_deref(), all)?,
        Commands::Sandbox => print_sandbox(&cfg)?,
        Commands::Parked => print_parked(&open_store()?)?,
        Commands::Findings { session } => {
            print_findings(&open_store()?, session.as_deref(), &channel)?
        }
        Commands::Prompt { action } => run_prompt(action)?,
        Commands::Schedule { action } => match action {
            ScheduleCmd::Add {
                at,
                every,
                cron,
                hunt,
                loop_task,
                run_task,
                interval,
                max_iterations,
                max_wall,
                deadline,
            } => {
                schedule_add(
                    at,
                    every,
                    cron,
                    hunt,
                    loop_task,
                    run_task,
                    ScheduleArgs {
                        interval,
                        max_iterations,
                        max_wall,
                        deadline,
                    },
                )?;
            }
            ScheduleCmd::List => print_schedules(&open_store()?)?,
            ScheduleCmd::Rm { id } => schedule_rm(&id)?,
            ScheduleCmd::Run { tick } => {
                run_schedule_daemon(
                    &cfg,
                    ScheduleFire {
                        channel: channel.clone(),
                        display,
                        prompted: cli.prompted,
                        remember: !cli.no_remember,
                        read_only: cli.read_only,
                        markdown: !cli.no_markdown,
                    },
                    tick,
                )
                .await?;
            }
        },
    }

    Ok(())
}

/// Every resumable session now replays its committed SQLite transcript through
/// the ordinary full-tool agent. Legacy saved Mythos chats are promoted by the
/// caller after this provider-profile check.
fn resume_route(active: Profile, stored_profile: &str, id: &str) -> Result<()> {
    anyhow::ensure!(
        active.as_str() == stored_profile,
        "session {id} uses provider profile '{stored_profile}'; resume it with {}",
        if stored_profile == Profile::Mythos.as_str() {
            format!("`berserker --mythos resume {id}`")
        } else {
            format!("`berserker --profile {stored_profile} resume {id}`")
        }
    );
    Ok(())
}

fn should_auto_persist_interactive(profile: Profile) -> bool {
    matches!(
        profile,
        Profile::Mythos | Profile::Llama | Profile::Deepseek
    )
}

fn resume_command_for(profile: Profile, id: &str) -> String {
    match profile {
        Profile::Mythos => format!("berserker --mythos resume {id}"),
        Profile::Llama => format!("berserker --llama resume {id}"),
        Profile::Deepseek => format!("berserker resume {id}"),
        other => format!("berserker --profile {} resume {id}", other.as_str()),
    }
}

fn create_interactive_session(store: &Store, cfg: &Config) -> Result<String> {
    let id = Uuid::new_v4().to_string();
    store
        .create_session(&id, "Interactive chat", &cfg.model, cfg.profile.as_str())
        .context("creating interactive session")?;
    Ok(id)
}

/// The cap actually enforced this run: the smaller of the per-run cap and the
/// monthly remaining balance. `0`/`None` per-run means no per-run limit; a monthly
/// budget at or below zero refuses the run.
fn effective_cost_cap(per_run: f64, monthly: Option<f64>, month_spent: f64) -> Result<Option<f64>> {
    let mut cap = if per_run > 0.0 { Some(per_run) } else { None };
    if let Some(monthly) = monthly {
        let remaining = monthly - month_spent;
        if remaining <= 0.0 {
            anyhow::bail!(
                "monthly Mythos budget reached — ${month_spent:.2} of ${monthly:.2} \
                 this month; raise [provider] monthly_cap_usd to continue"
            );
        }
        cap = Some(cap.map_or(remaining, |run| run.min(remaining)));
    }
    Ok(cap)
}

/// Build the provider client, failing fast if a key is required but absent.
fn build_provider(cfg: &Config) -> Result<AnyProvider> {
    if cfg.profile == Profile::Mythos {
        return Ok(AnyProvider::Mythos(MythosBridge::new(
            mythos_bridge_config(cfg)?,
        )));
    }
    if cfg.api_key.is_none() && cfg.profile.requires_key() {
        let vars = cfg.profile.key_env_vars().join(" or ");
        anyhow::bail!(
            "no API key for profile '{}' — set {vars} (or BERSERKER_API_KEY)",
            cfg.profile.as_str()
        );
    }
    let provider =
        OpenAiCompatible::new(cfg.base_url.clone(), cfg.model.clone(), cfg.api_key.clone());
    let provider = match cfg.profile {
        Profile::Deepseek => provider.with_reasoning_effort(cfg.effort.clone()),
        Profile::Llama => provider
            .with_reasoning_replay_mode(ReasoningReplay::AfterLastUser)
            .with_preserve_tools_on_summary(true),
        _ => provider,
    };
    let provider = match open_store() {
        Ok(store) => provider.with_ledger(cfg.profile.as_str(), SpendLedger::new(store)),
        Err(e) => {
            tracing::debug!(error = %e, "spend ledger unavailable for HTTP profile");
            provider
        }
    };
    Ok(AnyProvider::OpenAi(provider))
}

/// Bind a llama.cpp process to the alias and context it reports at startup.
/// Explicit model/context settings are marked by `Config::resolve` and remain
/// authoritative; if both were explicit this is a normalization-only path.
async fn resolve_llama_config(cfg: &mut Config) -> Result<()> {
    if cfg.profile != Profile::Llama {
        return Ok(());
    }
    let runtime = llama::resolve_runtime(
        &cfg.base_url,
        &cfg.model,
        cfg.llama_discover_model,
        cfg.llama_discover_context_window,
        cfg.api_key.as_deref(),
    )
    .await?;
    cfg.base_url = runtime.base_url;
    if cfg.llama_discover_model {
        cfg.model = runtime.model;
        cfg.llama_discover_model = false;
    }
    if cfg.llama_discover_context_window {
        if let Some(context_window) = runtime.context_window {
            cfg.context_window = context_window;
        }
        cfg.llama_discover_context_window = false;
    }
    tracing::info!(
        model = %cfg.model,
        context_window = cfg.context_window,
        base_url = %cfg.base_url,
        "resolved llama-server runtime"
    );
    Ok(())
}

fn mythos_bridge_config(cfg: &Config) -> Result<BridgeConfig> {
    let workspace_id = resolve_workspace_id(cfg.workspace_id.as_deref());
    anyhow::ensure!(
        workspace_id.is_some(),
        "no Anthropic workspace id for Mythos — set [provider] workspace_id, \
         $ANTHROPIC_WORKSPACE_ID, or workspace_id in \
         ~/.config/anthropic/configs/default.json"
    );
    let ledger = match open_store() {
        Ok(store) => Some(SpendLedger::new(store)),
        Err(e) if cfg.monthly_cap_usd.is_some() => {
            return Err(e).context("opening the spend ledger for the monthly cap");
        }
        Err(e) => {
            eprintln!("[spend] ledger unavailable ({e}); this run will not be recorded");
            None
        }
    };
    let month_spent = ledger
        .as_ref()
        .and_then(|l| l.month_total(cfg.profile.as_str()).ok())
        .unwrap_or(0.0);
    let mut bridge = BridgeConfig::new(cfg.model.clone());
    bridge.workspace_id = workspace_id;
    bridge.max_budget_usd = effective_cost_cap(cfg.max_cost_usd, cfg.monthly_cap_usd, month_spent)?;
    bridge.effort = cfg.effort.clone();
    bridge.context_window = cfg.context_window;
    bridge.compact_at = cfg.compact_at;
    bridge.tool_timeout_secs = cfg.tool_timeout_secs;
    bridge.ledger = ledger;
    Ok(bridge)
}

/// Bind a scheduled firing to the scheduler's authoritative store. Calling this
/// for each job re-reads the monthly spend immediately before that fire.
fn mythos_bridge_config_for_store(cfg: &Config, store: &Store) -> Result<BridgeConfig> {
    let workspace_id = resolve_workspace_id(cfg.workspace_id.as_deref());
    anyhow::ensure!(
        workspace_id.is_some(),
        "no Anthropic workspace id for Mythos (configure provider.workspace_id)"
    );
    let ledger = Some(SpendLedger::new(store.clone()));
    let month_spent = ledger
        .as_ref()
        .and_then(|ledger| ledger.month_total(cfg.profile.as_str()).ok())
        .unwrap_or(0.0);
    let mut bridge = BridgeConfig::new(cfg.model.clone());
    bridge.workspace_id = workspace_id;
    bridge.max_budget_usd = effective_cost_cap(cfg.max_cost_usd, cfg.monthly_cap_usd, month_spent)?;
    bridge.effort = cfg.effort.clone();
    bridge.context_window = cfg.context_window;
    bridge.compact_at = cfg.compact_at;
    bridge.tool_timeout_secs = cfg.tool_timeout_secs;
    bridge.ledger = ledger;
    Ok(bridge)
}

fn build_provider_for_store(cfg: &Config, store: &Store) -> Result<AnyProvider> {
    if cfg.profile == Profile::Mythos {
        return Ok(AnyProvider::Mythos(MythosBridge::new(
            mythos_bridge_config_for_store(cfg, store)?,
        )));
    }
    if cfg.api_key.is_none() && cfg.profile.requires_key() {
        let vars = cfg.profile.key_env_vars().join(" or ");
        anyhow::bail!(
            "no API key for profile '{}' — set {vars} (or BERSERKER_API_KEY)",
            cfg.profile.as_str()
        );
    }
    let provider =
        OpenAiCompatible::new(cfg.base_url.clone(), cfg.model.clone(), cfg.api_key.clone());
    let provider = match cfg.profile {
        Profile::Deepseek => provider.with_reasoning_effort(cfg.effort.clone()),
        Profile::Llama => provider
            .with_reasoning_replay_mode(ReasoningReplay::AfterLastUser)
            .with_preserve_tools_on_summary(true),
        _ => provider,
    }
    .with_ledger(cfg.profile.as_str(), SpendLedger::new(store.clone()));
    Ok(AnyProvider::OpenAi(provider))
}

/// Whether the startup banner should show for this invocation: the interactive / agentic
/// entry points (bare, `chat`, `repl`, `run`, `loop`, `hunt`, `resume`), not the quiet
/// utility subcommands (`sessions`/`parked`/`findings`/`prompt`/`sandbox`).
fn banner_wanted(cmd: &Option<Commands>) -> bool {
    !matches!(
        cmd,
        Some(
            Commands::Sessions
                | Commands::Parked
                | Commands::Sandbox
                | Commands::Findings { .. }
                | Commands::Prompt { .. }
                | Commands::Schedule { .. }
                | Commands::Spend { .. }
        )
    )
}

/// Commands that can contact a model get a default-on diagnostic journal.
/// Read-only utility subcommands deliberately do not create one.
fn diagnostic_command(command: &Option<Commands>) -> Option<DiagnosticCommand> {
    match command {
        None => Some(DiagnosticCommand::Interactive),
        Some(Commands::Chat { .. }) => Some(DiagnosticCommand::Chat),
        Some(Commands::Repl) => Some(DiagnosticCommand::Repl),
        Some(Commands::Run { .. }) => Some(DiagnosticCommand::Run),
        Some(Commands::Loop { .. }) => Some(DiagnosticCommand::Loop),
        Some(Commands::Hunt { .. }) => Some(DiagnosticCommand::Hunt),
        Some(Commands::Resume { .. }) => Some(DiagnosticCommand::Resume),
        Some(Commands::Schedule {
            action: ScheduleCmd::Run { .. },
        }) => Some(DiagnosticCommand::ScheduleDaemon),
        Some(
            Commands::Sessions
            | Commands::Spend { .. }
            | Commands::Sandbox
            | Commands::Parked
            | Commands::Findings { .. }
            | Commands::Prompt { .. }
            | Commands::Schedule { .. },
        ) => None,
    }
}

/// Whether this invocation will run the full-screen TUI, which renders the startup
/// banner inside its own conversation pane. Used to suppress the pre-alt-screen stderr
/// banner for those runs — otherwise it shows twice: once in-pane, and again on the
/// main screen that `LeaveAlternateScreen` restores "behind" the TUI on exit. The TUI
/// commands are the bare session + run/resume/loop/hunt (not chat/repl, which stream
/// plainly and keep the stderr banner).
fn tui_will_render(command: &Option<Commands>, no_tui: bool) -> bool {
    let tui_capable = matches!(
        command,
        None | Some(
            Commands::Run { .. }
                | Commands::Resume { .. }
                | Commands::Loop { .. }
                | Commands::Hunt { .. }
        )
    );
    tui_capable && !no_tui && std::io::stdout().is_terminal()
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
    // The mask glyph is themeable (`[theme].redacted_glyph`; the 4d `x` seam) — the active
    // theme is installed before this is called.
    let redactor = redact::build_for(&cfg.scope, &words)
        .with_glyph(&berserker::style::active().redacted_glyph);
    cfg.cred_broker.register_with_redactor(&redactor);
    Ok(Arc::new(RedactionChannel::new(redactor, style, redacted)))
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

/// Plain interactive driver over the same full [`Agent`] used by `run`, the TUI,
/// and autonomy. It owns stdin between turns, so out-of-workspace `Ask` decisions
/// use the denying approver; in-workspace writes remain silent and fully enabled.
async fn run_agent_repl(
    provider: AnyProvider,
    cfg: &Config,
    mut messages: Vec<Message>,
    opts: RunOpts,
    persist: Option<(Store, String, usize)>,
) -> Result<()> {
    let RunOpts {
        display,
        prompted,
        remember,
        read_only,
        channel,
        tui: _,
        markdown: _,
        log_path,
    } = opts;
    tracing::info!(profile = cfg.profile.as_str(), model = %cfg.model, "repl (agentic)");
    let cost_cap_usd = provider.cost_cap_usd();
    let discovered = discover_skills(cfg);
    let telegram = connect_telegram(cfg).await;
    let notifier = Notifier::new(telegram.clone(), "repl");
    if let Some((_, id, _)) = &persist {
        provider.set_session_id(id);
    }
    let fresh_session = persist
        .as_ref()
        .is_none_or(|(_, _, persisted)| *persisted == 0);
    let (mut agent, _) = build_agent(
        provider,
        cfg,
        AgentBuild {
            prompted,
            remember,
            read_only,
            stdin_approval: false,
            approver: None,
            loop_note: None,
            park: None,
            session: persist
                .as_ref()
                .map(|(store, id, _)| (store.clone(), id.clone())),
            skills: discovered,
            telegram,
            fresh_session,
        },
    )?;

    let mut recorder: Option<Arc<dyn Recorder>> = None;
    if let Some((store, id, persisted)) = &persist {
        for (seq, message) in messages.iter().enumerate().skip(*persisted) {
            store
                .append_message(id, seq as i64, message)
                .with_context(|| format!("persisting seed message {seq}"))?;
        }
        store
            .set_status(id, SessionStatus::Running)
            .context("marking session running")?;
        let sqlite: Arc<dyn Recorder> = Arc::new(SqliteRecorder::new(
            store.clone(),
            id.clone(),
            messages.len() as i64,
        ));
        agent = agent.with_recorder(sqlite.clone());
        recorder = Some(sqlite);
        agent = agent.restore_from_store(store, id, &messages);
        if let Err(error) = store.snapshot_body(&effective_body(), None) {
            tracing::warn!(error = %error, "failed to snapshot prompt body");
        }
    }

    for message in &messages {
        if message.role == "user"
            && let Some(content) = message.content.as_deref()
        {
            channel.note_operator_input(content);
        }
    }
    let mut log = match &log_path {
        Some(path) => Some(LogSink::open(path, channel.clone(), &cfg.model)?),
        None => None,
    };
    if let Some(log) = log.as_mut() {
        log_diagnostic_status(log);
    }
    if !display.quiet {
        eprintln!(
            "berserker repl — profile={} model={}. Full tools enabled{}. {}. /exit or Ctrl-D to quit, /reset to clear.",
            cfg.profile.as_str(),
            cfg.model,
            if read_only {
                " (read-only override)"
            } else {
                ""
            },
            berserker::agent::tool_round_budget_line(cfg.max_tool_rounds),
        );
    }

    // A crash may leave a user/tool turn unanswered. Settle that boundary before
    // asking for more input; a completed assistant exchange opens idle.
    let mut pending_turn = messages
        .last()
        .is_some_and(|message| message.role != "assistant");
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        if pending_turn {
            pending_turn = false;
            diagnostics::begin_phase(berserker::diagnostics::Phase::Work, None);
            let mut sink = TtySink::new(display, channel.clone()).with_notifier(notifier.clone());
            let outcome = if let Some(log) = log.as_mut() {
                let mut tee = TeeSink {
                    display: &mut sink,
                    log,
                };
                tokio::select! {
                    result = agent.run(&mut messages, &mut tee) => Some(result),
                    _ = tokio::signal::ctrl_c() => None,
                }
            } else {
                tokio::select! {
                    result = agent.run(&mut messages, &mut sink) => Some(result),
                    _ = tokio::signal::ctrl_c() => None,
                }
            };
            sink.finish();
            let outcome = match outcome {
                Some(Ok(outcome)) => outcome,
                Some(Err(error)) => {
                    diagnostics::emit_error(
                        ErrorKind::Agent,
                        &[
                            ErrorStage::Orchestrator,
                            ErrorStage::Agent,
                            ErrorStage::Provider,
                        ],
                    );
                    if let Some(log) = log.as_mut() {
                        log.log_harness_note(&format!("turn failed: {error}"));
                        log.flush_turn();
                    }
                    return Err(error.into());
                }
                None => {
                    let handoff =
                        settle_cancelled_agent(&agent, log.as_mut(), "interactive turn").await;
                    diagnostics::emit(
                        berserker::diagnostics::EventKind::Cancellation,
                        berserker::diagnostics::Fields::new().with_stop(DiagnosticStop::Cancelled),
                    );
                    if let Some(log) = log.as_mut() {
                        if handoff.usage.total_tokens > 0 {
                            log.log_tokens(&handoff.usage, &cfg.model);
                        }
                        log.log_harness_note("turn cancelled by operator");
                        log.flush_turn();
                    }
                    if !display.quiet {
                        eprintln!("[cancelled]");
                    }
                    continue;
                }
            };
            if let Some(log) = log.as_mut() {
                log.log_tokens(&outcome.usage, &cfg.model);
                log.flush_turn();
            }
            if let Some((store, id, _)) = &persist {
                let status = session_status(outcome.stop);
                store
                    .set_status(id, status)
                    .context("finalizing session status")?;
                store
                    .set_last_step(id, outcome.steps as i64)
                    .context("finalizing session step")?;
            }
            report_agent_stop(&outcome, cost_cap_usd, &notifier).await;
            if !display.quiet {
                report_usage(cfg, Some(outcome.usage));
            }
        }

        if !display.quiet {
            eprint!("\nberserker> ");
            let _ = std::io::stderr().flush();
        }
        let Some(line) = lines.next_line().await? else {
            if !display.quiet {
                eprintln!();
            }
            break;
        };
        let input = line.trim();
        match input {
            "" => continue,
            "/exit" | "/quit" => break,
            "/reset" | "/clear" => {
                messages.clear();
                if !display.quiet {
                    eprintln!("[history cleared for this process]");
                }
                continue;
            }
            "/login" => {
                if !display.quiet {
                    eprintln!("{}", berserker::slash::LOGIN_GUIDANCE);
                }
                continue;
            }
            _ => {}
        }
        channel.note_operator_input(input);
        if let Some(log) = log.as_mut() {
            log.log_user(input);
        }
        let message = Message::user(input.to_owned());
        if let Some(recorder) = &recorder {
            recorder.on_message(&message);
        }
        messages.push(message);
        pending_turn = true;
    }
    agent.fire_session_end().await;
    if let Some((_, id, _)) = &persist
        && !display.quiet
    {
        eprintln!(
            "[session] {id} saved — resume with: {}",
            resume_command_for(cfg.profile, id)
        );
    }
    Ok(())
}

fn session_status(stop: StopReason) -> SessionStatus {
    match stop {
        StopReason::Done => SessionStatus::Done,
        StopReason::MaxSteps => SessionStatus::MaxSteps,
        StopReason::CostCap => SessionStatus::CostCap,
        StopReason::Refused => SessionStatus::Refused,
        StopReason::AuthRequired => SessionStatus::AuthRequired,
    }
}

async fn report_agent_stop(outcome: &RunOutcome, cost_cap_usd: Option<f64>, notifier: &Notifier) {
    match outcome.stop {
        StopReason::MaxSteps => eprintln!(
            "[stopped] reached the tool-round budget after {} round(s)",
            outcome.steps
        ),
        StopReason::CostCap => {
            let reason = cost_stop_line(outcome.cost_usd, cost_cap_usd);
            eprintln!("{reason}");
            notifier
                .send(NotifyEvent::Ended {
                    reason,
                    findings: 0,
                })
                .await;
        }
        StopReason::Refused => {
            let reason = refusal_stop_line(outcome.refusal.as_deref());
            eprintln!("{reason}");
            notifier
                .send(NotifyEvent::Ended {
                    reason,
                    findings: 0,
                })
                .await;
        }
        StopReason::AuthRequired => eprintln!(
            "[stopped] Mythos authentication required — run `bsk-mythos-auth` for the isolated profile, or `claude auth login --console` for the same CLAUDE_CONFIG_DIR, then retry"
        ),
        StopReason::Done => {}
    }
}

/// Run one agentic task: the model may call tools to accomplish it. `messages` is
/// the starting transcript (a fresh task, or a resumed session's history). When
/// `persist` is `Some((store, id, persisted))`, the run is saved: any seed
/// messages past `persisted` are written, then a recorder persists every message
/// and checkpoint, and the final status is recorded.
async fn run_agent(
    provider: AnyProvider,
    cfg: &Config,
    mut messages: Vec<Message>,
    opts: RunOpts,
    persist: Option<(Store, String, usize)>,
) -> Result<()> {
    let RunOpts {
        display,
        prompted,
        remember,
        read_only,
        channel,
        tui,
        markdown,
        log_path,
    } = opts;
    tracing::info!(profile = cfg.profile.as_str(), model = %cfg.model, "run (agentic)");
    let cost_cap_usd = provider.cost_cap_usd();

    // Session log (`--log`): a redacted plain-text transcript teed alongside the
    // live display. Opened fail-fast (an explicit --log that can't be created is a
    // hard error, before any model call); the current task (last user turn) is
    // logged up front, matching what the display shows as the seed.
    let mut log = match &log_path {
        Some(p) => Some(LogSink::open(p, channel.clone(), &cfg.model)?),
        None => None,
    };
    if let Some(log) = log.as_mut() {
        log_diagnostic_status(log);
    }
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

    // Decide the display mode up front: plain output owns stdin directly, while an
    // interactive TUI receives a code-owned approval channel below.
    let use_tui = tui && std::io::stdout().is_terminal();
    if !use_tui && !display.quiet {
        eprintln!(
            "[agent] {}",
            berserker::agent::tool_round_budget_line(cfg.max_tool_rounds)
        );
    }
    // Discover skills once; share them with the agent (the `skill` tool) and the TUI
    // (the slash-command palette lists the same set).
    let discovered = discover_skills(cfg);
    let telegram = connect_telegram(cfg).await;
    let run_notifier = Notifier::new(telegram.clone(), "run");
    if let Some((_, id, _)) = &persist {
        provider.set_session_id(id);
    }
    // Background Telegram poller (5g-iii/iv, opt-in), only under the interactive TUI — its
    // idle wait is where an operator message gets injected; a plain one-shot run has no
    // such seam.
    let (tg_inbound, _tg_poller, tg_startup_note) = if use_tui {
        spawn_inbound_poller(cfg, &telegram).await
    } else {
        (None, None, None)
    };
    let (tui_approver, tui_approvals) = if use_tui {
        let (approver, approvals) = berserker::tui::approval_channel();
        (
            Some(Box::new(approver) as Box<dyn Approver>),
            Some(approvals),
        )
    } else {
        (None, None)
    };
    let fresh_session = persist
        .as_ref()
        .is_none_or(|(_, _, persisted)| *persisted == 0);
    let (mut agent, project_note) = build_agent(
        provider,
        cfg,
        AgentBuild {
            prompted,
            remember,
            read_only,
            stdin_approval: !use_tui,
            approver: tui_approver,
            loop_note: None,
            park: None, // interactive run/resume: operator present, no PARK handoff
            session: persist
                .as_ref()
                .map(|(store, id, _)| (store.clone(), id.clone())),
            skills: discovered.clone(),
            telegram,
            fresh_session,
        },
    )?;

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
        // Resume an existing rotated window or summary fold from SQLite.
        agent = agent.restore_from_store(store, id, &messages);
    }

    // Default to the full-screen TUI for the agentic loop, but fall back to the
    // plain streaming sink when stdout is not a terminal (pipes/redirects stay
    // clean + capturable). Redacted mode now uses the TUI too (Slice 4d): the
    // whole surface masks via the shared `channel`, so there is no full-fidelity
    // frame to leak — the `--no-tui`/non-TTY path keeps the redacting CLI sink.
    // (`use_tui` was computed above, where it also selected the approver.)
    if use_tui {
        // The TUI is multi-turn: it runs the initial task, then takes typed
        // follow-ups until the operator quits. It returns a summary across turns.
        let summary = berserker::tui::run(
            &agent,
            &mut messages,
            berserker::tui::TuiConfig {
                recorder: turn_recorder,
                approvals: tui_approvals,
                markdown,
                show_thinking: !display.no_thinking,
                show_tools: !display.no_tools,
                channel: channel.clone(),
                model: cfg.model.clone(),
                provider_reports_cost: cfg.profile == Profile::Mythos,
                log,
                auto: None,
                allow_automation: true,
                skills: discovered,
                // Interactive run/resume has no autonomy lifecycle, so no code-driven
                // pushes — but the `tg_*` tools (if telegram is live) still work.
                notifier: run_notifier.clone(),
                tg_inbound,
                tg_startup_note,
                history_path: input_history_path(),
                project_context_note: project_note,
                schedule_store: open_store().ok(),
            },
        )
        .await?;
        if let Some((store, id, _)) = &persist {
            if let Some(stop) = summary.last_stop {
                let status = match stop {
                    StopReason::Done => SessionStatus::Done,
                    StopReason::MaxSteps => SessionStatus::MaxSteps,
                    StopReason::CostCap => SessionStatus::CostCap,
                    StopReason::Refused => SessionStatus::Refused,
                    StopReason::AuthRequired => SessionStatus::AuthRequired,
                };
                store
                    .set_status(id, status)
                    .context("finalizing session status")?;
            }
            eprintln!(
                "[session] {id} saved — resume with: {}",
                resume_command_for(cfg.profile, id)
            );
        }
        if summary.last_stop == Some(StopReason::MaxSteps) {
            eprintln!("[stopped] a turn reached the tool-round budget");
        }
        if summary.last_stop == Some(StopReason::CostCap) {
            let reason = cost_stop_line(summary.cost_usd, cost_cap_usd);
            eprintln!("{reason}");
            run_notifier
                .send(NotifyEvent::Ended {
                    reason,
                    findings: 0,
                })
                .await;
        }
        if summary.last_stop == Some(StopReason::Refused) {
            let reason = refusal_stop_line(summary.refusal.as_deref());
            eprintln!("{reason}");
            run_notifier
                .send(NotifyEvent::Ended {
                    reason,
                    findings: 0,
                })
                .await;
        }
        if summary.last_stop == Some(StopReason::AuthRequired) {
            eprintln!(
                "[stopped] Mythos authentication required — run `bsk-mythos-auth` for the isolated profile, or `claude auth login --console` for the same CLAUDE_CONFIG_DIR, then retry"
            );
        }
        agent.fire_session_end().await;
        report_usage(cfg, Some(summary.usage));
        return Ok(());
    }

    diagnostics::begin_phase(berserker::diagnostics::Phase::Work, None);
    let mut sink = TtySink::new(display, channel).with_notifier(run_notifier.clone());
    // Tee the loop through the log when one is open (so the plain CLI sink and the
    // transcript get the same events); otherwise drive the display sink directly.
    let result = match log.as_mut() {
        Some(l) => {
            let mut tee = TeeSink {
                display: &mut sink,
                log: l,
            };
            agent.run(&mut messages, &mut tee).await
        }
        None => agent.run(&mut messages, &mut sink).await,
    };
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(error) => {
            sink.finish();
            diagnostics::emit_error(
                ErrorKind::Agent,
                &[
                    ErrorStage::Orchestrator,
                    ErrorStage::Agent,
                    ErrorStage::Provider,
                ],
            );
            if let Some(log) = log.as_mut() {
                log.log_harness_note(&format!("turn failed: {error}"));
                log.flush_turn();
            }
            return Err(error.into());
        }
    };
    sink.finish();
    if let Some(l) = log.as_mut() {
        l.log_tokens(&outcome.usage, &cfg.model);
        l.flush_turn();
    }

    if let Some((store, id, _)) = &persist {
        let status = session_status(outcome.stop);
        store
            .set_status(id, status)
            .context("finalizing session status")?;
        store
            .set_last_step(id, outcome.steps as i64)
            .context("finalizing session step")?;
    }

    report_agent_stop(&outcome, cost_cap_usd, &run_notifier).await;
    agent.fire_session_end().await;
    if let Some((_, id, _)) = &persist {
        eprintln!(
            "[session] {id} saved — resume with: {}",
            resume_command_for(cfg.profile, id)
        );
    }
    report_usage(cfg, Some(outcome.usage));
    Ok(())
}

/// The knobs `build_agent` needs beyond the provider + config. Bundled so the call
/// stays within clippy's argument-count bar as Phase 5 adds more.
struct AgentBuild {
    prompted: bool,
    remember: bool,
    /// Drop the file-writing tools (write_file / edit_file, and `remember`).
    read_only: bool,
    /// Use the interactive stdin approver when no code-owned UI approver is supplied.
    stdin_approval: bool,
    /// Optional code-owned UI approver. Interactive TUI run/resume supplies one;
    /// autonomous TUI modes leave it absent and remain fail-closed.
    approver: Option<Box<dyn Approver>>,
    /// Optional run-mode system-prompt note (loop mode); `None` for a plain `run`.
    loop_note: Option<String>,
    /// Session context for the `park` tool, set **only** in the unattended autonomy
    /// modes (`hunt`/`loop`). When present, the `park` tool is registered and the
    /// engagement policy's outward-action gate (autonomous VPN/region change) is on;
    /// `None` for interactive `run`/`resume`, where the operator is present.
    park: Option<ParkContext>,
    /// Active persisted `(store, session_id)` for session-scoped `history_*` and
    /// `note_*` tools (`None` for unpersisted one-shot invocations).
    session: Option<(Store, String)>,
    /// Discovered SKILL.md skills (see [`discover_skills`]). When non-empty the
    /// `skill` meta-tool is registered. Discovered once per run by the caller and
    /// shared with the TUI (so the slash-command palette lists the same skills).
    skills: Vec<SkillMeta>,
    /// Live Telegram relay client (see [`connect_telegram`]). `Some` ⇒ the `tg_*`
    /// operator-channel tools are registered and the telegram note is appended; `None`
    /// ⇒ Telegram is disabled or the relay was unreachable at startup.
    telegram: Option<Arc<TgClient>>,
    /// True for a brand-new session (zero persisted prior turns), false when resuming
    /// an existing transcript. Controls whether the workspace note includes the
    /// cold-start fresh-session grounding line.
    fresh_session: bool,
}

/// What the `park` tool needs: the session store + the session id it records
/// parked items against. Its presence also switches on the outward-action gate.
struct ParkContext {
    store: Store,
    session_id: String,
}

/// Discover SKILL.md skills from the configured dirs (`--skills-dir` /
/// `$BERSERKER_SKILLS_DIR` / `[skills].dirs`), once per run. Warns if dirs are
/// configured but nothing is found. Empty when no dirs are set. Shared between the
/// agent (the `skill` tool) and the TUI (the slash-command palette).
fn discover_skills(cfg: &Config) -> Vec<SkillMeta> {
    if cfg.skills_dirs.is_empty() {
        return Vec::new();
    }
    let found = skills::discover(&cfg.skills_dirs);
    if found.is_empty() {
        eprintln!(
            "[skills] no SKILL.md skills found under the configured dir(s): {}",
            cfg.skills_dirs
                .iter()
                .map(|d| d.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    found
}

/// Build + probe the Telegram relay client when Telegram is active (default-on unless
/// `--no-telegram` / `[telegram].enabled = false`). Returns `Some` **only** if the relay
/// answers `/health`, so default-on stays quiet when the relay is not running: a bad
/// channel/URL or an unreachable relay logs and returns `None` (never fatal). Also
/// ensures berserker's channel exists. Called once per agentic run by each orchestrator.
async fn connect_telegram(cfg: &Config) -> Option<Arc<TgClient>> {
    let tc = cfg.telegram.as_ref()?;
    let client = match TgClient::new(&tc.url, tc.channel.clone(), cfg.rate) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            eprintln!("[telegram] disabled: {e}");
            return None;
        }
    };
    if let Err(e) = client.health().await {
        tracing::info!(url = client.base_url(), error = %e, "telegram relay not reachable; skipping");
        return None;
    }
    if let Err(e) = client.ensure_channel().await {
        eprintln!(
            "[telegram] could not ensure channel '{}': {e}",
            client.channel()
        );
        return None;
    }
    tracing::info!(
        url = client.base_url(),
        channel = client.channel(),
        "telegram relay connected"
    );
    Some(client)
}

/// Spawn the background Telegram inbound poller (5g-iii/iv) — **opt-in** (`--tg-inbound` /
/// `--tg-poll` / `[telegram].inbound`): when enabled and the relay is live, first
/// **discard the stale backlog** (so a prior session's / offline queue is not replayed as
/// live steering — only messages sent during this run inject), then poll every
/// `[telegram].poll_secs` and forward operator messages over the returned channel, which
/// the orchestrators inject at a turn boundary — **separate from the agent loop**, no new
/// mode. Returns `(None, None, None)` when inbound is off / Telegram is off. The third
/// element is a one-line startup note to surface (names the channel + poll interval + any
/// discarded count) so the enabled poller is never silent. The guard aborts the task when
/// dropped (run end).
async fn spawn_inbound_poller(
    cfg: &Config,
    client: &Option<Arc<TgClient>>,
) -> (
    Option<tokio::sync::mpsc::UnboundedReceiver<String>>,
    Option<PollerGuard>,
    Option<String>,
) {
    let (Some(c), Some(tc)) = (client, cfg.telegram.as_ref()) else {
        return (None, None, None);
    };
    if !tc.inbound {
        return (None, None, None);
    }
    // Poll the agent's own channel AND the relay's catch-all `global` (operator request
    // 2026-10-28): un-prefixed Telegram messages land on `global`, so the operator need
    // not remember the `berserker:` prefix. Deduped (if the channel already IS global).
    let channels = inbound_channels(c.channel());
    // Drain + discard each channel's queued backlog before the live poll begins (they stay
    // in the relay `/history`). Best-effort per channel.
    let discarded = c.discard_stale(&channels).await;
    let (rx, guard) = spawn_telegram_poller(
        c.clone(),
        channels.clone(),
        Duration::from_secs(tc.poll_secs),
    );
    let mut note = format!(
        "[telegram] inbound steering ON · channels {} · poll {}s",
        channels.join(", "),
        tc.poll_secs
    );
    if discarded > 0 {
        note.push_str(&format!(" · discarded {discarded} stale queued message(s)"));
    }
    (Some(rx), Some(guard), Some(note))
}

/// The channels the inbound poller drains: the agent's own channel plus the relay's
/// catch-all [`GLOBAL_CHANNEL`] (so un-prefixed Telegram messages still reach the agent).
/// Deduped, own channel first. Pure/testable.
fn inbound_channels(own: &str) -> Vec<String> {
    let mut chans = vec![own.to_string()];
    if own != GLOBAL_CHANNEL {
        chans.push(GLOBAL_CHANNEL.to_string());
    }
    chans
}

/// Fold any operator messages the background Telegram poller (5g-iii) queued into
/// `messages` as user turns (recorded), before the next iteration runs. Content reaches
/// the model at full fidelity; only a count is echoed, so nothing leaks under `--redacted`.
fn fold_telegram_inbound(
    tg_inbound: &mut Option<tokio::sync::mpsc::UnboundedReceiver<String>>,
    messages: &mut Vec<Message>,
    recorder: &dyn Recorder,
) {
    let Some(rx) = tg_inbound.as_mut() else {
        return;
    };
    let mut n = 0;
    while let Ok(text) = rx.try_recv() {
        // Tag the provenance so the agent replies over Telegram (the operator is remote),
        // not just inside the loop transcript.
        let m = Message::user(autonomy::wrap_telegram_inbound(&text));
        recorder.on_message(&m);
        messages.push(m);
        n += 1;
    }
    if n > 0 {
        eprintln!(
            "{}",
            style::line(
                Role::Prompt,
                &format!("[telegram] folded in {n} operator message(s)"),
                stderr_color()
            )
        );
    }
}

/// Build the agent for an agentic run or loop: the provider + the built-in tool
/// registry + the engagement policy + context budgeting + the layered system prompt
/// (BERSERKER.md body + memory, read fresh, + an optional run-mode note). Shared by
/// `run_agent` (interactive / TUI) and `run_loop` (unattended autonomy) so both get
/// an identical build; the caller attaches the recorder and any fold state.
/// Build the agent for a run. Returns the agent and an optional one-line
/// project-context note (the loaded working-dir files) for the caller to surface in
/// the TUI conversation pane; `None` when no project context was loaded.
fn build_agent(
    provider: AnyProvider,
    cfg: &Config,
    build: AgentBuild,
) -> Result<(Agent<AnyProvider>, Option<String>)> {
    let AgentBuild {
        prompted,
        remember,
        read_only,
        stdin_approval,
        approver,
        loop_note,
        park,
        session,
        skills,
        telegram,
        fresh_session,
    } = build;
    // Resolve the workspace + writable area up front: the shell sandbox (below) and
    // the engagement policy share them. `workdir` is the canonicalized cwd.
    let workdir = std::env::current_dir()
        .context("resolving the working directory")?
        .canonicalize()
        .context("canonicalizing the working directory")?;
    let allow_roots = sandbox::resolve_allow_roots(&workdir, &cfg.allow_write);
    let temp_roots = sandbox::default_temp_roots();
    // Shell write confinement (default mode): Landlock (Linux) or Seatbelt (macOS)
    // confines the shell child's writes to the writable area (project + --allow-write
    // + temp), kernel-enforced — airtight where the 5i parser leaks. Off under
    // --slayer; off with a warning when no kernel sandbox is available (then the
    // authorization parser is the best-effort fallback). Reads are never restricted.
    // Under `--kiroku-only`, `shell` is not registered at all, so no sandbox is needed.
    let shell_sandbox = if cfg.kiroku_only || cfg.slayer {
        None
    } else if sandbox::kernel_sandbox_available() {
        Some(WriteSandbox::new(&workdir, &allow_roots, &temp_roots))
    } else {
        eprintln!(
            "[sandbox] kernel write sandbox unavailable — shell writes fall back to the \
             best-effort parser (not kernel-enforced); reads unaffected."
        );
        None
    };
    let shell_sandbox_active = shell_sandbox.is_some();
    let mut registry = ToolRegistry::new();
    let block_outward = !cfg.kiroku_only && park.is_some();
    let rate_dial = (!cfg.kiroku_only).then(|| RateDial::new(cfg.rate));
    if !cfg.kiroku_only {
        let cred_proxy = if cfg.cred_proxy {
            Some(Arc::new(
                CredProxyServer::start_sync(cfg.cred_broker.clone())
                    .context("starting --cred-proxy loopback HTTP proxy")?,
            ))
        } else {
            None
        };
        registry.register(Arc::new(
            ShellTool::new(shell_sandbox).with_cred_broker(cfg.cred_broker.clone(), cred_proxy),
        ));
        registry.register(Arc::new(ReadFileTool));
        // Read-only mode drops the file-writing tools (observation / monitoring loops).
        // `shell` stays and can still write via redirects — a documented gap.
        if !read_only {
            registry.register(Arc::new(WriteFileTool));
            registry.register(Arc::new(EditFileTool));
        }
        registry.register(Arc::new(GrepTool));
        // A shared, mutable pacing dial: `http_fetch` reads it on each request; under
        // `--slayer` the `set_rate` tool (below) lets the agent retune it mid-run.
        let dial = rate_dial
            .clone()
            .expect("rate_dial present when !kiroku_only");
        registry.register(Arc::new(
            HttpFetchTool::new(cfg.bb_header.clone(), cfg.bb_handle.clone(), dial.clone())
                .with_cred_broker(cfg.cred_broker.clone()),
        ));
        // Rate self-control (slayer only): the agent may raise/lower its own per-host
        // pacing (no hard cap — judgment-based). Off without `--slayer` (fixed `--rate`).
        if cfg.slayer {
            registry.register(Arc::new(SetRateTool::new(dial)));
        }
        // `remember` is on by default (persist facts to the memory layer across runs);
        // `--no-remember` opts out, and read-only disables it (the memory write is a
        // write). Both skips are quiet — it is a default now, not an explicit request.
        if remember && !read_only {
            match memory::memory_dir() {
                Some(dir) => registry.register(Arc::new(RememberTool::new(dir))),
                None => tracing::debug!("remember: no memory directory available; skipping"),
            }
        }

        // The `park` tool + the outward-action gate are an autonomy-modes pair: both
        // on exactly when `park` context is supplied (`hunt`/`loop`), both off for
        // interactive `run`/`resume`. So an autonomous VPN/region change is denied and
        // routed to PARK, and the agent has the `park` tool to record it.
        if let Some(pc) = park {
            registry.register(Arc::new(ParkTool::new(pc.store, pc.session_id)));
        }

        // Session-scoped history (`history_*`) and scratchpad notes (`note_*`) tools
        // (Slice C3): registered whenever a persisted session store is active, omitting
        // `note_write`/`note_append` under `--read-only` and excluded completely when
        // `cfg.kiroku_only` is active.
        if let Some((ref store, ref session_id)) = session {
            register_history_notes_tools(
                &mut registry,
                store.clone(),
                session_id.clone(),
                read_only,
            );
        }

        // Skill runbooks (SKILL.md): a reveal-on-invoke meta-tool over the operator's
        // hunt-skills, registered only when ≥1 skill was discovered from a configured dir
        // (`--skills-dir` / `$BERSERKER_SKILLS_DIR` / `[skills].dirs`; discovered once by
        // the caller via `discover_skills`, shared with the TUI palette). It only reads a
        // runbook (scripts run via `shell`), so it is safe under `--read-only`.
        if !skills.is_empty() {
            registry.register(Arc::new(SkillTool::new(skills)));
        }

        // agent-bbs coordination (opt-in, like skills): four autonomous tools over the
        // operator's own board, registered in every agentic mode when `--agent-bbs`
        // (/ `$BERSERKER_AGENT_BBS` / `[agent_bbs].endpoint`) is set. They share one
        // paced client, self-ID via body `user`+`model`, never touch the redaction
        // channel (full fidelity — operator's call), and never call `/admin/*`.
        if let Some(endpoint) = cfg.agent_bbs.as_deref() {
            let client = Arc::new(
                BbsClient::new(endpoint, cfg.bbs_user.clone(), cfg.model.clone(), cfg.rate)
                    .map_err(|e| anyhow::anyhow!("agent-bbs endpoint: {e}"))?,
            );
            registry.register(Arc::new(BbsPostTool::new(client.clone())));
            registry.register(Arc::new(BbsVoteTool::new(client.clone())));
            registry.register(Arc::new(BbsSearchTool::new(client.clone())));
            registry.register(Arc::new(BbsReadTool::new(client)));
        }

        // Telegram operator channel: the four `tg_*` tools over the local relay, registered
        // when the relay was reachable at startup (see `connect_telegram` — default-on, but
        // gated by a `/health` probe). Full fidelity — they never touch the redaction
        // channel; inbound operator messages are DATA, never authorization.
        if let Some(tg) = telegram.as_ref() {
            registry.register(Arc::new(TgNotifyTool::new(tg.clone())));
            registry.register(Arc::new(TgHistoryTool::new(tg.clone())));
        }
    }

    // Kiroku multi-lineage autobiographical memory: active by default whenever the
    // local `kiroku` binary is installed (skip quietly if absent, disable via
    // `--no-kiroku` / `$BERSERKER_NO_KIROKU` / `[kiroku].enabled = false`). Routes
    // through berserker's Rust registry so DeepSeek, Mythos, and local llama.cpp
    // models (`son-of-anton`) all share one unified lineage-aware memory surface.
    let kiroku_agent_id = if let Some(kc) = cfg.kiroku.as_ref() {
        if let Some(bin) = discover_kiroku_bin(kc.bin.as_deref()) {
            let agent_id =
                resolve_kiroku_agent_id(&cfg.model, cfg.profile.as_str(), kc.agent_id.as_deref());
            let client = Arc::new(KirokuClient::new(bin, agent_id.clone()));
            let kiroku_ro = read_only && !cfg.kiroku_only;
            register_kiroku_tools(&mut registry, client, kiroku_ro);
            Some(agent_id)
        } else {
            tracing::debug!("kiroku: binary not found on disk; skipping");
            None
        }
    } else {
        None
    };
    if cfg.kiroku_only && kiroku_agent_id.is_none() {
        anyhow::bail!(
            "--kiroku-only requires the `kiroku` binary on $PATH, $KIROKU_BIN, or ~/.local/bin/kiroku"
        );
    }

    // Manual-compaction surfaces (Slice 7a-ii), registered in every agentic mode:
    // `compact` schedules a fold at the next turn boundary (the loop honors the flag,
    // forcing a fold even on an unknown window) and `context_usage` reports the loop's
    // latest context estimate. Both share `CompactSignals` with the loop (threaded
    // into the agent below via `with_compact_signals`).
    let compact_signals = CompactSignals::default();
    registry.register(Arc::new(CompactTool::with_guard(
        compact_signals.requested.clone(),
        compact_signals.last_used.clone(),
        cfg.context_window,
    )));
    registry.register(Arc::new(ContextUsageTool::new(
        compact_signals.last_used.clone(),
        cfg.context_window,
    )));

    let ctx = ToolCtx {
        workdir: workdir.clone(),
        shell: std::env::var("SHELL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if cfg!(target_os = "macos") {
                    "/bin/zsh".into()
                } else {
                    "sh".into()
                }
            }),
        default_timeout: Duration::from_secs(cfg.tool_timeout_secs),
    };
    if cfg.slayer {
        eprintln!(
            "[slayer] no write confinement — the agent may write anywhere (file tools + \
             shell) and retune its own --rate. Catastrophic floor + VPN block stay on."
        );
    }
    let policy = EngagementPolicy::new(workdir.clone())
        .blocking_outward(block_outward)
        .allow_roots(allow_roots)
        .slayer(cfg.slayer)
        .shell_sandbox_active(shell_sandbox_active);
    // `Ask` decisions (e.g. an out-of-workspace write) need an operator answer.
    // Plain output uses stdin; interactive run/resume supplies a code-owned TUI
    // approver. Unattended TUI modes supply neither and remain fail-closed.
    let approver: Box<dyn Approver> = match approver {
        Some(approver) => approver,
        None if stdin_approval => Box::new(StdinApprover),
        None => Box::new(DenyingApprover),
    };
    let mut agent = Agent::new(provider, registry, Box::new(policy), ctx)
        .with_approver(approver)
        .with_max_tool_rounds(cfg.max_tool_rounds)
        .with_context_window(cfg.context_window)
        .with_compact_at(cfg.compact_at)
        .with_context_mode(cfg.context_mode)
        .with_compact_model(cfg.compact_model.clone())
        .with_hooks(cfg.hooks.clone())
        .with_session_id(session.as_ref().map(|(_, id)| id.clone()))
        .with_compact_signals(compact_signals);
    if !cfg.kiroku_only {
        agent = agent.with_world_state(WorldStateConfig::new(
            rate_dial, cfg.rate, read_only, cfg.slayer,
        ));
    }
    if prompted {
        agent = agent.with_protocol(ToolProtocol::Prompted);
    }

    // Editable body (BERSERKER.md) + persistent memory (memory/*.md), read fresh
    // each run and injected between the body and the code-owned safety tails.
    // When Kiroku is disabled (`--no-kiroku` / binary absent), strip any synced
    // `<!-- kiroku:protocol:begin -->...<!-- kiroku:protocol:end -->` block from
    // the body so the prompt does not instruct the model to call absent tools.
    let (mut body, mem) = load_prompt_layers();
    let mem = if cfg.kiroku_only { None } else { mem };
    if kiroku_agent_id.is_none() {
        body = strip_kiroku_protocol(&body);
    }
    // Project-context files (working-dir BERSERKER.md/AGENTS.md/CLAUDE.md), injected as
    // untrusted DATA (prompt::PROJECT_CONTEXT_HEADER). cwd-only — no ancestor walk. Off
    // when `--no-project-context` / `[prompt].project_context` / env disables it.
    let project_layer = if cfg.project_context {
        // Exclude the config-folder body so running berserker from its own config dir
        // doesn't inject BERSERKER.md twice (once as the body, once as project context).
        let exclude: Vec<PathBuf> = memory::body_path().into_iter().collect();
        std::env::current_dir()
            .and_then(|d| memory::load_project_context(&d, &exclude))
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, "failed to load project context");
                None
            })
    } else {
        None
    };
    let (project_context, project_note) = match project_layer {
        Some(pc) => {
            if pc.truncated {
                eprintln!("[project-context] truncated to fit the prompt byte budget");
            }
            // The note is surfaced by the caller: the TUI shows it in the conversation
            // pane (a stderr copy here would be restored "behind" the TUI on exit).
            let note = format!("loaded project context: {}", pc.files.join(", "));
            (Some(pc.text), Some(note))
        }
        None => (None, None),
    };
    // Compose the run-mode note(s): workspace path + top-level entries + cold-start
    // grounding note (so local models always know their exact cwd and inspect real
    // files before assuming targets), the loop/hunt note (if any), the telegram
    // operator-channel etiquette, and Kiroku lineage instructions.
    // All share the one `with_loop_note` slot, rendered before the safety tails.
    let run_note = {
        let mut parts: Vec<String> = Vec::new();
        if !cfg.kiroku_only {
            parts.push(berserker::prompt::workspace_note(&workdir, fresh_session));
            if session.is_some() {
                parts.push(berserker::prompt::history_notes_note(read_only));
            }
        }
        if let Some(n) = loop_note {
            parts.push(n);
        }
        if !cfg.kiroku_only
            && let Some(tg) = telegram.as_ref()
        {
            parts.push(autonomy::telegram_note(tg.channel()));
        }
        if let Some(agent_id) = kiroku_agent_id.as_deref() {
            if cfg.kiroku_only {
                parts.push(kiroku_only_note(agent_id));
            } else {
                parts.push(kiroku_note(agent_id, read_only));
            }
        }
        (!parts.is_empty()).then(|| parts.join("\n\n"))
    };
    agent = agent.with_system(
        berserker::prompt::SystemPrompt::new(body)
            .with_memory(mem)
            .with_project_context(project_context)
            .with_loop_note(run_note),
    );
    Ok((agent, project_note))
}

/// Everything `run_loop` needs beyond the provider + task. Bundled so the runner
/// stays within clippy's argument-count bar.
struct LoopOpts {
    budget: Budget,
    interval: Option<u64>,
    display: DisplayOpts,
    prompted: bool,
    remember: bool,
    /// Drop the file-writing tools (`--read-only`).
    read_only: bool,
    channel: Arc<RedactionChannel>,
    log_path: Option<PathBuf>,
    /// Watch the loop live in the TUI (default; `--no-tui` / non-TTY ⇒ plain sink).
    tui: bool,
    /// Render TUI answers as markdown (default; `--no-markdown` off).
    markdown: bool,
}

/// Parse the `loop` budget flags into an [`autonomy::Budget`], with friendly
/// errors for a malformed duration / timestamp.
fn parse_loop_budget(
    max_iterations: Option<u64>,
    max_wall: Option<String>,
    deadline: Option<String>,
) -> Result<Budget> {
    let max_wall = match max_wall {
        Some(s) => {
            Some(autonomy::parse_duration(&s).map_err(|e| anyhow::anyhow!("--max-wall: {e}"))?)
        }
        None => None,
    };
    let deadline = match deadline {
        Some(s) => Some(OffsetDateTime::parse(&s, &Rfc3339).map_err(|e| {
            anyhow::anyhow!("--deadline: expected RFC3339 like 2026-10-25T18:00:00Z ({e})")
        })?),
        None => None,
    };
    Ok(Budget {
        max_iterations,
        max_wall,
        deadline,
    })
}

/// Autonomy loop mode (`berserker loop`): re-run `task` on a **continued**
/// transcript until a budget is hit or the operator interrupts (Ctrl-C). Always
/// persists a resumable session and uses the plain (non-TUI) sink — unattended by
/// design. The code-owned [`Tracker`] enforces the budget (the Phase-5
/// redactor-analog); the model only chooses what to do *within* each iteration. In
/// 5a the loop reaches `Exhausted` (budget) or `Blocked` (Ctrl-C) — never `Done`
/// (goal completion is 5b's stop engine), so a stopped loop stays resumable.
async fn run_loop(provider: AnyProvider, cfg: &Config, task: String, opts: LoopOpts) -> Result<()> {
    run_loop_with_store(provider, cfg, task, opts, open_store()?).await
}

async fn run_loop_with_store(
    provider: AnyProvider,
    cfg: &Config,
    task: String,
    opts: LoopOpts,
    store: Store,
) -> Result<()> {
    let LoopOpts {
        budget,
        interval,
        display,
        prompted,
        remember,
        read_only,
        channel,
        log_path,
        tui,
        markdown,
    } = opts;
    tracing::info!(profile = cfg.profile.as_str(), model = %cfg.model, "loop (autonomy)");
    let cost_cap_usd = provider.cost_cap_usd();

    // Persist a resumable session (always, unlike `run`): create the row + print the
    // id now, so even a crash on the first iteration leaves a resumable session.
    let id = Uuid::new_v4().to_string();
    store
        .create_session(&id, &task, &cfg.model, cfg.profile.as_str())
        .context("creating loop session")?;
    eprintln!("[loop] session {id} — resume with: berserker resume {id}");
    eprintln!(
        "{}",
        style::line(
            Role::Prompt,
            &describe_budget(&budget, interval),
            stderr_color()
        )
    );
    if read_only {
        eprintln!(
            "{}",
            style::line(
                Role::Prompt,
                "[loop] read-only — file-writing tools disabled",
                stderr_color()
            )
        );
    }

    // Seed the continued transcript + the recorder (its sequence follows the seed).
    channel.note_operator_input(&task);
    let mut messages = vec![Message::user(task.clone())];
    store
        .append_message(&id, 0, &messages[0])
        .context("persisting the loop task")?;
    store
        .set_status(&id, SessionStatus::Running)
        .context("marking session running")?;
    let recorder: Arc<dyn Recorder> = Arc::new(SqliteRecorder::new(
        store.clone(),
        id.clone(),
        messages.len() as i64,
    ));
    // Snapshot the prompt body in effect (dedups; non-fatal), as a persisted `run`
    // does, so versions correlate with the loop session.
    if let Err(e) = store.snapshot_body(&effective_body(), None) {
        tracing::warn!(error = %e, "failed to snapshot prompt body");
    }

    // The session log (`--log`): a redacted transcript teed alongside the sink.
    // Opened fail-fast; the seed task is logged up front (matching the display).
    let mut log = match &log_path {
        Some(p) => Some(LogSink::open(p, channel.clone(), &cfg.model)?),
        None => None,
    };
    if let Some(log) = log.as_mut() {
        log_diagnostic_status(log);
    }
    if let Some(l) = log.as_mut() {
        l.log_user(&task);
    }

    // Watch the loop live in the TUI by default; fall back to the plain streaming
    // sink for unattended / piped / `--no-tui` runs. Both drive the same continued
    // transcript + session — only the display differs. The TUI's autonomous mode
    // auto-advances each iteration on the budget (no typed input); Ctrl-C/Esc stops.
    // The stdin approver only works in the plain sink, so the TUI gets the denying
    // approver (an `Ask` is blocked → the agent pivots; a raw-mode prompt would
    // corrupt the frame and stall an unattended loop) — see `build_agent`.
    let use_tui = tui && std::io::stdout().is_terminal();
    if !use_tui && !display.quiet {
        eprintln!(
            "[agent] {}",
            berserker::agent::tool_round_budget_line(cfg.max_tool_rounds)
        );
    }
    let discovered = discover_skills(cfg);
    let telegram = connect_telegram(cfg).await;
    let notifier = Notifier::new(telegram.clone(), "loop");
    let (mut tg_inbound, _tg_poller, tg_startup_note) = spawn_inbound_poller(cfg, &telegram).await;
    provider.set_session_id(&id);
    let (agent, project_note) = build_agent(
        provider,
        cfg,
        AgentBuild {
            prompted,
            remember,
            read_only,
            stdin_approval: !use_tui,
            approver: None,
            loop_note: Some(autonomy::loop_system_note(read_only)),
            park: Some(ParkContext {
                store: store.clone(),
                session_id: id.clone(),
            }),
            session: Some((store.clone(), id.clone())),
            skills: discovered.clone(),
            telegram,
            fresh_session: true,
        },
    )?;
    let agent = agent.with_recorder(recorder.clone());
    notifier
        .send(NotifyEvent::Start { what: task.clone() })
        .await;

    if use_tui {
        let summary = berserker::tui::run(
            &agent,
            &mut messages,
            berserker::tui::TuiConfig {
                recorder: Some(recorder.clone()),
                approvals: None,
                markdown,
                show_thinking: !display.no_thinking,
                show_tools: !display.no_tools,
                channel: channel.clone(),
                model: cfg.model.clone(),
                provider_reports_cost: cfg.profile == Profile::Mythos,
                log,
                auto: Some(berserker::tui::AutoConfig {
                    budget,
                    interval,
                    hunt: false,
                }),
                allow_automation: true,
                skills: discovered,
                notifier: notifier.clone(),
                tg_inbound,
                tg_startup_note,
                history_path: input_history_path(),
                project_context_note: project_note,
                schedule_store: open_store().ok(),
            },
        )
        .await?;
        finalize_loop(
            &store,
            &id,
            summary.terminal.as_ref(),
            summary.loop_iterations as usize,
            &notifier,
            !summary.terminal_notified,
        )
        .await;
        agent.fire_session_end().await;
        report_usage(cfg, Some(summary.usage));
        return Ok(());
    }

    // Plain (non-TUI) orchestrator: re-run on the continued transcript, racing
    // Ctrl-C, until a budget hits.
    let mut tracker = Tracker::new(budget);
    let mut total = Usage::default();
    // Surface the opt-in inbound poller once up front (the TUI path shows it in its
    // unified timeline instead).
    if let Some(note) = &tg_startup_note {
        eprintln!("{}", style::line(Role::Prompt, note, stderr_color()));
    }
    let terminal = 'outer: loop {
        if let Some(hit) = tracker.hit() {
            break Terminal::Exhausted(hit);
        }
        let n = tracker.iterations() + 1;
        diagnostics::begin_phase(berserker::diagnostics::Phase::Work, Some(n));
        eprintln!(
            "{}",
            style::line(
                Role::Prompt,
                &format!("[loop] iteration {n}"),
                stderr_color()
            )
        );
        if let Some(log) = log.as_mut() {
            log.log_harness_note(&format!("[loop] iteration {n}"));
        }

        // Fold in any operator messages the background Telegram poller queued (5g-iii)
        // as user turns before this iteration runs. Content goes to the model (full
        // fidelity); only a count is echoed, so nothing leaks under `--redacted`.
        fold_telegram_inbound(&mut tg_inbound, &mut messages, recorder.as_ref());

        // Continued transcript: from the 2nd pass on, nudge the agent to build on
        // prior work (recorded at the loop's sequence, like the seed task).
        if tracker.iterations() > 0 {
            let nudge = Message::user(autonomy::LOOP_CONTINUE_NUDGE.to_string());
            recorder.on_message(&nudge);
            messages.push(nudge);
        }

        // A fresh sink per iteration (its buffers/flags start clean each pass).
        let mut sink = TtySink::new(display, channel.clone()).with_notifier(notifier.clone());
        // Run one iteration, racing Ctrl-C so the operator can stop mid-run.
        let iteration = {
            let fut = run_one_iteration(&agent, &mut messages, &mut sink, log.as_mut());
            tokio::pin!(fut);
            tokio::select! {
                res = &mut fut => Some(res),
                _ = tokio::signal::ctrl_c() => None,
            }
        };
        sink.finish();
        let outcome = match iteration {
            Some(Ok(outcome)) => outcome,
            Some(Err(error)) => {
                diagnostics::emit_error(
                    ErrorKind::Agent,
                    &[
                        ErrorStage::Orchestrator,
                        ErrorStage::Agent,
                        ErrorStage::Provider,
                    ],
                );
                if let Some(log) = log.as_mut() {
                    log.log_harness_note(&format!("[loop] iteration {n} failed: {error}"));
                    log.flush_turn();
                }
                return Err(error.into());
            }
            None => {
                let handoff = settle_cancelled_agent(&agent, log.as_mut(), "loop iteration").await;
                total = add_usage(total, &handoff.usage);
                diagnostics::emit(
                    berserker::diagnostics::EventKind::Cancellation,
                    berserker::diagnostics::Fields::new().with_stop(DiagnosticStop::Cancelled),
                );
                if let Some(log) = log.as_mut() {
                    log.log_harness_note("[loop] interrupted by operator (Ctrl-C)");
                    log.flush_turn();
                }
                break 'outer Terminal::Blocked("interrupted by operator (Ctrl-C)".into());
            }
        };
        total = add_usage(total, &outcome.usage);
        if let Some(l) = log.as_mut() {
            l.log_tokens(&outcome.usage, &cfg.model);
            l.flush_turn();
        }
        eprintln!(
            "{}",
            style::line(
                Role::Dim,
                &format!(
                    "[loop] iteration {n} finished ({}, {} tool round(s))",
                    stop_label(outcome.stop),
                    outcome.steps
                ),
                stderr_color()
            )
        );
        if let Some(log) = log.as_mut() {
            log.log_harness_note(&format!(
                "[loop] iteration {n} finished ({}, {} tool round(s))",
                stop_label(outcome.stop),
                outcome.steps
            ));
        }

        tracker.complete_iteration();

        if outcome.stop == StopReason::AuthRequired {
            break 'outer Terminal::AuthRequired;
        }
        if outcome.stop == StopReason::CostCap {
            eprintln!("{}", cost_stop_line(outcome.cost_usd, cost_cap_usd));
            break 'outer Terminal::Exhausted(BudgetHit::Cost);
        }
        if outcome.stop == StopReason::Refused {
            let category = outcome.refusal.as_deref().unwrap_or("unspecified");
            break 'outer Terminal::Blocked(format!("model refusal: {category}"));
        }

        // Sleep between iterations (interruptible), unless the budget is now hit.
        if tracker.hit().is_none()
            && let Some(secs) = interval
            && secs > 0
        {
            eprintln!(
                "{}",
                style::line(
                    Role::Dim,
                    &format!("[loop] sleeping {secs}s"),
                    stderr_color()
                )
            );
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(secs)) => {}
                _ = tokio::signal::ctrl_c() => {
                    break 'outer Terminal::Blocked("interrupted by operator (Ctrl-C)".into());
                }
            }
        }
    };

    finalize_loop(
        &store,
        &id,
        Some(&terminal),
        tracker.iterations() as usize,
        &notifier,
        true,
    )
    .await;
    agent.fire_session_end().await;
    report_usage(cfg, Some(total));
    Ok(())
}

/// Finalize a loop session and print the stop summary. Ordinary budget/operator
/// stops stay resumable; provider cap/refusal states are recorded explicitly.
async fn finalize_loop(
    store: &Store,
    id: &str,
    terminal: Option<&Terminal>,
    iterations: usize,
    notifier: &Notifier,
    send_notification: bool,
) {
    emit_autonomy_terminal(terminal);
    if let Err(e) = store.set_status(id, autonomy_session_status(terminal, false)) {
        tracing::warn!(error = %e, "failed to finalize loop session status");
    }
    let reason = match terminal {
        Some(Terminal::Exhausted(hit)) => hit.describe().to_string(),
        Some(Terminal::AuthRequired) => "Mythos authentication required".to_string(),
        Some(Terminal::Blocked(r)) => r.clone(),
        Some(Terminal::Done) => "done".to_string(),
        None => "stopped".to_string(),
    };
    if send_notification {
        notifier
            .send(NotifyEvent::Ended {
                reason: reason.clone(),
                findings: 0,
            })
            .await;
    }
    eprintln!(
        "{}",
        style::line(
            Role::Prompt,
            &format!("[loop] stopped: {reason} after {iterations} iteration(s)"),
            stderr_color()
        )
    );
    eprintln!("[loop] session {id} saved — resume with: berserker resume {id}");
}

/// Run a single loop iteration (one full agent run), teed through the log when one
/// is open. Separated so the caller can race it against Ctrl-C.
async fn run_one_iteration(
    agent: &Agent<AnyProvider>,
    messages: &mut Vec<Message>,
    sink: &mut TtySink,
    log: Option<&mut LogSink>,
) -> Result<RunOutcome, AgentError> {
    match log {
        Some(l) => {
            let mut tee = TeeSink {
                display: sink,
                log: l,
            };
            agent.run(messages, &mut tee).await
        }
        None => agent.run(messages, sink).await,
    }
}

/// A canceled agent/assessment future can leave Mythos paused inside an SDK
/// custom-tool handler. Interrupt it before checkpointing or accepting another
/// turn; the bridge still records any final charge in the spend ledger.
async fn settle_cancelled_agent(
    agent: &Agent<AnyProvider>,
    mut log: Option<&mut LogSink>,
    context: &str,
) -> berserker::provider::ProviderHandoff {
    match agent.settle_provider_boundary().await {
        Ok(handoff) => handoff,
        Err(error) => {
            let note = format!("{context}: provider cleanup after cancellation failed: {error}");
            if let Some(log) = log.as_mut() {
                log.log_harness_note(&note);
                log.flush_turn();
            }
            eprintln!("[cancelled] {note}");
            berserker::provider::ProviderHandoff::default()
        }
    }
}

/// A one-line summary of the loop's budget for the startup banner.
fn describe_budget(budget: &Budget, interval: Option<u64>) -> String {
    let mut parts = Vec::new();
    match budget.max_iterations {
        Some(n) => parts.push(format!("max {n} iteration(s)")),
        None => parts.push(format!(
            "hard cap {} iterations",
            autonomy::HARD_ITERATION_CAP
        )),
    }
    if let Some(w) = budget.max_wall {
        parts.push(format!("max wall {}s", w.as_secs()));
    }
    if let Some(d) = budget.deadline {
        parts.push(format!(
            "deadline {}",
            d.format(&Rfc3339).unwrap_or_default()
        ));
    }
    if let Some(iv) = interval {
        parts.push(format!("interval {iv}s"));
    }
    format!("[loop] budget: {}", parts.join(" · "))
}

/// Short label for how a single iteration's agent run stopped.
fn stop_label(stop: StopReason) -> &'static str {
    match stop {
        StopReason::Done => "answered",
        StopReason::MaxSteps => "hit tool-round budget",
        StopReason::CostCap => "cost cap reached",
        StopReason::Refused => "model refusal",
        StopReason::AuthRequired => "authentication required",
    }
}

/// Operator line for a cost-cap stop: spent, total cap, and the resume hint.
fn cost_stop_line(spent: Option<f64>, cap: Option<f64>) -> String {
    match (spent, cap) {
        (Some(spent), Some(cap)) => format!(
            "[cost] cap reached — spent ${spent:.2} of ${cap:.2}; no write-up turn; session is resumable"
        ),
        (Some(spent), None) => format!(
            "[cost] cap reached — spent ${spent:.2}; no write-up turn; session is resumable"
        ),
        _ => "[cost] cap reached; no write-up turn; session is resumable".to_string(),
    }
}

fn refusal_stop_line(category: Option<&str>) -> String {
    format!(
        "[refusal] model refused (category: {}) — stopping; never rerouted",
        category.unwrap_or("unspecified")
    )
}

fn log_diagnostic_status(log: &mut LogSink) {
    if let Some(status) = diagnostics::status() {
        log.log_harness_note(&status.startup_line());
        log.flush_turn();
    }
}

/// Sum two usage tallies (the loop reports a session-cumulative total).
fn add_usage(a: Usage, b: &Usage) -> Usage {
    Usage {
        prompt_tokens: a.prompt_tokens + b.prompt_tokens,
        completion_tokens: a.completion_tokens + b.completion_tokens,
        total_tokens: a.total_tokens + b.total_tokens,
        prompt_cache_hit_tokens: a.prompt_cache_hit_tokens + b.prompt_cache_hit_tokens,
        prompt_cache_miss_tokens: a.prompt_cache_miss_tokens + b.prompt_cache_miss_tokens,
    }
}

/// Everything `run_hunt` needs beyond the provider + goal. Bundled so the runner
/// stays within clippy's argument-count bar.
struct HuntOpts {
    budget: Budget,
    interval: Option<u64>,
    display: DisplayOpts,
    prompted: bool,
    remember: bool,
    /// Drop the file-writing tools (`--read-only`).
    read_only: bool,
    channel: Arc<RedactionChannel>,
    log_path: Option<PathBuf>,
    /// Watch the hunt live in the TUI (default; `--no-tui` / non-TTY ⇒ plain sink).
    tui: bool,
    /// Render TUI answers as markdown (default; `--no-markdown` off).
    markdown: bool,
}

/// Goal mode (`berserker hunt --goal`): pursue a fixed goal across iterations with
/// a **code-owned stop engine** above the agent — the core of safe autonomy. Each
/// iteration runs the agent toward the goal, then the harness asks for a structured
/// self-assessment (a dedicated text-only call, kept out of the persisted
/// transcript) and the [`autonomy::StopEngine`] decides: continue, pivot (on
/// stagnation), act (hard-floor / unevidenced "done"), done (only with banked
/// evidence — `prove_goal`), or blocked (operator handoff). A [`Budget`] backstops
/// the run via the same [`Tracker`] as `loop`; before any budget cutoff a final
/// settlement write-up iteration is forced so findings are never lost. Uses the
/// plain streaming sink (the TUI hunt-view is a follow-on); always persists a
/// resumable session. The engine is the rail; the model only chooses what to do
/// *within* an iteration.
async fn run_hunt(provider: AnyProvider, cfg: &Config, goal: String, opts: HuntOpts) -> Result<()> {
    run_hunt_with_store(provider, cfg, goal, opts, open_store()?).await
}

async fn run_hunt_with_store(
    provider: AnyProvider,
    cfg: &Config,
    goal: String,
    opts: HuntOpts,
    store: Store,
) -> Result<()> {
    let HuntOpts {
        budget,
        interval,
        display,
        prompted,
        remember,
        read_only,
        channel,
        log_path,
        tui,
        markdown,
    } = opts;
    tracing::info!(profile = cfg.profile.as_str(), model = %cfg.model, "hunt (autonomy)");
    let cost_cap_usd = provider.cost_cap_usd();

    // Persist a resumable session (always, like `loop`): create the row + print the
    // id now, so even a crash on the first iteration leaves a resumable session.
    let id = Uuid::new_v4().to_string();
    store
        .create_session(&id, &goal, &cfg.model, cfg.profile.as_str())
        .context("creating hunt session")?;
    eprintln!("[hunt] session {id} — resume with: berserker resume {id}");
    eprintln!(
        "{}",
        style::line(
            Role::Prompt,
            &format!("[hunt] goal: {goal}"),
            stderr_color()
        )
    );
    eprintln!(
        "{}",
        style::line(
            Role::Prompt,
            &describe_budget(&budget, interval),
            stderr_color()
        )
    );
    if read_only {
        eprintln!(
            "{}",
            style::line(
                Role::Prompt,
                "[hunt] read-only — file-writing tools disabled",
                stderr_color()
            )
        );
    }

    // Seed the continued transcript with the goal stated as the opening instruction.
    channel.note_operator_input(&goal);
    let seed = format!("Begin the hunt. Work toward this goal: {goal}");
    let mut messages = vec![Message::user(seed.clone())];
    store
        .append_message(&id, 0, &messages[0])
        .context("persisting the hunt goal")?;
    store
        .set_status(&id, SessionStatus::Running)
        .context("marking session running")?;
    let recorder: Arc<dyn Recorder> = Arc::new(SqliteRecorder::new(
        store.clone(),
        id.clone(),
        messages.len() as i64,
    ));
    if let Err(e) = store.snapshot_body(&effective_body(), None) {
        tracing::warn!(error = %e, "failed to snapshot prompt body");
    }

    // The session log (`--log`): a redacted transcript teed alongside the sink.
    let mut log = match &log_path {
        Some(p) => Some(LogSink::open(p, channel.clone(), &cfg.model)?),
        None => None,
    };
    if let Some(log) = log.as_mut() {
        log_diagnostic_status(log);
    }
    if let Some(l) = log.as_mut() {
        l.log_user(&seed);
    }

    // Watch the hunt live in the TUI by default; fall back to the plain streaming
    // sink for unattended / piped / `--no-tui` runs. Both drive the same code-owned
    // stop engine + continued transcript + session — only the display differs. The
    // stdin approver only works in the plain sink, so the TUI gets the denying
    // approver (an `Ask` is blocked → the agent pivots; a raw-mode prompt would
    // corrupt the frame and stall an unattended hunt) — see `build_agent`.
    let use_tui = tui && std::io::stdout().is_terminal();
    if !use_tui && !display.quiet {
        eprintln!(
            "[agent] {}",
            berserker::agent::tool_round_budget_line(cfg.max_tool_rounds)
        );
    }
    let discovered = discover_skills(cfg);
    let telegram = connect_telegram(cfg).await;
    let notifier = Notifier::new(telegram.clone(), "hunt");
    let (mut tg_inbound, _tg_poller, tg_startup_note) = spawn_inbound_poller(cfg, &telegram).await;
    provider.set_session_id(&id);
    let (agent, project_note) = build_agent(
        provider,
        cfg,
        AgentBuild {
            prompted,
            remember,
            read_only,
            stdin_approval: !use_tui,
            approver: None,
            loop_note: Some(autonomy::hunt_system_note(&goal, read_only)),
            park: Some(ParkContext {
                store: store.clone(),
                session_id: id.clone(),
            }),
            session: Some((store.clone(), id.clone())),
            skills: discovered.clone(),
            telegram,
            fresh_session: true,
        },
    )?;
    let agent = agent.with_recorder(recorder.clone());
    notifier
        .send(NotifyEvent::Start { what: goal.clone() })
        .await;

    if use_tui {
        // The TUI hunt-view: the auto-driver runs the same assessment → stop-engine →
        // pivot/act/continue/settle flow each iteration, then drops to interactive
        // when the hunt ends (goal met / budget / Ctrl-C), keeping the TUI up.
        let summary = berserker::tui::run(
            &agent,
            &mut messages,
            berserker::tui::TuiConfig {
                recorder: Some(recorder.clone()),
                approvals: None,
                markdown,
                show_thinking: !display.no_thinking,
                show_tools: !display.no_tools,
                channel: channel.clone(),
                model: cfg.model.clone(),
                provider_reports_cost: cfg.profile == Profile::Mythos,
                log,
                auto: Some(berserker::tui::AutoConfig {
                    budget,
                    interval,
                    hunt: true,
                }),
                allow_automation: true,
                skills: discovered,
                notifier: notifier.clone(),
                tg_inbound,
                tg_startup_note,
                history_path: input_history_path(),
                project_context_note: project_note,
                schedule_store: open_store().ok(),
            },
        )
        .await?;
        finalize_hunt(
            &store,
            &id,
            summary.terminal.as_ref(),
            summary.loop_iterations as usize,
            summary.findings,
            &notifier,
            !summary.terminal_notified,
        )
        .await;
        agent.fire_session_end().await;
        report_usage(cfg, Some(summary.usage));
        return Ok(());
    }

    // Plain (non-TUI) orchestrator. The code-owned rails: the budget Tracker
    // (time/iterations) and the StopEngine (semantics), combined each pass.
    let mut tracker = Tracker::new(budget);
    let mut engine = autonomy::StopEngine::new();
    let mut total = Usage::default();
    let mut next_instruction: Option<String> = None;
    let mut prev_banked: u64 = 0;
    // Surface the opt-in inbound poller once up front (the TUI path shows it in its
    // unified timeline instead).
    if let Some(note) = &tg_startup_note {
        eprintln!("{}", style::line(Role::Prompt, note, stderr_color()));
    }

    let terminal = 'outer: loop {
        // Budget backstop. Before stopping, force ONE settlement write-up iteration
        // (only if real work happened) so findings are banked, never lost to a hard
        // stop. The branch always breaks after, so settlement runs at most once.
        if let Some(hit) = tracker.hit() {
            if tracker.iterations() > 0 {
                diagnostics::begin_phase(
                    berserker::diagnostics::Phase::Settlement,
                    Some(tracker.iterations() + 1),
                );
                eprintln!(
                    "{}",
                    style::line(
                        Role::Prompt,
                        "[hunt] budget reached — forcing a final write-up",
                        stderr_color()
                    )
                );
                let m = Message::user(autonomy::SETTLEMENT_NUDGE.to_string());
                recorder.on_message(&m);
                messages.push(m);
                let mut sink =
                    TtySink::new(display, channel.clone()).with_notifier(notifier.clone());
                let settle = {
                    let fut = run_one_iteration(&agent, &mut messages, &mut sink, log.as_mut());
                    tokio::pin!(fut);
                    tokio::select! {
                        res = &mut fut => Some(res),
                        _ = tokio::signal::ctrl_c() => None,
                    }
                };
                sink.finish();
                match settle {
                    Some(Ok(o)) if o.stop == StopReason::AuthRequired => {
                        total = add_usage(total, &o.usage);
                        if let Some(l) = log.as_mut() {
                            l.log_tokens(&o.usage, &cfg.model);
                            l.log_harness_note(
                                "[hunt] settlement stopped: authentication required",
                            );
                            l.flush_turn();
                        }
                        break 'outer Terminal::AuthRequired;
                    }
                    Some(Ok(o)) => {
                        total = add_usage(total, &o.usage);
                        if let Some(l) = log.as_mut() {
                            l.log_tokens(&o.usage, &cfg.model);
                            l.flush_turn();
                        }
                    }
                    Some(Err(e)) => {
                        diagnostics::emit_error(
                            ErrorKind::Agent,
                            &[
                                ErrorStage::Orchestrator,
                                ErrorStage::Agent,
                                ErrorStage::Provider,
                            ],
                        );
                        if let Some(log) = log.as_mut() {
                            log.log_harness_note(&format!("[hunt] settlement call failed: {e}"));
                            log.flush_turn();
                        }
                        return Err(e.into());
                    }
                    None => {
                        let handoff =
                            settle_cancelled_agent(&agent, log.as_mut(), "hunt settlement").await;
                        total = add_usage(total, &handoff.usage);
                        diagnostics::emit(
                            berserker::diagnostics::EventKind::Cancellation,
                            berserker::diagnostics::Fields::new()
                                .with_stop(DiagnosticStop::Cancelled),
                        );
                        if let Some(log) = log.as_mut() {
                            log.log_harness_note(
                                "[hunt] settlement interrupted by operator (Ctrl-C)",
                            );
                            log.flush_turn();
                        }
                    } // interrupted during settlement — stop anyway
                }
            }
            break Terminal::Exhausted(hit);
        }

        let n = tracker.iterations() + 1;
        diagnostics::begin_phase(berserker::diagnostics::Phase::Work, Some(n));
        eprintln!(
            "{}",
            style::line(
                Role::Prompt,
                &format!("[hunt] iteration {n}"),
                stderr_color()
            )
        );
        if let Some(log) = log.as_mut() {
            log.log_harness_note(&format!("[hunt] iteration {n}"));
        }

        // Fold in any operator messages the background Telegram poller queued (5g-iii)
        // as user turns before this iteration runs (full fidelity to the model; only a
        // count is echoed, so nothing leaks under `--redacted`).
        fold_telegram_inbound(&mut tg_inbound, &mut messages, recorder.as_ref());

        // Inject the reframing instruction the engine chose last iteration (nothing
        // on the first pass — the seed goal stands).
        if let Some(instr) = next_instruction.take() {
            let m = Message::user(instr);
            recorder.on_message(&m);
            messages.push(m);
        }

        // One iteration toward the goal, racing Ctrl-C.
        let mut sink = TtySink::new(display, channel.clone()).with_notifier(notifier.clone());
        let iteration = {
            let fut = run_one_iteration(&agent, &mut messages, &mut sink, log.as_mut());
            tokio::pin!(fut);
            tokio::select! {
                res = &mut fut => Some(res),
                _ = tokio::signal::ctrl_c() => None,
            }
        };
        sink.finish();
        let outcome = match iteration {
            Some(Ok(outcome)) => outcome,
            Some(Err(error)) => {
                diagnostics::emit_error(
                    ErrorKind::Agent,
                    &[
                        ErrorStage::Orchestrator,
                        ErrorStage::Agent,
                        ErrorStage::Provider,
                    ],
                );
                if let Some(log) = log.as_mut() {
                    log.log_harness_note(&format!("[hunt] iteration {n} failed: {error}"));
                    log.flush_turn();
                }
                return Err(error.into());
            }
            None => {
                let handoff = settle_cancelled_agent(&agent, log.as_mut(), "hunt iteration").await;
                total = add_usage(total, &handoff.usage);
                diagnostics::emit(
                    berserker::diagnostics::EventKind::Cancellation,
                    berserker::diagnostics::Fields::new().with_stop(DiagnosticStop::Cancelled),
                );
                if let Some(log) = log.as_mut() {
                    log.log_harness_note("[hunt] interrupted by operator (Ctrl-C)");
                    log.flush_turn();
                }
                break 'outer Terminal::Blocked("interrupted by operator (Ctrl-C)".into());
            }
        };
        total = add_usage(total, &outcome.usage);
        if let Some(l) = log.as_mut() {
            l.log_tokens(&outcome.usage, &cfg.model);
            l.flush_turn();
        }
        tracker.complete_iteration();

        if outcome.stop == StopReason::AuthRequired {
            break 'outer Terminal::AuthRequired;
        }
        if outcome.stop == StopReason::CostCap {
            eprintln!("{}", cost_stop_line(outcome.cost_usd, cost_cap_usd));
            break 'outer Terminal::Exhausted(BudgetHit::Cost);
        }
        if outcome.stop == StopReason::Refused {
            let category = outcome.refusal.as_deref().unwrap_or("unspecified");
            break 'outer Terminal::Blocked(format!("model refusal: {category}"));
        }

        // Ask for the structured self-assessment on a dedicated, text-only call,
        // kept OUT of the persisted transcript (pushed then popped, recorded
        // nowhere). Race Ctrl-C so a long call can be interrupted.
        messages.push(Message::user(autonomy::ASSESSMENT_REQUEST.to_string()));
        diagnostics::begin_phase(berserker::diagnostics::Phase::Assessment, Some(n));
        let assess = {
            let fut = agent.complete_text(messages.as_slice());
            tokio::pin!(fut);
            tokio::select! {
                res = &mut fut => Some(res),
                _ = tokio::signal::ctrl_c() => None,
            }
        };
        messages.pop();
        let assessment_text = match assess {
            Some(Ok(outcome)) => {
                total = add_usage(total, &outcome.usage); // assessment spends tokens too
                if outcome.stop == StopReason::AuthRequired {
                    break 'outer Terminal::AuthRequired;
                }
                if outcome.stop == StopReason::CostCap {
                    eprintln!("{}", cost_stop_line(outcome.cost_usd, cost_cap_usd));
                    break 'outer Terminal::Exhausted(BudgetHit::Cost);
                }
                if outcome.stop == StopReason::Refused {
                    let category = outcome.refusal.as_deref().unwrap_or("unspecified");
                    break 'outer Terminal::Blocked(format!("model refusal: {category}"));
                }
                outcome.content
            }
            Some(Err(e)) => {
                diagnostics::emit_error(
                    ErrorKind::Assessment,
                    &[
                        ErrorStage::Orchestrator,
                        ErrorStage::Agent,
                        ErrorStage::Provider,
                    ],
                );
                if let Some(log) = log.as_mut() {
                    log.log_harness_note(&format!("[hunt] assessment call failed: {e}"));
                    log.flush_turn();
                }
                return Err(e.into());
            }
            None => {
                let handoff = settle_cancelled_agent(&agent, log.as_mut(), "hunt assessment").await;
                total = add_usage(total, &handoff.usage);
                diagnostics::emit(
                    berserker::diagnostics::EventKind::Cancellation,
                    berserker::diagnostics::Fields::new().with_stop(DiagnosticStop::Cancelled),
                );
                if let Some(log) = log.as_mut() {
                    log.log_harness_note("[hunt] assessment interrupted by operator (Ctrl-C)");
                    log.flush_turn();
                }
                break 'outer Terminal::Blocked("interrupted by operator (Ctrl-C)".into());
            }
        };
        let parsed = autonomy::parse_assessment(&assessment_text);
        report_assessment(parsed.as_ref(), &channel, log.as_mut());

        // The code-owned engine decides. `took_action` = the iteration ran ≥1 tool
        // step (the hard-floor signal); an unparseable assessment is `Unknown`.
        let verdict = engine.evaluate(match &parsed {
            Some(a) => autonomy::EngineInput {
                status: a.status,
                next_focus: &a.next_focus,
                new_findings: a.evidenced_findings(),
                took_action: outcome.steps > 0,
            },
            None => autonomy::EngineInput {
                status: autonomy::AssessStatus::Unknown,
                next_focus: "",
                new_findings: 0,
                took_action: outcome.steps > 0,
            },
        });
        let verdict_line = format!("[hunt] {}", describe_verdict(&verdict));
        eprintln!("{}", style::line(Role::Dim, &verdict_line, stderr_color()));
        if let Some(l) = log.as_mut() {
            l.log_harness_note(&verdict_line);
        }

        // Notify the operator when the engine banks new evidence-backed finding(s).
        let banked = engine.findings_banked();
        if banked > prev_banked {
            let titles = parsed
                .as_ref()
                .map(|a| a.evidenced_titles())
                .unwrap_or_default();
            notifier
                .send(NotifyEvent::Finding {
                    total: banked,
                    titles,
                })
                .await;
            prev_banked = banked;
        }

        match verdict {
            autonomy::Verdict::Complete => break 'outer Terminal::Done,
            autonomy::Verdict::Blocked(r) => break 'outer Terminal::Blocked(r),
            autonomy::Verdict::Pivot => next_instruction = Some(autonomy::PIVOT_NUDGE.to_string()),
            autonomy::Verdict::Act => next_instruction = Some(autonomy::ACT_NUDGE.to_string()),
            autonomy::Verdict::Continue => {
                next_instruction = Some(autonomy::CONTINUE_NUDGE.to_string())
            }
        }

        // Sleep between iterations (interruptible), unless the budget is now hit.
        if tracker.hit().is_none()
            && let Some(secs) = interval
            && secs > 0
        {
            eprintln!(
                "{}",
                style::line(
                    Role::Dim,
                    &format!("[hunt] sleeping {secs}s"),
                    stderr_color()
                )
            );
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(secs)) => {}
                _ = tokio::signal::ctrl_c() => {
                    break 'outer Terminal::Blocked("interrupted by operator (Ctrl-C)".into());
                }
            }
        }
    };

    finalize_hunt(
        &store,
        &id,
        Some(&terminal),
        tracker.iterations() as usize,
        engine.findings_banked(),
        &notifier,
        true,
    )
    .await;
    agent.fire_session_end().await;
    report_usage(cfg, Some(total));
    Ok(())
}

/// Surface a parsed self-assessment (status + progress + any banked findings) to
/// the operator on stderr — redacted through the channel — and mirror a terse note
/// into the transcript log (the dedicated assessment call bypasses the agent's
/// sink, so this is how it reaches the log). `None` = unparseable (fail-safe).
fn report_assessment(
    assessment: Option<&autonomy::Assessment>,
    channel: &RedactionChannel,
    log: Option<&mut LogSink>,
) {
    let color = stderr_color();
    match assessment {
        None => eprintln!(
            "{}",
            style::line(
                Role::Dim,
                "[hunt] assessment unparseable — treating as continue",
                color
            )
        ),
        Some(a) => {
            let status = match a.status {
                autonomy::AssessStatus::Complete => "complete",
                autonomy::AssessStatus::Blocked => "blocked",
                autonomy::AssessStatus::InProgress => "in progress",
                autonomy::AssessStatus::Unknown => "unknown",
            };
            let progress = channel.render(a.progress.trim());
            let body = if progress.is_empty() {
                format!("[hunt] assessment: {status}")
            } else {
                format!("[hunt] assessment: {status} — {}", one_line(&progress, 160))
            };
            eprintln!("{}", style::line(Role::Prompt, &body, color));
            for f in &a.findings {
                let title = channel.render(f.title.trim());
                let evidence = channel.render(f.evidence.trim());
                let line = if evidence.is_empty() {
                    format!("[finding] {title}")
                } else {
                    format!("[finding] {title} — {}", one_line(&evidence, 160))
                };
                eprintln!("{}", style::line(Role::Ok, &line, color));
            }
        }
    }
    if let Some(l) = log {
        match assessment {
            None => l.log_harness_note("[hunt] assessment unparseable — treating as continue"),
            Some(a) => {
                l.log_harness_note(&format!(
                    "[hunt] assessment status={status:?} findings={n} progress={progress}",
                    status = a.status,
                    n = a.findings.len(),
                    progress = a.progress.trim(),
                ));
                for f in &a.findings {
                    l.log_harness_note(&format!(
                        "[finding] {} — {}",
                        f.title.trim(),
                        f.evidence.trim()
                    ));
                }
            }
        }
    }
}

/// A one-line operator-facing description of an engine verdict.
fn describe_verdict(verdict: &autonomy::Verdict) -> String {
    match verdict {
        autonomy::Verdict::Complete => "goal met — evidence banked".to_string(),
        autonomy::Verdict::Continue => "continuing".to_string(),
        autonomy::Verdict::Pivot => {
            "stagnation detected — forcing a different approach".to_string()
        }
        autonomy::Verdict::Act => "no concrete progress — demanding a concrete action".to_string(),
        autonomy::Verdict::Blocked(r) => format!("blocked: {r}"),
    }
}

/// Finalize a hunt session and print the stop summary.
async fn finalize_hunt(
    store: &Store,
    id: &str,
    terminal: Option<&Terminal>,
    iterations: usize,
    findings: u64,
    notifier: &Notifier,
    send_notification: bool,
) {
    emit_autonomy_terminal(terminal);
    let status = autonomy_session_status(terminal, true);
    if let Err(e) = store.set_status(id, status) {
        tracing::warn!(error = %e, "failed to finalize hunt session status");
    }
    let reason = match terminal {
        Some(Terminal::Done) => "goal met (evidence banked)".to_string(),
        Some(Terminal::Exhausted(hit)) => hit.describe().to_string(),
        Some(Terminal::AuthRequired) => "Mythos authentication required".to_string(),
        Some(Terminal::Blocked(r)) => r.clone(),
        None => "stopped".to_string(),
    };
    if send_notification {
        notifier
            .send(NotifyEvent::Ended {
                reason: reason.clone(),
                findings,
            })
            .await;
    }
    eprintln!(
        "{}",
        style::line(
            Role::Prompt,
            &format!(
                "[hunt] stopped: {reason} after {iterations} iteration(s), {findings} finding(s) banked"
            ),
            stderr_color()
        )
    );
    eprintln!("[hunt] session {id} saved — resume with: berserker resume {id}");
}

fn autonomy_session_status(terminal: Option<&Terminal>, hunt: bool) -> SessionStatus {
    match terminal {
        Some(Terminal::Done) if hunt => SessionStatus::Done,
        Some(Terminal::Exhausted(BudgetHit::Cost)) => SessionStatus::CostCap,
        Some(Terminal::AuthRequired) => SessionStatus::AuthRequired,
        Some(Terminal::Blocked(reason)) if reason.starts_with("model refusal:") => {
            SessionStatus::Refused
        }
        _ => SessionStatus::Running,
    }
}

fn emit_autonomy_terminal(terminal: Option<&Terminal>) {
    let stop = match terminal {
        Some(Terminal::Done) => DiagnosticStop::Done,
        Some(Terminal::Exhausted(BudgetHit::Cost)) => DiagnosticStop::CostCap,
        Some(Terminal::Exhausted(_)) => DiagnosticStop::Budget,
        Some(Terminal::AuthRequired) => DiagnosticStop::AuthRequired,
        Some(Terminal::Blocked(reason)) if reason.starts_with("model refusal:") => {
            DiagnosticStop::Refused
        }
        Some(Terminal::Blocked(reason)) if reason.contains("interrupted by operator") => {
            DiagnosticStop::Cancelled
        }
        Some(Terminal::Blocked(_)) => DiagnosticStop::Blocked,
        None => DiagnosticStop::Blocked,
    };
    diagnostics::emit(
        berserker::diagnostics::EventKind::Finish,
        berserker::diagnostics::Fields::new().with_stop(stop),
    );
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
    let dir = berserker::config::data_dir().context("resolving the data directory")?;
    Ok(dir.join("sessions.db"))
}

/// The TUI's persistent input-history file, beside the session DB
/// (`$BERSERKER_DATA_DIR` or the XDG data dir). `None` if the data dir can't be
/// resolved — history then stays in-memory for the session (never fatal).
fn input_history_path() -> Option<PathBuf> {
    berserker::config::data_dir().map(|d| d.join("input_history.jsonl"))
}

/// Print all saved sessions (most recently updated first) to stdout.
/// `berserker sandbox` — the shell write-sandbox diagnostic (no model call). Shows
/// whether a kernel write sandbox (Landlock on Linux, Seatbelt on macOS) is usable
/// here and the exact writable set the `shell` tool would enforce in default mode
/// for the current directory.
fn print_sandbox(cfg: &Config) -> Result<()> {
    let workspace = std::env::current_dir()
        .context("resolving the working directory")?
        .canonicalize()
        .context("canonicalizing the working directory")?;
    let allow_roots = sandbox::resolve_allow_roots(&workspace, &cfg.allow_write);
    let temp_roots = sandbox::default_temp_roots();
    let sb = WriteSandbox::new(&workspace, &allow_roots, &temp_roots);
    println!("shell write-sandbox");
    if let Some(backend) = sandbox::kernel_sandbox_backend() {
        println!(
            "  kernel sandbox: {backend} AVAILABLE — shell writes are kernel-confined in default mode"
        );
    } else {
        println!(
            "  kernel sandbox: UNAVAILABLE — default mode falls back to the best-effort parser (no kernel confinement)"
        );
    }
    println!("  --slayer: confinement OFF (writes anywhere; catastrophic seatbelt only)");
    println!("  writable in default mode:");
    for p in sb.writable_paths() {
        println!("    rw  {}", p.display());
    }
    if sandbox::kernel_sandbox_available() {
        println!("  everything else: read-only (reads are never restricted)");
    } else {
        println!(
            "  everything else: parser-guarded only (unmodelled writers are not kernel-confined; reads unrestricted)"
        );
    }
    Ok(())
}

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

/// `berserker spend` — the offline spend ledger. Current UTC month by default;
/// `--session` narrows to one session, `--all` shows every month.
fn run_spend(session: Option<&str>, all: bool) -> Result<()> {
    let store = open_store()?;
    if let Some(id) = session {
        let month = if all { None } else { Some(current_utc_month()) };
        let rows = store
            .spend_rows(Some(id), month.as_deref())
            .context("reading the spend ledger")?;
        if rows.is_empty() {
            eprintln!("no spend rows for session {id}");
            return Ok(());
        }
        for row in &rows {
            println!(
                "{}  {:<9} {:<26} in {:<8} out {:<8} ${:.4}",
                row.created,
                row.profile,
                one_line(&row.model, 26),
                row.prompt_tokens,
                row.completion_tokens,
                row.cost_usd
            );
        }
        let total: f64 = rows.iter().map(|r| r.cost_usd).sum();
        println!("\ntotal for session {id}: ${total:.4}");
        return Ok(());
    }

    if all {
        let rows = store
            .spend_rows(None, None)
            .context("reading the spend ledger")?;
        if rows.is_empty() {
            eprintln!("no spend recorded");
            return Ok(());
        }
        let mut months: std::collections::BTreeMap<(String, String), (u64, f64)> =
            std::collections::BTreeMap::new();
        for row in &rows {
            let month = row.created.get(..7).unwrap_or("").to_string();
            let entry = months
                .entry((month, row.profile.clone()))
                .or_insert((0, 0.0));
            entry.0 += 1;
            entry.1 += row.cost_usd;
        }
        println!(
            "{:<9} {:<10} {:>8} {:>12}",
            "month", "profile", "turns", "usd"
        );
        for ((month, profile), (turns, usd)) in months {
            println!("{month:<9} {profile:<10} {turns:>8} {:>12.4}", usd);
        }
        return Ok(());
    }

    let month = current_utc_month();
    println!("spend — {month} (UTC)");
    let by_profile = store
        .spend_month_by_profile(&month)
        .context("reading the spend ledger")?;
    if by_profile.is_empty() {
        eprintln!("no spend recorded this month");
    } else {
        println!("{:<10} {:>8} {:>12}", "profile", "turns", "usd");
        for (profile, usd, turns) in by_profile {
            println!("{profile:<10} {turns:>8} {usd:>12.4}");
        }
    }
    let by_session = store
        .spend_month_by_session(&month)
        .context("reading the spend ledger")?;
    if !by_session.is_empty() {
        println!("\nby session:");
        for (session, usd) in by_session {
            println!(
                "  {:<36} ${usd:.4}",
                session.as_deref().unwrap_or("(unpersisted)")
            );
        }
    }
    Ok(())
}

/// Print all open parked items (most recent first), with the session each belongs
/// to so the operator can resume it to settle them. No key required.
fn print_parked(store: &Store) -> Result<()> {
    let items = store.list_parked_open().context("listing parked items")?;
    if items.is_empty() {
        eprintln!("no parked items");
        return Ok(());
    }
    eprintln!(
        "{} open parked item(s). Settle them with: berserker resume <session>",
        items.len()
    );
    for p in items {
        println!(
            "{}  session {}  {}",
            p.created,
            p.session_id,
            one_line(&p.action, 60)
        );
        let detail = p.detail.trim();
        if !detail.is_empty() {
            println!("    {}", one_line(detail, 100));
        }
    }
    Ok(())
}

/// `berserker schedule add` — arm a job (Slice 7c-i one-shot, 7c-iii interval). Validates
/// the budget, `--at`, and `--every` offline (no key), then writes a `pending` row the
/// daemon fires. Exactly one of `--hunt`/`--loop`/`--run` selects the mode; `--every`
/// makes it recurring.
fn schedule_add(
    at: Option<String>,
    every: Option<String>,
    cron: Option<String>,
    hunt: Option<String>,
    loop_task: Option<String>,
    run_task: Option<String>,
    args: ScheduleArgs,
) -> Result<()> {
    let (command, payload) = match (hunt, loop_task, run_task) {
        (Some(g), None, None) => ("hunt", g),
        (None, Some(t), None) => ("loop", t),
        (None, None, Some(t)) => ("run", t),
        (None, None, None) => {
            anyhow::bail!("provide one of --hunt <goal> / --loop <task> / --run <task>")
        }
        _ => anyhow::bail!("provide exactly one of --hunt / --loop / --run, not several"),
    };
    // Validate the budget here so a bad --max-wall/--deadline fails offline, without a key.
    parse_loop_budget(
        args.max_iterations,
        args.max_wall.clone(),
        args.deadline.clone(),
    )?;
    if command == "run"
        && (args.interval.is_some()
            || args.max_iterations.is_some()
            || args.max_wall.is_some()
            || args.deadline.is_some())
    {
        eprintln!("[schedule] note: --run is a one-shot task; budget/interval flags are ignored");
    }
    // Parse --every (offline) into seconds, reusing the --max-wall duration grammar.
    let every_secs = match &every {
        Some(s) => Some(
            autonomy::parse_duration(s)
                .map_err(|e| anyhow::anyhow!("--every: {e}"))?
                .as_secs(),
        ),
        None => None,
    };

    let now = OffsetDateTime::now_utc();
    let id = Uuid::new_v4().to_string();
    let sched = schedule::build_schedule(
        id.clone(),
        schedule::Trigger {
            at: at.as_deref(),
            every_secs,
            cron: cron.as_deref(),
        },
        command,
        payload,
        &args,
        now,
    )
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    if sched.run_at <= schedule::to_rfc3339_utc(now) {
        eprintln!(
            "[schedule] note: {} is not in the future — it fires on the next daemon tick",
            sched.run_at
        );
    }
    open_store()?
        .add_schedule(&sched)
        .context("saving the schedule")?;
    let recur = if let Some(c) = &cron {
        format!(" (cron {c})")
    } else if let Some(e) = &every {
        format!(" (repeats every {e})")
    } else {
        String::new()
    };
    println!(
        "[schedule] added {id} — {command} at {}{recur} (UTC)",
        sched.run_at
    );
    println!("start the scheduler to fire it: berserker schedule run");
    Ok(())
}

/// `berserker schedule rm` — remove a job by id (no key required).
fn schedule_rm(id: &str) -> Result<()> {
    let store = open_store()?;
    if store
        .get_schedule(id)
        .context("looking up the schedule")?
        .is_none()
    {
        eprintln!("no schedule with id '{id}' (see: berserker schedule list)");
        return Ok(());
    }
    store.delete_schedule(id).context("removing the schedule")?;
    println!("[schedule] removed {id}");
    Ok(())
}

/// `berserker schedule list` — all jobs, soonest first (no key required).
fn print_schedules(store: &Store) -> Result<()> {
    let jobs = store.list_schedules().context("listing schedules")?;
    if jobs.is_empty() {
        eprintln!("no scheduled jobs");
        return Ok(());
    }
    for j in jobs {
        let recur = match (j.kind.as_str(), j.spec.as_deref()) {
            ("interval", Some(s)) => format!("every {s}s"),
            ("cron", Some(s)) => format!("cron {s}"),
            (k, _) => k.to_string(),
        };
        println!(
            "{}  {:<9} {:<5} {:<11} {}  {}",
            j.id,
            j.status.as_str(),
            j.command,
            recur,
            j.run_at,
            one_line(&j.payload, 50),
        );
        if let Some(lr) = &j.last_run {
            println!(
                "    last fired {lr}  session {}",
                j.last_session_id.as_deref().unwrap_or("-")
            );
        }
    }
    Ok(())
}

/// Everything a fired scheduled job inherits from the `schedule run` invocation: the
/// redaction channel, display options, and tool posture. The per-job budget/interval
/// come from the schedule's own [`ScheduleArgs`]; this is the global context (so a
/// `--redacted --slayer schedule run` applies that posture to every job it fires).
struct ScheduleFire {
    channel: Arc<RedactionChannel>,
    display: DisplayOpts,
    prompted: bool,
    remember: bool,
    read_only: bool,
    markdown: bool,
}

/// The foreground scheduler (`berserker schedule run`): every `tick` seconds, fire
/// any `pending` job whose `run_at` has arrived — one at a time — then sleep. A fired
/// job runs headless (no TUI) via the same `run_hunt`/`run_loop`/`run_agent` paths as
/// an interactive invocation, so every safety gate applies unchanged. Ctrl-C during
/// the sleep stops the daemon; Ctrl-C during a job stops that job (press again at the
/// next tick to stop the daemon). Jobs fire only while this is running.
async fn run_schedule_daemon(cfg: &Config, fire: ScheduleFire, tick: u64) -> Result<()> {
    // Fail fast if a key is required but absent — before entering the loop / first fire.
    let _ = build_provider(cfg)?;
    let tick = tick.max(1);
    let store = open_store()?;
    let pending = store
        .list_schedules()
        .map(|v| {
            v.iter()
                .filter(|s| s.status == ScheduleStatus::Pending)
                .count()
        })
        .unwrap_or(0);
    eprintln!(
        "{}",
        style::line(
            Role::Prompt,
            &format!(
                "[schedule] daemon up — tick {tick}s, {pending} pending job(s). Ctrl-C to stop."
            ),
            stderr_color()
        )
    );
    loop {
        let now = schedule::to_rfc3339_utc(OffsetDateTime::now_utc());
        let due = match store.list_due_schedules(&now) {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(error = %e, "listing due schedules");
                Vec::new()
            }
        };
        for job in due {
            fire_due_job(cfg, &fire, &store, &job).await;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(tick)) => {}
            _ = tokio::signal::ctrl_c() => {
                eprintln!(
                    "{}",
                    style::line(
                        Role::Prompt,
                        "[schedule] stopped by operator (Ctrl-C)",
                        stderr_color()
                    )
                );
                break;
            }
        }
    }
    Ok(())
}

/// Fire one due job: mark it `running`, run it, then record the outcome — one-shot
/// jobs settle to `done`/`failed`; recurring jobs re-arm their next `run_at`. The
/// spawned session id is captured (directly for a `run`, by diff for `hunt`/`loop`)
/// so the schedule row points at the run it launched. Never propagates an error: a
/// failed job must not take the daemon down.
async fn fire_due_job(cfg: &Config, fire: &ScheduleFire, store: &Store, job: &Schedule) {
    fire_due_job_with(cfg, fire, store, job, &build_provider_for_store).await;
}

async fn fire_due_job_with<F>(
    cfg: &Config,
    fire: &ScheduleFire,
    store: &Store,
    job: &Schedule,
    build: &F,
) where
    F: Fn(&Config, &Store) -> Result<AnyProvider>,
{
    if let Err(e) = store.set_schedule_status(&job.id, ScheduleStatus::Running) {
        tracing::warn!(error = %e, "marking schedule running");
    }
    eprintln!(
        "{}",
        style::line(
            Role::Prompt,
            &format!(
                "[schedule] firing {} — {} {}",
                job.id,
                job.command,
                one_line(&job.payload, 60)
            ),
            stderr_color()
        )
    );

    let before: HashSet<String> = match store.list_sessions() {
        Ok(v) => v.into_iter().map(|s| s.id).collect(),
        Err(_) => HashSet::new(),
    };
    let result = fire_job_with(cfg, fire, store, job, build).await;
    let fired_at = schedule::to_rfc3339_utc(OffsetDateTime::now_utc());

    match result {
        Ok(captured) => {
            let session_id = captured.or_else(|| new_session_id(store, &before));
            // One-shot → next_run None → Done; recurring → re-arm (Slice 7c-iii/iv).
            let (next_status, next_run_at) = match schedule::next_run(
                job.kind,
                job.spec.as_deref(),
                OffsetDateTime::now_utc(),
            ) {
                Some(n) => (ScheduleStatus::Pending, Some(schedule::to_rfc3339_utc(n))),
                None => (ScheduleStatus::Done, None),
            };
            if let Err(e) = store.mark_schedule_fired(
                &job.id,
                &fired_at,
                session_id.as_deref(),
                next_status,
                next_run_at.as_deref(),
            ) {
                tracing::warn!(error = %e, "recording schedule fire");
            }
            let tail = session_id
                .as_deref()
                .map(|s| format!(" — session {s}"))
                .unwrap_or_default();
            eprintln!(
                "{}",
                style::line(
                    Role::Prompt,
                    &format!("[schedule] job {} done{tail}", job.id),
                    stderr_color()
                )
            );
        }
        Err(e) => {
            diagnostics::emit_error(
                ErrorKind::Configuration,
                &[ErrorStage::Orchestrator, ErrorStage::Provider],
            );
            eprintln!(
                "{}",
                style::line(
                    Role::Error,
                    &format!("[schedule] job {} failed: {e:#}", job.id),
                    stderr_color()
                )
            );
            let session_id = new_session_id(store, &before);
            if let Err(e2) = store.mark_schedule_fired(
                &job.id,
                &fired_at,
                session_id.as_deref(),
                ScheduleStatus::Failed,
                None,
            ) {
                tracing::warn!(error = %e2, "recording schedule failure");
            }
        }
    }
}

/// Launch a job's run with the inherited posture + its own budget, headless (no TUI).
/// Returns the spawned session id when this path creates it (a `run`); `hunt`/`loop`
/// create their own session, so the caller recovers the id by diffing the session list.
async fn fire_job_with<F>(
    cfg: &Config,
    fire: &ScheduleFire,
    store: &Store,
    job: &Schedule,
    build: &F,
) -> Result<Option<String>>
where
    F: Fn(&Config, &Store) -> Result<AnyProvider>,
{
    let args: ScheduleArgs = serde_json::from_str(&job.args).unwrap_or_default();
    let budget = parse_loop_budget(
        args.max_iterations,
        args.max_wall.clone(),
        args.deadline.clone(),
    )?;
    match job.command.as_str() {
        "loop" => {
            run_loop_with_store(
                build(cfg, store)?,
                cfg,
                job.payload.clone(),
                LoopOpts {
                    budget,
                    interval: args.interval,
                    display: fire.display,
                    prompted: fire.prompted,
                    remember: fire.remember,
                    read_only: fire.read_only,
                    channel: fire.channel.clone(),
                    log_path: None,
                    tui: false,
                    markdown: fire.markdown,
                },
                store.clone(),
            )
            .await?;
            Ok(None)
        }
        "run" => {
            let id = Uuid::new_v4().to_string();
            store
                .create_session(&id, &job.payload, &cfg.model, cfg.profile.as_str())
                .context("creating the scheduled run session")?;
            run_agent(
                build(cfg, store)?,
                cfg,
                vec![Message::user(job.payload.clone())],
                RunOpts {
                    display: fire.display,
                    prompted: fire.prompted,
                    remember: fire.remember,
                    read_only: fire.read_only,
                    channel: fire.channel.clone(),
                    tui: false,
                    markdown: fire.markdown,
                    log_path: None,
                },
                Some((store.clone(), id.clone(), 0)),
            )
            .await?;
            Ok(Some(id))
        }
        // hunt — and the fail-safe default for any unrecognized command string.
        _ => {
            run_hunt_with_store(
                build(cfg, store)?,
                cfg,
                job.payload.clone(),
                HuntOpts {
                    budget,
                    interval: args.interval,
                    display: fire.display,
                    prompted: fire.prompted,
                    remember: fire.remember,
                    read_only: fire.read_only,
                    channel: fire.channel.clone(),
                    log_path: None,
                    tui: false,
                    markdown: fire.markdown,
                },
                store.clone(),
            )
            .await?;
            Ok(None)
        }
    }
}

/// The newest session id not present in `before` — the run a just-fired `hunt`/`loop`
/// job created (sequential firing guarantees at most one new session between snapshots).
fn new_session_id(store: &Store, before: &HashSet<String>) -> Option<String> {
    store
        .list_sessions()
        .ok()?
        .into_iter()
        .map(|s| s.id)
        .find(|id| !before.contains(id))
}

/// Print findings — across all sessions (newest first) or one session
/// (chronological). Sensitive fields (title, VRT, restraint, attacker goal, PoC
/// path) route through the redaction channel so `--redacted` masks them; counts and
/// the liveness hash are not target data and stay clear. No key required.
fn print_findings(store: &Store, session: Option<&str>, channel: &RedactionChannel) -> Result<()> {
    let findings = match session {
        Some(id) => store.list_findings(id).context("listing findings")?,
        None => store.list_all_findings().context("listing findings")?,
    };
    if findings.is_empty() {
        eprintln!("no findings");
        return Ok(());
    }
    eprintln!("{} finding(s)", findings.len());
    for f in findings {
        // Header: when · session · [kind/status] · native severity · title.
        println!(
            "{}  session {}  [{}/{}]  sev:{}  {}",
            f.created,
            f.session_id,
            f.kind.as_str(),
            f.status.as_str(),
            f.severity.as_str(),
            one_line(&channel.render(&f.title), 66),
        );
        // The code-owned gate verdict (the native "is it real, and how strong?").
        match triage::gate(&f) {
            Verdict::Reportable => println!("    verdict REPORTABLE"),
            Verdict::ChainElement => println!("    verdict chain-element"),
            Verdict::Reject(reasons) => {
                println!("    verdict REJECT");
                for r in reasons {
                    println!("      - {}", channel.render(&r));
                }
            }
        }
        for w in triage::lint(&f) {
            println!("      ~ {w}");
        }
        if !f.vrt_path.trim().is_empty() {
            println!("    VRT {}", channel.render(f.vrt_path.trim()));
        }
        // Impact: the measured count with its denominator + the restraint line.
        let imp = &f.impact;
        if imp.demonstrated_count.is_some() || !imp.restraint.trim().is_empty() {
            let measure = match (imp.demonstrated_count, imp.denominator) {
                (Some(c), Some(d)) => format!("{c}/{d}"),
                (Some(c), None) => format!("{c}"),
                _ => "—".to_string(),
            };
            let restraint = channel.render(imp.restraint.trim());
            println!("    impact {measure}  {}", one_line(&restraint, 80));
        }
        if !f.attacker_goal.trim().is_empty() {
            println!(
                "    goal {}",
                one_line(&channel.render(f.attacker_goal.trim()), 80)
            );
        }
        let ev = &f.evidence;
        if !ev.poc_path.trim().is_empty() {
            let live = match &ev.liveness {
                Some(l) => format!("  (md5 {}, {}b)", l.md5, l.bytes),
                None => String::new(),
            };
            println!("    poc {}{}", channel.render(ev.poc_path.trim()), live);
        }
    }
    Ok(())
}

/// On `resume`, settle any actions a prior autonomous run parked for this session.
/// Interactive (a TTY): the operator approves or dismisses each, and the decision
/// is injected into the transcript so the resumed agent knows (approval only
/// records the decision — berserker never performs the outward action). Non-TTY:
/// list them and leave them parked (fail-safe — never auto-approve). Returns the
/// transcript turns to prepend before continuing.
async fn settle_parked_on_resume(store: &Store, session_id: &str) -> Vec<Message> {
    let items = match store.list_parked_for_session(session_id) {
        Ok(items) => items,
        Err(e) => {
            tracing::warn!(error = %e, "failed to load parked items");
            return Vec::new();
        }
    };
    if items.is_empty() {
        return Vec::new();
    }
    let color = stderr_color();
    eprintln!(
        "{}",
        style::line(
            Role::Prompt,
            &format!("[parked] {} action(s) await your decision", items.len()),
            color
        )
    );

    // Non-interactive resume: show them and leave them parked (fail-safe).
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        for p in &items {
            eprintln!(
                "{}",
                style::line(
                    Role::Prompt,
                    &format!("[parked] {}", one_line(&p.action, 80)),
                    color
                )
            );
        }
        eprintln!(
            "{}",
            style::line(
                Role::Dim,
                "[parked] not a terminal — left parked; resume interactively to settle them",
                color
            )
        );
        return Vec::new();
    }

    let mut turns = Vec::new();
    for p in items {
        eprintln!(
            "\n{}",
            style::line(
                Role::Prompt,
                &format!("[parked] {}", p.action.trim()),
                color
            )
        );
        let detail = p.detail.trim();
        if !detail.is_empty() {
            eprintln!("{}", style::line(Role::Dim, &format!("  {detail}"), color));
        }
        eprint!("  [a]pprove / [d]ismiss / [s]kip (leave parked)? [a/d/S] ");
        let _ = std::io::stderr().flush();
        let answer = tokio::task::spawn_blocking(|| {
            let mut s = String::new();
            let _ = std::io::stdin().read_line(&mut s);
            s
        })
        .await
        .unwrap_or_default();
        match answer.trim().to_ascii_lowercase().as_str() {
            "a" | "approve" | "y" | "yes" => {
                if let Err(e) = store.resolve_parked(&p.id, ParkedStatus::Approved) {
                    tracing::warn!(error = %e, "failed to resolve parked item");
                }
                turns.push(Message::user(format!(
                    "Operator decision on a parked action: APPROVED — \"{}\". You may now \
                     proceed with it as part of this session.",
                    p.action.trim()
                )));
            }
            "d" | "dismiss" | "n" | "no" => {
                if let Err(e) = store.resolve_parked(&p.id, ParkedStatus::Dismissed) {
                    tracing::warn!(error = %e, "failed to resolve parked item");
                }
                turns.push(Message::user(format!(
                    "Operator decision on a parked action: DECLINED — \"{}\". Do not pursue it.",
                    p.action.trim()
                )));
            }
            _ => {
                eprintln!("{}", style::line(Role::Dim, "  left parked", color));
            }
        }
    }
    turns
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
    /// Drop the file-writing tools (`--read-only`).
    read_only: bool,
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
    /// Optional operator notifier: cost-cap warnings also go to Telegram.
    notifier: Option<Notifier>,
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
            notifier: None,
        }
    }

    /// Attach the run's operator notifier (cost warnings go to Telegram too).
    fn with_notifier(mut self, notifier: Notifier) -> Self {
        self.notifier = Some(notifier);
        self
    }
    /// Render `s` for display through the redaction chokepoint (a no-op when off).
    fn red(&self, s: &str) -> String {
        self.channel.render(s)
    }
    fn blocked_command_bodies(&self, name: &str, reason: &str, command: &str) -> (String, String) {
        let blocked = format!("{name} blocked  {}", self.red(reason));
        // The complete command crosses the redaction chokepoint before the
        // deterministic display cap is applied.
        let command = self.red(command);
        let preview = one_line(&command, berserker::agent::BLOCKED_COMMAND_PREVIEW_CHARS);
        (blocked, format!("command: {preview}"))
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
    fn on_blocked_command(&mut self, name: &str, reason: &str, command: &str) {
        self.end_reasoning();
        // Safety blocks and their directly associated command remain visible
        // under --no-tools. Fully quiet output stays fully quiet.
        if self.quiet {
            return;
        }
        let (blocked, command) = self.blocked_command_bodies(name, reason, command);
        eprintln!("{}", style::line(Role::Blocked, &blocked, self.color));
        eprintln!("{}", style::line(Role::Blocked, &command, self.color));
    }
    fn on_context(
        &mut self,
        used: u64,
        threshold: Option<u64>,
        window: u64,
        split: Option<berserker::provider::ContextSplit>,
    ) {
        self.end_reasoning();
        if self.quiet {
            return;
        }
        // Percent is of the full window (0–100%); the fold marker shows where
        // compaction kicks in (`threshold` = min(ceiling, compact_at)).
        let fold = threshold
            .map(|t| format!(" · fold ≥ {}", fmt_tokens(t)))
            .unwrap_or_default();
        let occupancy = match split {
            Some(split) => format!(
                "{} ({} in / {} out)",
                fmt_tokens(used),
                fmt_tokens(split.input_tokens),
                fmt_tokens(split.output_tokens)
            ),
            None => fmt_tokens(used),
        };
        let body = if window > 0 {
            let pct = used
                .saturating_mul(100)
                .checked_div(window)
                .unwrap_or(0)
                .min(100);
            format!(
                "[context] {occupancy} / {} ({pct}%){fold}",
                fmt_tokens(window)
            )
        } else {
            format!("[context] {occupancy} tok{fold}")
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
    fn on_continuation(&mut self, reason: ContinuationReason, attempt: usize, limit: usize) {
        self.end_reasoning();
        if self.quiet {
            return;
        }
        let body = format!("[continuing] {} ({attempt}/{limit})", reason.label());
        eprintln!("{}", style::line(Role::Error, &body, self.color));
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
    fn on_cost_warning(&mut self, spent_usd: f64, cap_usd: f64, percent: u32) {
        self.end_reasoning();
        if self.quiet {
            return;
        }
        let body = format!("[cost] {percent}% of cap — ${spent_usd:.2} of ${cap_usd:.2}");
        eprintln!("{}", style::line(Role::Usage, &body, self.color));
        if let Some(notifier) = &self.notifier {
            let notifier = notifier.clone();
            tokio::spawn(async move {
                notifier
                    .send(NotifyEvent::CostWarning {
                        percent,
                        spent_usd,
                        cap_usd,
                    })
                    .await;
            });
        }
    }
    fn on_refusal(&mut self, category: &str) {
        self.end_reasoning();
        if self.quiet {
            return;
        }
        let body = format!("[refusal] model refused (category: {category})");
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

    #[tokio::test]
    async fn explicit_llama_runtime_normalizes_without_discovery() {
        let mut cfg = Config::resolve(
            config::FileConfig::default(),
            |_| None,
            Overrides {
                profile: Some("llama".into()),
                base_url: Some("http://127.0.0.1:65534".into()),
                model: Some("qwen4-sec-v7".into()),
                context_window: Some(1_048_576),
                ..Default::default()
            },
        )
        .unwrap();
        resolve_llama_config(&mut cfg).await.unwrap();
        assert_eq!(cfg.base_url, "http://127.0.0.1:65534/v1");
        assert_eq!(cfg.model, "qwen4-sec-v7");
        assert_eq!(cfg.context_window, 1_048_576);
        assert!(!cfg.llama_discover_model);
        assert!(!cfg.llama_discover_context_window);
    }

    fn mythos_test_config(monthly_cap_usd: Option<f64>) -> Config {
        Config::resolve(
            config::FileConfig {
                provider: config::ProviderFile {
                    profile: Some("mythos".into()),
                    workspace_id: Some("wrkspc_test".into()),
                    max_cost_usd: Some(10.0),
                    monthly_cap_usd,
                    ..Default::default()
                },
                telegram: config::TelegramFile {
                    enabled: Some(false),
                    ..Default::default()
                },
                prompt: config::PromptFile {
                    project_context: Some(false),
                },
                ..Default::default()
            },
            |_| None,
            Overrides {
                no_telegram: true,
                no_project_context: true,
                no_kiroku: true,
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn fake_mythos_provider(cfg: &Config, store: &Store) -> Result<AnyProvider> {
        let mut bridge = mythos_bridge_config_for_store(cfg, store)?;
        let fixture =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_bridge.py");
        bridge.command = Some(vec!["python3".into(), fixture.display().to_string()]);
        Ok(AnyProvider::Mythos(MythosBridge::new(bridge)))
    }

    struct QuietSink;
    impl EventSink for QuietSink {}

    #[test]
    fn standard_agent_inherits_the_resolved_tool_round_budget() {
        let mut cfg = mythos_test_config(None);
        cfg.max_tool_rounds = 83;
        let store = Store::open_memory().unwrap();
        let (agent, _) = build_agent(
            fake_mythos_provider(&cfg, &store).unwrap(),
            &cfg,
            AgentBuild {
                prompted: false,
                remember: false,
                read_only: false,
                stdin_approval: false,
                approver: None,
                loop_note: None,
                park: None,
                session: None,
                skills: Vec::new(),
                telegram: None,
                fresh_session: true,
            },
        )
        .unwrap();
        assert_eq!(agent.max_tool_rounds(), 83);
    }

    #[test]
    fn session_agent_registers_history_and_notes_tools_respecting_read_only_and_kiroku_only() {
        let cfg = mythos_test_config(None);
        let store = Store::open_memory().unwrap();
        store
            .create_session("s-tools", "task", "m", "mythos")
            .unwrap();

        let (rw_agent, _) = build_agent(
            fake_mythos_provider(&cfg, &store).unwrap(),
            &cfg,
            AgentBuild {
                prompted: false,
                remember: false,
                read_only: false,
                stdin_approval: false,
                approver: None,
                loop_note: None,
                park: None,
                session: Some((store.clone(), "s-tools".into())),
                skills: Vec::new(),
                telegram: None,
                fresh_session: true,
            },
        )
        .unwrap();
        let rw_names = rw_agent.tool_names();
        for expected in [
            "history_list_windows",
            "history_search",
            "history_read_item",
            "note_list",
            "note_read",
            "note_write",
            "note_append",
            "note_search",
        ] {
            assert!(
                rw_names.iter().any(|n| n == expected),
                "missing {expected} in read-write session agent: {rw_names:?}"
            );
        }

        let (ro_agent, _) = build_agent(
            fake_mythos_provider(&cfg, &store).unwrap(),
            &cfg,
            AgentBuild {
                prompted: false,
                remember: false,
                read_only: true,
                stdin_approval: false,
                approver: None,
                loop_note: None,
                park: None,
                session: Some((store.clone(), "s-tools".into())),
                skills: Vec::new(),
                telegram: None,
                fresh_session: true,
            },
        )
        .unwrap();
        let ro_names = ro_agent.tool_names();
        assert!(ro_names.iter().any(|n| n == "history_search"));
        assert!(ro_names.iter().any(|n| n == "note_read"));
        assert!(!ro_names.iter().any(|n| n == "note_write"));
        assert!(!ro_names.iter().any(|n| n == "note_append"));

        // Under --kiroku-only, even an active session must register zero history_* or note_* tools.
        let dir = std::env::temp_dir().join(format!("berserker-ko-c3-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake_kiroku = dir.join("kiroku");
        std::fs::write(&fake_kiroku, "#!/bin/sh\nexit 0\n").unwrap();
        let mut ko_cfg = mythos_test_config(None);
        ko_cfg.kiroku_only = true;
        ko_cfg.kiroku = Some(config::KirokuConfig {
            bin: Some(fake_kiroku.display().to_string()),
            agent_id: Some("deepseek".into()),
        });
        let (ko_agent, _) = build_agent(
            fake_mythos_provider(&ko_cfg, &store).unwrap(),
            &ko_cfg,
            AgentBuild {
                prompted: false,
                remember: false,
                read_only: false,
                stdin_approval: false,
                approver: None,
                loop_note: None,
                park: None,
                session: Some((store.clone(), "s-tools".into())),
                skills: Vec::new(),
                telegram: None,
                fresh_session: true,
            },
        )
        .unwrap();
        for name in ko_agent.tool_names() {
            assert!(
                !name.starts_with("history_") && !name.starts_with("note_"),
                "unexpected history/note tool {name} under --kiroku-only"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kiroku_only_agent_registers_only_kiroku_and_context_tools() {
        let dir = std::env::temp_dir().join(format!("berserker-kiroku-only-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake_kiroku = dir.join("kiroku");
        std::fs::write(&fake_kiroku, "#!/bin/sh\nexit 0\n").unwrap();

        let mut cfg = mythos_test_config(None);
        cfg.kiroku_only = true;
        cfg.kiroku = Some(config::KirokuConfig {
            bin: Some(fake_kiroku.display().to_string()),
            agent_id: Some("deepseek".into()),
        });
        let store = Store::open_memory().unwrap();
        let (agent, project_note) = build_agent(
            fake_mythos_provider(&cfg, &store).unwrap(),
            &cfg,
            AgentBuild {
                prompted: false,
                remember: true,
                read_only: false,
                stdin_approval: false,
                approver: None,
                loop_note: None,
                park: None,
                session: None,
                skills: Vec::new(),
                telegram: None,
                fresh_session: true,
            },
        )
        .unwrap();
        assert!(project_note.is_none());
        let names = agent.tool_names();
        assert!(names.iter().any(|n| n == "kiroku_boot"));
        assert!(names.iter().any(|n| n == "kiroku_record"));
        assert!(names.iter().any(|n| n == "kiroku_pending"));
        for name in &names {
            assert!(
                name.starts_with("kiroku_") || name == "compact" || name == "context_usage",
                "unexpected tool {name:?} exposed under --kiroku-only"
            );
        }
        for forbidden in [
            "shell",
            "read_file",
            "write_file",
            "edit_file",
            "grep",
            "http_fetch",
            "remember",
            "park",
            "skill",
            "tg_notify",
            "bbs_post",
        ] {
            assert!(
                !names.iter().any(|n| n == forbidden),
                "forbidden tool {forbidden:?} must not be registered under --kiroku-only"
            );
        }

        // Missing binary under --kiroku-only must fail fast instead of running with 0 memory tools.
        cfg.kiroku = None;
        let err = build_agent(
            fake_mythos_provider(&cfg, &store).unwrap(),
            &cfg,
            AgentBuild {
                prompted: false,
                remember: false,
                read_only: false,
                stdin_approval: false,
                approver: None,
                loop_note: None,
                park: None,
                session: None,
                skills: Vec::new(),
                telegram: None,
                fresh_session: true,
            },
        )
        .err()
        .expect("--kiroku-only without kiroku binary must fail fast");
        assert!(err.to_string().contains("--kiroku-only"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn run_d4_file_fixture(read_only: bool, path: &std::path::Path) -> Vec<Message> {
        let cfg = mythos_test_config(None);
        let store = Store::open_memory().unwrap();
        let (agent, _) = build_agent(
            fake_mythos_provider(&cfg, &store).unwrap(),
            &cfg,
            AgentBuild {
                prompted: false,
                remember: false,
                read_only,
                stdin_approval: false,
                approver: None,
                loop_note: None,
                park: None,
                session: None,
                skills: Vec::new(),
                telegram: None,
                fresh_session: true,
            },
        )
        .unwrap();
        let mut messages = vec![Message::user(format!("d4 write {}", path.display()))];
        agent.run(&mut messages, &mut QuietSink).await.unwrap();
        messages
    }

    #[tokio::test]
    async fn standard_agent_dispatches_write_and_edit_unless_read_only() {
        let writable = std::env::temp_dir().join(format!(
            "berserker-d4-write-{}-{}.txt",
            std::process::id(),
            Uuid::new_v4()
        ));
        let messages = run_d4_file_fixture(false, &writable).await;
        assert_eq!(std::fs::read_to_string(&writable).unwrap(), "after");
        let called = messages
            .iter()
            .filter_map(|message| message.tool_calls.as_ref())
            .flatten()
            .map(|call| call.function.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(called, ["write_file", "edit_file"]);
        std::fs::remove_file(&writable).unwrap();

        let blocked = std::env::temp_dir().join(format!(
            "berserker-d4-read-only-{}-{}.txt",
            std::process::id(),
            Uuid::new_v4()
        ));
        let messages = run_d4_file_fixture(true, &blocked).await;
        assert!(!blocked.exists());
        assert!(
            messages
                .last()
                .and_then(|message| message.content.as_deref())
                .is_some_and(|text| text.contains("write tools unavailable"))
        );
        assert!(messages.iter().all(|message| message.tool_calls.is_none()));
    }

    #[tokio::test]
    async fn custom_approver_allows_and_remembers_one_outside_path() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingYes(Arc<AtomicUsize>);

        #[async_trait::async_trait]
        impl Approver for CountingYes {
            async fn approve(&self, _prompt: &str) -> bool {
                self.0.fetch_add(1, Ordering::SeqCst);
                true
            }
        }

        let cfg = mythos_test_config(None);
        let store = Store::open_memory().unwrap();
        let approvals = Arc::new(AtomicUsize::new(0));
        let (agent, _) = build_agent(
            fake_mythos_provider(&cfg, &store).unwrap(),
            &cfg,
            AgentBuild {
                prompted: false,
                remember: false,
                read_only: false,
                stdin_approval: false,
                approver: Some(Box::new(CountingYes(approvals.clone()))),
                loop_note: None,
                park: None,
                session: None,
                skills: Vec::new(),
                telegram: None,
                fresh_session: true,
            },
        )
        .unwrap();
        let workspace = std::env::current_dir().unwrap().canonicalize().unwrap();
        let path = workspace.parent().unwrap().join(format!(
            ".berserker-outside-approval-{}-{}.txt",
            std::process::id(),
            Uuid::new_v4()
        ));
        let mut messages = vec![Message::user(format!("d4 write {}", path.display()))];

        agent.run(&mut messages, &mut QuietSink).await.unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after");
        assert_eq!(approvals.load(Ordering::SeqCst), 1);
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn full_tool_agent_keeps_write_access_across_interactive_turns() {
        let cfg = mythos_test_config(None);
        let store = Store::open_memory().unwrap();
        let (agent, _) = build_agent(
            fake_mythos_provider(&cfg, &store).unwrap(),
            &cfg,
            AgentBuild {
                prompted: false,
                remember: false,
                read_only: false,
                stdin_approval: false,
                approver: None,
                loop_note: None,
                park: None,
                session: None,
                skills: Vec::new(),
                telegram: None,
                fresh_session: true,
            },
        )
        .unwrap();
        let paths = [
            std::env::temp_dir().join(format!("berserker-d4-turn1-{}.txt", Uuid::new_v4())),
            std::env::temp_dir().join(format!("berserker-d4-turn2-{}.txt", Uuid::new_v4())),
        ];
        let mut messages = Vec::new();
        for path in &paths {
            messages.push(Message::user(format!("d4 write {}", path.display())));
            agent.run(&mut messages, &mut QuietSink).await.unwrap();
            assert_eq!(std::fs::read_to_string(path).unwrap(), "after");
            std::fs::remove_file(path).unwrap();
        }
        assert_eq!(
            messages
                .iter()
                .filter_map(|message| message.tool_calls.as_ref())
                .flatten()
                .filter(|call| call.function.name == "write_file")
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn promoted_legacy_mythos_chat_replays_through_full_tool_agent() {
        let cfg = mythos_test_config(None);
        let store = Store::open_memory().unwrap();
        let mut bridge = mythos_bridge_config_for_store(&cfg, &store).unwrap();
        bridge.command = Some(vec![
            "python3".into(),
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/fake_bridge.py")
                .display()
                .to_string(),
        ]);
        let mut legacy = berserker::mythos_chat::MythosChat::create(bridge, store.clone()).unwrap();
        legacy.turn("hello", &mut QuietSink).await.unwrap();
        legacy.close().await;
        let id = legacy.id().to_owned();
        assert_eq!(store.message_count(&id).unwrap(), 2);
        assert!(store.mythos_chat_needs_promotion(&id).unwrap());
        assert!(store.promote_mythos_chat(&id).unwrap());

        let mut messages = store.load_messages(&id).unwrap();
        let path = std::env::temp_dir().join(format!(
            "berserker-d4-promoted-{}-{}.txt",
            std::process::id(),
            Uuid::new_v4()
        ));
        let user = Message::user(format!("d4 write {}", path.display()));
        store
            .append_message(&id, messages.len() as i64, &user)
            .unwrap();
        messages.push(user);
        let provider = fake_mythos_provider(&cfg, &store).unwrap();
        provider.set_session_id(&id);
        let (agent, _) = build_agent(
            provider,
            &cfg,
            AgentBuild {
                prompted: false,
                remember: false,
                read_only: false,
                stdin_approval: false,
                approver: None,
                loop_note: None,
                park: None,
                session: None,
                skills: Vec::new(),
                telegram: None,
                fresh_session: true,
            },
        )
        .unwrap();
        let recorder: Arc<dyn Recorder> = Arc::new(SqliteRecorder::new(
            store.clone(),
            id.clone(),
            messages.len() as i64,
        ));
        let agent = agent.with_recorder(recorder);
        agent.run(&mut messages, &mut QuietSink).await.unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after");
        assert_eq!(store.load_messages(&id).unwrap().len(), messages.len());
        assert!(!store.mythos_chat_needs_promotion(&id).unwrap());
        std::fs::remove_file(path).unwrap();
    }

    fn autonomy_display() -> DisplayOpts {
        DisplayOpts {
            stream: false,
            quiet: true,
            no_thinking: true,
            no_tools: true,
        }
    }

    fn loop_test_opts(max_iterations: u64) -> LoopOpts {
        LoopOpts {
            budget: Budget {
                max_iterations: Some(max_iterations),
                ..Budget::default()
            },
            interval: None,
            display: autonomy_display(),
            prompted: false,
            remember: false,
            read_only: true,
            channel: chan(false),
            log_path: None,
            tui: false,
            markdown: false,
        }
    }

    fn hunt_test_opts(max_iterations: u64) -> HuntOpts {
        HuntOpts {
            budget: Budget {
                max_iterations: Some(max_iterations),
                ..Budget::default()
            },
            interval: None,
            display: autonomy_display(),
            prompted: false,
            remember: false,
            read_only: true,
            channel: chan(false),
            log_path: None,
            tui: false,
            markdown: false,
        }
    }

    fn transcript_text(store: &Store, id: &str) -> String {
        store
            .load_messages(id)
            .unwrap()
            .into_iter()
            .filter_map(|message| message.content)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn mythos_plain_loop_and_hunt_run_bounded_and_persist() {
        let cfg = mythos_test_config(None);

        let loop_store = Store::open_memory().unwrap();
        run_loop_with_store(
            fake_mythos_provider(&cfg, &loop_store).unwrap(),
            &cfg,
            "bounded loop fixture".into(),
            loop_test_opts(2),
            loop_store.clone(),
        )
        .await
        .unwrap();
        let loop_sessions = loop_store.list_sessions().unwrap();
        assert_eq!(loop_sessions.len(), 1);
        assert_eq!(loop_sessions[0].status, SessionStatus::Running);
        assert!(loop_store.message_count(&loop_sessions[0].id).unwrap() >= 4);

        let hunt_store = Store::open_memory().unwrap();
        run_hunt_with_store(
            fake_mythos_provider(&cfg, &hunt_store).unwrap(),
            &cfg,
            "autonomy done".into(),
            hunt_test_opts(3),
            hunt_store.clone(),
        )
        .await
        .unwrap();
        let hunt = hunt_store.list_sessions().unwrap().remove(0);
        assert_eq!(hunt.status, SessionStatus::Done);
        assert!(
            !transcript_text(&hunt_store, &hunt.id).contains(autonomy::ASSESSMENT_REQUEST),
            "ephemeral assessment leaked into SQLite"
        );
    }

    #[tokio::test]
    async fn mythos_work_and_assessment_provider_stops_skip_follow_ups() {
        let cfg = mythos_test_config(None);
        for (goal, expected) in [
            ("autonomy cap work", SessionStatus::CostCap),
            ("autonomy refuse work", SessionStatus::Refused),
            ("autonomy cap assessment", SessionStatus::CostCap),
            ("autonomy refuse assessment", SessionStatus::Refused),
            ("autonomy auth work", SessionStatus::AuthRequired),
            ("autonomy auth assessment", SessionStatus::AuthRequired),
        ] {
            let store = Store::open_memory().unwrap();
            run_hunt_with_store(
                fake_mythos_provider(&cfg, &store).unwrap(),
                &cfg,
                goal.into(),
                hunt_test_opts(2),
                store.clone(),
            )
            .await
            .unwrap();
            let session = store.list_sessions().unwrap().remove(0);
            assert_eq!(session.status, expected, "{goal}");
            let text = transcript_text(&store, &session.id);
            assert!(!text.contains(autonomy::SETTLEMENT_NUDGE), "{goal}: {text}");
            assert!(!text.contains(autonomy::CONTINUE_NUDGE), "{goal}: {text}");
        }
    }

    #[tokio::test]
    async fn mythos_hunt_persists_tool_progress_park_and_non_cost_settlement() {
        let cfg = mythos_test_config(None);

        let progress_store = Store::open_memory().unwrap();
        run_hunt_with_store(
            fake_mythos_provider(&cfg, &progress_store).unwrap(),
            &cfg,
            "autonomy tool progress".into(),
            hunt_test_opts(1),
            progress_store.clone(),
        )
        .await
        .unwrap();
        let progress = progress_store.list_sessions().unwrap().remove(0);
        let messages = progress_store.load_messages(&progress.id).unwrap();
        assert!(messages.iter().any(|message| {
            message.tool_calls.as_ref().is_some_and(|calls| {
                calls
                    .iter()
                    .any(|call| call.function.name == "context_usage")
            })
        }));
        assert!(
            transcript_text(&progress_store, &progress.id).contains(autonomy::SETTLEMENT_NUDGE)
        );

        let park_store = Store::open_memory().unwrap();
        run_hunt_with_store(
            fake_mythos_provider(&cfg, &park_store).unwrap(),
            &cfg,
            "autonomy park".into(),
            hunt_test_opts(1),
            park_store.clone(),
        )
        .await
        .unwrap();
        let parked = park_store.list_parked_open().unwrap();
        assert_eq!(parked.len(), 1);
        assert_eq!(parked[0].action, "submit fixture report");
    }

    #[tokio::test]
    async fn mythos_hunt_exercises_pivot_and_blocked_decisions() {
        let cfg = mythos_test_config(None);
        let pivot_store = Store::open_memory().unwrap();
        run_hunt_with_store(
            fake_mythos_provider(&cfg, &pivot_store).unwrap(),
            &cfg,
            "autonomy pivot".into(),
            hunt_test_opts(4),
            pivot_store.clone(),
        )
        .await
        .unwrap();
        let pivot = pivot_store.list_sessions().unwrap().remove(0);
        assert!(
            transcript_text(&pivot_store, &pivot.id).contains(autonomy::PIVOT_NUDGE),
            "the third repeated focus must inject the code-owned pivot"
        );

        let blocked_store = Store::open_memory().unwrap();
        run_hunt_with_store(
            fake_mythos_provider(&cfg, &blocked_store).unwrap(),
            &cfg,
            "autonomy blocked".into(),
            hunt_test_opts(3),
            blocked_store.clone(),
        )
        .await
        .unwrap();
        let blocked = blocked_store.list_sessions().unwrap().remove(0);
        assert_eq!(blocked.status, SessionStatus::Running);
        assert!(!transcript_text(&blocked_store, &blocked.id).contains(autonomy::SETTLEMENT_NUDGE));
    }

    fn capture_relay(expected_requests: usize) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let mut requests = Vec::new();
            while requests.len() < expected_requests && std::time::Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        socket
                            .set_read_timeout(Some(Duration::from_millis(500)))
                            .unwrap();
                        let mut bytes = Vec::new();
                        let mut chunk = [0_u8; 4096];
                        loop {
                            match socket.read(&mut chunk) {
                                Ok(0) => break,
                                Ok(n) => {
                                    bytes.extend_from_slice(&chunk[..n]);
                                    if let Some(header_end) =
                                        bytes.windows(4).position(|window| window == b"\r\n\r\n")
                                    {
                                        let headers =
                                            String::from_utf8_lossy(&bytes[..header_end + 4]);
                                        let content_len = headers
                                            .lines()
                                            .find_map(|line| {
                                                line.to_ascii_lowercase()
                                                    .strip_prefix("content-length:")
                                                    .and_then(|value| {
                                                        value.trim().parse::<usize>().ok()
                                                    })
                                            })
                                            .unwrap_or(0);
                                        if bytes.len() >= header_end + 4 + content_len {
                                            break;
                                        }
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        requests.push(String::from_utf8_lossy(&bytes).into_owned());
                        let _ = socket.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                        );
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            requests
        });
        (format!("http://{address}"), handle)
    }

    #[tokio::test]
    async fn mythos_hunt_sends_start_finding_and_end_notifications() {
        let (url, relay) = capture_relay(5); // health + channel registration + lifecycle
        let mut cfg = mythos_test_config(None);
        cfg.telegram = Some(config::TelegramConfig {
            url,
            channel: "fixture".into(),
            poll_secs: 30,
            inbound: false,
        });
        let store = Store::open_memory().unwrap();
        run_hunt_with_store(
            fake_mythos_provider(&cfg, &store).unwrap(),
            &cfg,
            "autonomy done".into(),
            hunt_test_opts(2),
            store,
        )
        .await
        .unwrap();
        let requests = relay.join().unwrap();
        assert_eq!(requests.len(), 5, "{requests:#?}");
        let sent = requests.join("\n");
        assert!(sent.contains("hunt started"), "{sent}");
        assert!(sent.contains("finding banked"), "{sent}");
        assert!(sent.contains("hunt ended"), "{sent}");
    }

    fn schedule_fire_fixture() -> ScheduleFire {
        ScheduleFire {
            channel: chan(false),
            display: autonomy_display(),
            prompted: false,
            remember: false,
            read_only: true,
            markdown: false,
        }
    }

    fn scheduled_fixture(
        id: &str,
        command: &str,
        payload: &str,
        args: ScheduleArgs,
        recurring: bool,
    ) -> Schedule {
        let now = OffsetDateTime::now_utc();
        schedule::build_schedule(
            id.to_string(),
            schedule::Trigger {
                at: (!recurring).then_some("+1s"),
                every_secs: recurring.then_some(60),
                cron: None,
            },
            command,
            payload.to_string(),
            &args,
            now,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn scheduled_mythos_run_loop_hunt_fire_sequentially_and_link_sessions() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cfg = mythos_test_config(None);
        let store = Store::open_memory().unwrap();
        let fire = schedule_fire_fixture();
        let builds = AtomicUsize::new(0);
        let build = |cfg: &Config, store: &Store| {
            builds.fetch_add(1, Ordering::SeqCst);
            fake_mythos_provider(cfg, store)
        };
        let mut recurring = scheduled_fixture(
            "loop-recurring",
            "loop",
            "recurring scheduled loop",
            ScheduleArgs {
                max_iterations: Some(1),
                ..Default::default()
            },
            true,
        );
        recurring.run_at =
            schedule::to_rfc3339_utc(OffsetDateTime::now_utc() - time::Duration::seconds(1));
        let jobs = [
            scheduled_fixture("run-1", "run", "hello", ScheduleArgs::default(), false),
            scheduled_fixture(
                "loop-1",
                "loop",
                "bounded scheduled loop",
                ScheduleArgs {
                    max_iterations: Some(1),
                    ..Default::default()
                },
                false,
            ),
            scheduled_fixture(
                "hunt-1",
                "hunt",
                "autonomy done",
                ScheduleArgs {
                    max_iterations: Some(2),
                    ..Default::default()
                },
                false,
            ),
            recurring,
        ];
        for job in &jobs {
            store.add_schedule(job).unwrap();
            fire_due_job_with(&cfg, &fire, &store, job, &build).await;
        }

        assert_eq!(builds.load(Ordering::SeqCst), jobs.len());
        let rows = store.list_schedules().unwrap();
        for row in &rows {
            let expected = if row.id == "loop-recurring" {
                ScheduleStatus::Pending
            } else {
                ScheduleStatus::Done
            };
            assert_eq!(row.status, expected, "{}", row.id);
            let session_id = row.last_session_id.as_deref().expect("session linkage");
            let meta = store
                .load_meta(session_id)
                .unwrap()
                .expect("linked session");
            assert_eq!(meta.profile, "mythos");
            assert!(row.last_run.is_some());
        }
        assert!(
            rows.iter()
                .find(|row| row.id == "loop-recurring")
                .unwrap()
                .run_at
                > jobs[3].run_at
        );
    }

    #[tokio::test]
    async fn scheduled_mythos_cap_refusal_and_failure_have_stored_outcomes() {
        let cfg = mythos_test_config(None);
        let store = Store::open_memory().unwrap();
        let fire = schedule_fire_fixture();
        let build = |cfg: &Config, store: &Store| fake_mythos_provider(cfg, store);

        for (id, payload, expected) in [
            ("cap", "autonomy cap work", SessionStatus::CostCap),
            ("refusal", "autonomy refuse work", SessionStatus::Refused),
            (
                "auth-required",
                "autonomy auth work",
                SessionStatus::AuthRequired,
            ),
        ] {
            let job = scheduled_fixture(id, "run", payload, ScheduleArgs::default(), false);
            store.add_schedule(&job).unwrap();
            fire_due_job_with(&cfg, &fire, &store, &job, &build).await;
            let row = store.get_schedule(id).unwrap().unwrap();
            assert_eq!(row.status, ScheduleStatus::Done);
            let meta = store
                .load_meta(row.last_session_id.as_deref().unwrap())
                .unwrap()
                .unwrap();
            assert_eq!(meta.status, expected);
        }

        let failed = scheduled_fixture("failed", "run", "hello", ScheduleArgs::default(), false);
        store.add_schedule(&failed).unwrap();
        let fail_build = |_cfg: &Config, _store: &Store| -> Result<AnyProvider> {
            anyhow::bail!("deterministic provider construction failure")
        };
        fire_due_job_with(&cfg, &fire, &store, &failed, &fail_build).await;
        assert_eq!(
            store.get_schedule("failed").unwrap().unwrap().status,
            ScheduleStatus::Failed
        );
    }

    #[tokio::test]
    async fn scheduled_mythos_gets_fresh_run_caps_and_rechecks_monthly_spend() {
        async fn fire_allowance_pair(cfg: &Config) -> Vec<String> {
            let store = Store::open_memory().unwrap();
            let fire = schedule_fire_fixture();
            let build = |cfg: &Config, store: &Store| fake_mythos_provider(cfg, store);
            for id in ["allow-1", "allow-2"] {
                let job = scheduled_fixture(id, "run", "allowance", ScheduleArgs::default(), false);
                store.add_schedule(&job).unwrap();
                fire_due_job_with(cfg, &fire, &store, &job, &build).await;
            }
            let mut replies = store
                .list_schedules()
                .unwrap()
                .into_iter()
                .map(|row| {
                    let id = row.last_session_id.unwrap();
                    store
                        .load_messages(&id)
                        .unwrap()
                        .last()
                        .and_then(|message| message.content.clone())
                        .unwrap()
                })
                .collect::<Vec<_>>();
            replies.sort();
            replies
        }

        assert_eq!(
            fire_allowance_pair(&mythos_test_config(None)).await,
            ["allowance:10.0", "allowance:10.0"]
        );
        assert_eq!(
            fire_allowance_pair(&mythos_test_config(Some(1.0))).await,
            ["allowance:0.9999", "allowance:1.0"]
        );
    }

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

    #[test]
    fn mythos_autonomy_commands_are_exposed_on_the_cli() {
        for argv in [
            vec![
                "berserker",
                "--mythos",
                "loop",
                "task",
                "--max-iterations",
                "1",
            ],
            vec![
                "berserker",
                "--mythos",
                "hunt",
                "--goal",
                "goal",
                "--max-iterations",
                "1",
            ],
            vec!["berserker", "--mythos", "schedule", "run", "--tick", "1"],
        ] {
            let cli = Cli::try_parse_from(argv).unwrap();
            assert!(cli.mythos);
            assert!(matches!(
                cli.command,
                Some(Commands::Loop { .. })
                    | Some(Commands::Hunt { .. })
                    | Some(Commands::Schedule {
                        action: ScheduleCmd::Run { .. }
                    })
            ));
        }
    }

    #[test]
    fn diagnostics_are_defaulted_only_for_model_facing_commands() {
        assert_eq!(
            diagnostic_command(&None),
            Some(DiagnosticCommand::Interactive)
        );
        assert_eq!(
            diagnostic_command(&Some(Commands::Chat {
                prompt: "hello".into(),
            })),
            Some(DiagnosticCommand::Chat)
        );
        assert_eq!(diagnostic_command(&Some(Commands::Sessions)), None);
        assert_eq!(
            diagnostic_command(&Some(Commands::Schedule {
                action: ScheduleCmd::Run { tick: 30 },
            })),
            Some(DiagnosticCommand::ScheduleDaemon)
        );
        assert_eq!(
            diagnostic_command(&Some(Commands::Schedule {
                action: ScheduleCmd::List,
            })),
            None
        );
    }

    #[test]
    fn effective_cost_cap_takes_the_minimum_and_refuses_at_zero() {
        assert_eq!(effective_cost_cap(50.0, None, 0.0).unwrap(), Some(50.0));
        assert_eq!(effective_cost_cap(0.0, None, 0.0).unwrap(), None);
        assert_eq!(
            effective_cost_cap(50.0, Some(100.0), 60.0).unwrap(),
            Some(40.0)
        );
        assert_eq!(
            effective_cost_cap(10.0, Some(100.0), 60.0).unwrap(),
            Some(10.0)
        );
        assert_eq!(
            effective_cost_cap(0.0, Some(100.0), 60.0).unwrap(),
            Some(40.0)
        );
        assert!(effective_cost_cap(0.0, Some(100.0), 100.0).is_err());
        assert!(effective_cost_cap(50.0, Some(100.0), 120.0).is_err());
    }

    #[test]
    fn every_matching_session_resumes_through_the_transcript_agent() {
        assert!(resume_route(Profile::Mythos, "mythos", "chat-1").is_ok());
        assert!(resume_route(Profile::Mythos, "mythos", "hunt-1").is_ok());
        assert!(resume_route(Profile::Deepseek, "deepseek", "run-1").is_ok());
    }

    #[test]
    fn resume_profile_mismatch_has_a_precise_command_hint() {
        let mythos = resume_route(Profile::Deepseek, "mythos", "hunt-1")
            .unwrap_err()
            .to_string();
        assert!(
            mythos.contains("berserker --mythos resume hunt-1"),
            "{mythos}"
        );

        let openai = resume_route(Profile::Mythos, "openai", "run-1")
            .unwrap_err()
            .to_string();
        assert!(
            openai.contains("berserker --profile openai resume run-1"),
            "{openai}"
        );

        let saved = resume_route(Profile::Deepseek, "mythos", "chat-1")
            .unwrap_err()
            .to_string();
        assert!(
            saved.contains("berserker --mythos resume chat-1"),
            "{saved}"
        );
    }

    #[test]
    fn bare_mythos_session_is_generic_and_persisted() {
        let cfg = mythos_test_config(None);
        let store = Store::open_memory().unwrap();
        let id = create_interactive_session(&store, &cfg).unwrap();
        let meta = store.load_meta(&id).unwrap().unwrap();
        assert_eq!(meta.profile, "mythos");
        assert_eq!(meta.task, "Interactive chat");
        assert!(!store.mythos_chat_needs_promotion(&id).unwrap());
    }

    #[test]
    fn interactive_auto_persistence_covers_mythos_llama_and_deepseek() {
        assert!(should_auto_persist_interactive(Profile::Mythos));
        assert!(should_auto_persist_interactive(Profile::Llama));
        assert!(should_auto_persist_interactive(Profile::Deepseek));
        assert!(!should_auto_persist_interactive(Profile::Openai));
        assert_eq!(
            resume_command_for(Profile::Mythos, "s1"),
            "berserker --mythos resume s1"
        );
        assert_eq!(
            resume_command_for(Profile::Llama, "s2"),
            "berserker --llama resume s2"
        );
        assert_eq!(
            resume_command_for(Profile::Deepseek, "s3"),
            "berserker resume s3"
        );
        assert_eq!(
            resume_command_for(Profile::Openrouter, "s4"),
            "berserker --profile openrouter resume s4"
        );
    }

    #[test]
    fn build_provider_disables_wire_reasoning_replay_and_preserves_summary_tools_for_llama() {
        use berserker::provider::Provider;

        let llama_cfg = Config::resolve(
            config::FileConfig::default(),
            |_| None,
            Overrides {
                profile: Some("llama".into()),
                model: Some("son-of-anton-v7".into()),
                ..Overrides::default()
            },
        )
        .unwrap();
        let AnyProvider::OpenAi(llama_provider) = build_provider(&llama_cfg).unwrap() else {
            panic!("expected OpenAiCompatible for llama profile");
        };
        assert!(!llama_provider.replays_reasoning());
        assert_eq!(
            llama_provider.reasoning_replay_mode(),
            ReasoningReplay::AfterLastUser
        );
        assert!(llama_provider.preserve_tools_on_summary());

        let ds_cfg = Config::resolve(
            config::FileConfig::default(),
            |k| (k == "DEEPSEEK_API_KEY").then_some("test-key".into()),
            Overrides {
                profile: Some("deepseek".into()),
                ..Overrides::default()
            },
        )
        .unwrap();
        let AnyProvider::OpenAi(ds_provider) = build_provider(&ds_cfg).unwrap() else {
            panic!("expected OpenAiCompatible for deepseek profile");
        };
        assert!(ds_provider.replays_reasoning());
        assert_eq!(ds_provider.reasoning_replay_mode(), ReasoningReplay::All);
        assert!(!ds_provider.preserve_tools_on_summary());
    }

    #[test]
    fn banner_wanted_for_interactive_not_utility() {
        assert!(banner_wanted(&None)); // bare `berserker`
        assert!(banner_wanted(&Some(Commands::Repl)));
        assert!(!banner_wanted(&Some(Commands::Sessions)));
        assert!(!banner_wanted(&Some(Commands::Parked)));
        assert!(!banner_wanted(&Some(Commands::Sandbox)));
    }

    #[test]
    fn inbound_channels_adds_global_and_dedups() {
        assert_eq!(inbound_channels("berserker"), ["berserker", "global"]);
        assert_eq!(inbound_channels("hunt-acme"), ["hunt-acme", "global"]);
        // Already the catch-all ⇒ no duplicate.
        assert_eq!(inbound_channels("global"), ["global"]);
    }

    #[tokio::test]
    async fn inbound_poller_is_opt_in_off_paths_do_not_poll() {
        // Default config: Telegram active, inbound steering OFF (opt-in, Slice 5g-iv).
        let cfg = Config::resolve(
            config::FileConfig::default(),
            |_| None,
            Overrides::default(),
        )
        .unwrap();
        assert!(
            !cfg.telegram.as_ref().unwrap().inbound,
            "inbound must be off by default"
        );

        // Relay down (no client) ⇒ nothing spawned, no note.
        let (rx, guard, note) = spawn_inbound_poller(&cfg, &None).await;
        assert!(rx.is_none() && guard.is_none() && note.is_none());

        // Client present but inbound OFF ⇒ still nothing, and no network touched: the
        // off-branch returns before `discard_stale` / the poll task.
        let client = Some(Arc::new(
            TgClient::new("127.0.0.1:5000", "berserker".into(), 0.0).unwrap(),
        ));
        let (rx, guard, note) = spawn_inbound_poller(&cfg, &client).await;
        assert!(
            rx.is_none() && guard.is_none() && note.is_none(),
            "inbound off ⇒ no poller even with a live client"
        );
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

    #[test]
    fn plain_blocked_command_preview_ignores_no_tools_and_redacts_before_eliding() {
        let sink = TtySink::new(opts(false, false, true), chan(true));
        assert!(!sink.show_tools && !sink.quiet);
        let raw = format!("cd /tmp/work\n&& curl https://acme.com/{}", "x".repeat(400));
        let (blocked, command) = sink.blocked_command_bodies("shell", "blocked for acme.com", &raw);

        assert!(!blocked.contains("acme.com"), "{blocked}");
        assert!(!command.contains("acme.com"), "{command}");
        assert!(command.starts_with("command: "), "{command}");
        assert!(!command.contains('\n'), "{command}");
        assert!(command.ends_with('…'), "{command}");
        assert!(
            command.strip_prefix("command: ").unwrap().chars().count()
                <= berserker::agent::BLOCKED_COMMAND_PREVIEW_CHARS + 1,
            "{command}"
        );

        let off = TtySink::new(opts(false, false, true), chan(false));
        let (_, command) = off.blocked_command_bodies(
            "shell",
            "policy",
            "cd /tmp/work\n&& rm -rf scratch && echo done",
        );
        assert_eq!(
            command,
            "command: cd /tmp/work && rm -rf scratch && echo done"
        );
    }
}
