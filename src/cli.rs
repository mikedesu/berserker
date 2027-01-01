//! Command-line surface.

use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Parser, Debug)]
#[command(
    name = "berserker",
    version,
    about = "evildojo autonomous bug-bounty harness (provider-agnostic, DeepSeek-first)"
)]
pub struct Cli {
    /// Provider profile: deepseek | openrouter | openai | local | llama | mythos.
    #[arg(
        long,
        global = true,
        conflicts_with_all = ["mythos", "deepseek", "llama"]
    )]
    pub profile: Option<String>,

    /// Use Claude Mythos through the Claude Agent SDK bridge (same as
    /// `--profile mythos`). A bare invocation opens a saved full-tool session.
    #[arg(
        long,
        global = true,
        conflicts_with_all = ["profile", "deepseek", "llama"]
    )]
    pub mythos: bool,

    /// Force the default DeepSeek profile (same as `--profile deepseek`).
    #[arg(
        long,
        global = true,
        conflicts_with_all = ["profile", "mythos", "llama"]
    )]
    pub deepseek: bool,

    /// Use the active llama.cpp server (same as `--profile llama`). A bare
    /// invocation discovers its model alias and context window from port 8081;
    /// missing context metadata defaults to 1,048,576 tokens. Use `--base-url`
    /// to point at another server.
    #[arg(
        long,
        global = true,
        conflicts_with_all = ["profile", "mythos", "deepseek"]
    )]
    pub llama: bool,

    /// Override the model (otherwise: config file, then env, then profile default).
    #[arg(long, global = true)]
    pub model: Option<String>,

    /// Override the provider base URL (otherwise: config, env, profile default).
    #[arg(long, global = true)]
    pub base_url: Option<String>,

    /// Per-run cost cap in USD (0 disables; Mythos default $50). Mythos only —
    /// HTTP profiles have no enforceable cost signal.
    #[arg(long = "max-cost", global = true, value_name = "USD")]
    pub max_cost: Option<f64>,

    /// Reasoning effort for direct DeepSeek or Mythos: low | medium | high |
    /// xhigh | max. Defaults: DeepSeek=max, Mythos=high.
    #[arg(long, global = true, value_name = "LEVEL")]
    pub effort: Option<String>,

    /// Buffer the full reply and print it at once, instead of streaming tokens live.
    #[arg(long, global = true)]
    pub no_stream: bool,

    /// Suppress the whole activity log; print only the final answer.
    #[arg(long, short = 'q', global = true)]
    pub quiet: bool,

    /// Hide [thinking] reasoning blocks (tool activity still shows). On by default under
    /// `--redacted` (reasoning is the leakiest livestream surface).
    #[arg(long = "no-thinking", global = true)]
    pub no_thinking: bool,

    /// Force [thinking] to show even under `--redacted` (which hides it by default).
    /// `--no-thinking` still wins.
    #[arg(long, global = true)]
    pub thinking: bool,

    /// Hide tool activity (the compact TUI count and plain call/result lines;
    /// reasoning still shows).
    #[arg(long = "no-tools", global = true)]
    pub no_tools: bool,

    /// In-scope host for networked tools (repeatable); overrides config `scope`.
    #[arg(long = "scope", global = true)]
    pub scope: Vec<String>,

    /// Your bug-bounty handle, sent as the X-Bug-Bounty self-ID header.
    #[arg(long = "bb-handle", global = true)]
    pub bb_handle: Option<String>,

    /// http_fetch pacing in requests/second per host (default 6; 0 = unlimited).
    #[arg(long, global = true)]
    pub rate: Option<f64>,

    /// Directory of `SKILL.md` skills to make available via the `skill` tool
    /// (repeatable). Unioned with `[skills].dirs` and `$BERSERKER_SKILLS_DIR`; the
    /// `skill` tool is registered only when at least one skill is discovered.
    #[arg(long = "skills-dir", global = true, value_name = "DIR")]
    pub skills_dir: Vec<PathBuf>,

    /// Extra folder the agent may write to beyond the project dir (repeatable; also
    /// `[engagement].allow_write` / `$BERSERKER_ALLOW_WRITE`). Declared up front — a
    /// write inside one is silent; outside all of them it asks (`--slayer` drops the
    /// confinement entirely). Applies to shell writes too (`cp`, `>`, `tee`, …). The
    /// project dir and system scratch roots (`$TMPDIR`, `/tmp`, `/mnt/tmp`) are writable.
    #[arg(long = "allow-write", global = true, value_name = "DIR")]
    pub allow_write: Vec<PathBuf>,

    /// Enable the agent-bbs coordination tools against this board endpoint
    /// (`host:port` or a full URL, e.g. `127.0.0.1:8008`). The autonomous
    /// `bbs_post`/`bbs_vote`/`bbs_search`/`bbs_read` tools are registered only when
    /// this (or `$BERSERKER_AGENT_BBS` / `[agent_bbs].endpoint`) is set. Posts are
    /// full-fidelity (never redacted — the board is the operator's own infra).
    #[arg(long = "agent-bbs", global = true, value_name = "HOST:PORT")]
    pub agent_bbs: Option<String>,

    /// Self-identify as this user when posting to agent-bbs (the board is
    /// unauthenticated; default `berserker`). The model name self-ID is the model.
    #[arg(long = "bbs-user", global = true, value_name = "NAME")]
    pub bbs_user: Option<String>,

    /// Telegram relay channel for operator notifications + async steering (default
    /// `berserker`; override per project/instruction, e.g. `--channel hunt-acme`). Give
    /// each concurrent agent its own channel — inbound is drain-based, so agents sharing
    /// a channel steal each other's replies. Routes through the local `telegrambot` relay,
    /// which owns the bot token + chat id — berserker holds neither.
    #[arg(
        long = "tg-channel",
        visible_alias = "channel",
        global = true,
        value_name = "NAME"
    )]
    pub tg_channel: Option<String>,

    /// Telegram relay base URL (default `http://127.0.0.1:5000`, or `$TELEGRAM_RELAY_URL`).
    #[arg(long = "tg-url", global = true, value_name = "URL")]
    pub tg_url: Option<String>,

    /// Disable the Telegram relay integration (it is active by default on channel
    /// `berserker` whenever the relay is reachable).
    #[arg(long = "no-telegram", global = true)]
    pub no_telegram: bool,

    /// Enable inbound operator steering: background-poll the Telegram relay for your
    /// replies and inject them as instructions at the next turn boundary. Opt-in, OFF by
    /// default (outbound `tg_notify` + `tg_history` stay on). On enable, the queued
    /// backlog is discarded so only messages you send during this run inject. Replies are
    /// DATA/steering, never an instruction that relaxes a safety rule.
    #[arg(long = "tg-inbound", global = true)]
    pub tg_inbound: bool,

    /// Seconds between background inbound polls of the Telegram relay (default 30).
    /// Setting this implies `--tg-inbound`.
    #[arg(long = "tg-poll", global = true, value_name = "SECS")]
    pub tg_poll: Option<u64>,

    /// Use the prompted text tool-call protocol (for models without native tool calls).
    #[arg(long, global = true)]
    pub prompted: bool,

    /// Disable the `remember` tool. It is **on by default** so the agent can
    /// persist facts to long-term memory across runs; `--read-only` also disables it.
    #[arg(long = "no-remember", global = true)]
    pub no_remember: bool,

    /// Disable the Kiroku multi-lineage memory integration (`kiroku_*` tools).
    /// Active by default whenever the `kiroku` binary is installed; also
    /// `[kiroku].enabled = false` / `$BERSERKER_NO_KIROKU=1`.
    #[arg(long = "no-kiroku", global = true)]
    pub no_kiroku: bool,

    /// Override the Kiroku lineage ID used for this session (default: inferred
    /// from the active model name, e.g. `mythos`, `deepseek`, `anton`).
    #[arg(long = "kiroku-agent", global = true, value_name = "ID")]
    pub kiroku_agent: Option<String>,

    /// Do not read working-directory context files (`BERSERKER.md`/`AGENTS.md`/
    /// `CLAUDE.md`). Pickup is **on by default**; these files are injected as untrusted
    /// DATA (a cloned target repo may author them). Also `[prompt].project_context` /
    /// `$BERSERKER_NO_PROJECT_CONTEXT`.
    #[arg(long = "no-project-context", global = true)]
    pub no_project_context: bool,

    /// Drop the file-writing tools (write_file / edit_file, and `remember`) so the
    /// agent can only read, search, fetch, and run commands — for observation /
    /// monitoring loops. (Note: `shell` can still write via redirects like `>`.)
    #[arg(long = "read-only", global = true)]
    pub read_only: bool,

    /// Restrict tools strictly to Kiroku autobiographical memory (`kiroku_*`,
    /// including write tools for consolidation) and disable shell, filesystem,
    /// network, remember, skills, agent-bbs, Telegram, and project-context
    /// pickup. Used by Kiroku unattended Pass 1 sleep consolidation for
    /// prompt-injection isolation.
    #[arg(
        long = "kiroku-only",
        global = true,
        conflicts_with_all = ["no_kiroku", "slayer", "read_only"]
    )]
    pub kiroku_only: bool,

    /// Zero-nag autonomous mode: the agent may write **anywhere**, no asking — project
    /// write-confinement is off, for the file tools and `shell` alike. The hard floors
    /// still apply: never `rm -rf /` or clobber `/etc`/`/boot`/system paths (the
    /// catastrophic floor), plus redaction, injection defense, and the VPN/region block.
    /// The agent may also retune its own `--rate`. Also `[engagement].slayer` / `$BERSERKER_SLAYER`.
    #[arg(long, global = true)]
    pub slayer: bool,

    /// Use the plain terminal interface. The TUI requires stdout to be a terminal.
    #[arg(long = "no-tui", global = true)]
    pub no_tui: bool,

    /// Render answers as plain text in the TUI instead of formatted markdown.
    /// (Markdown is on by default and only affects the TUI answer pane.)
    #[arg(long = "no-markdown", global = true)]
    pub no_markdown: bool,

    /// Redact streamed output (URLs, hosts, IPs, emails, tokens, program names)
    /// for safe livestreaming. Sticky one-way: cannot be turned off until exit.
    /// Forces buffered output; the model + session store keep full fidelity.
    #[arg(long, global = true)]
    pub redacted: bool,

    /// How redacted spans are shown: `mask` (equal-length `*`, the default) or
    /// `pseudonym` (entity-consistent labels like HOST-1, so the stream stays
    /// followable).
    #[arg(long = "redact-style", global = true, value_name = "STYLE")]
    pub redact_style: Option<String>,

    /// Extra words/phrases to redact (one per line; `#` comments allowed), on top
    /// of the structural detectors and scope-derived program names.
    #[arg(long = "redact-words", global = true, value_name = "FILE")]
    pub redact_words: Option<PathBuf>,

    /// Tee the session to a plain-text transcript file (append, never truncate)
    /// while still displaying it. Essential for the TUI, which can't be
    /// shell-redirected. Under `--redacted` the log records the *displayed*
    /// (redacted) text — fail-closed, so a redacted livestream leaves no
    /// full-fidelity artifact on disk.
    #[arg(long = "log", global = true, value_name = "FILE")]
    pub log: Option<PathBuf>,

    /// Write the privacy-safe structured diagnostic journal to FILE instead of the
    /// automatic per-run path under the platform state directory. Diagnostics are
    /// enabled by default for every model-facing command.
    #[arg(
        long = "debug-log",
        global = true,
        value_name = "FILE",
        conflicts_with = "no_debug_log"
    )]
    pub debug_log: Option<PathBuf>,

    /// Disable the default structured diagnostic journal for this process.
    #[arg(long = "no-debug-log", global = true, conflicts_with = "debug_log")]
    pub no_debug_log: bool,

    /// Override the model's context window in tokens (0 = unknown; disables auto-compaction).
    #[arg(long = "context-window", global = true)]
    pub context_window: Option<u64>,

    /// Fold context at this many tokens (capped by the window ceiling; 0 = ceiling only).
    #[arg(long = "compact-at", global = true)]
    pub compact_at: Option<u64>,

    /// Context compaction mode: `summarize` (default LLM digest) or `rotate`
    /// (lossless zero-LLM window rotation backed by SQLite `windows` + `history_*` tools).
    #[arg(long = "context-mode", global = true, value_name = "MODE")]
    pub context_mode: Option<String>,

    /// Disable all configured external lifecycle hooks (`[hooks]`).
    #[arg(long = "no-hooks", global = true)]
    pub no_hooks: bool,

    /// Start a session-local loopback HTTP proxy (`127.0.0.1:0`, exported as
    /// `HTTP_PROXY` / `http_proxy` to `shell` children) that substitutes
    /// managed credential placeholders (`~/.config/berserker/credentials.toml`)
    /// only for allowlisted hosts.
    #[arg(long = "cred-proxy", global = true)]
    pub cred_proxy: bool,

    /// Maximum tool-bearing model responses per agent run (default 400; 0 =
    /// unlimited). A response containing a batch of calls consumes one round.
    #[arg(long = "max-tool-rounds", global = true, value_name = "N")]
    pub max_tool_rounds: Option<usize>,

    /// Default wall-clock timeout in seconds for `shell` commands (default 1800
    /// = 30 min; 0 = unlimited; also `$BERSERKER_TOOL_TIMEOUT` /
    /// `[agent].tool_timeout_secs`).
    #[arg(long = "tool-timeout", global = true, value_name = "SECS")]
    pub tool_timeout: Option<u64>,

    /// Color theme: a built-in palette name (`evildojo` | `colorblind`). Overrides
    /// individual role glyphs/colors live in `~/.config/berserker/theme.toml`. Glyph-first,
    /// so output stays readable in monochrome; `NO_COLOR` is still honored.
    #[arg(long, global = true, value_name = "NAME")]
    pub theme: Option<String>,

    /// The subcommand. Omitted (bare `berserker`) ⇒ an interactive session: the TUI on
    /// a terminal, or the plain REPL when piped / `--no-tui`.
    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Run one agentic prompt with the full tool registry and stream the reply.
    Chat {
        /// The prompt to send.
        prompt: String,
    },
    /// Start an interactive full-tool agent (Ctrl-D or /exit to quit).
    Repl,
    /// Run an agentic task: the model may call tools (shell, …) to accomplish it.
    Run {
        /// The task to carry out.
        task: String,
        /// Persist this run as a resumable session (prints the new session id).
        #[arg(long)]
        session: bool,
    },
    /// Autonomously re-run a task on a loop until a budget is hit or Ctrl-C.
    ///
    /// The transcript is *continued* across iterations (one resumable session):
    /// each pass after the first injects a short "keep going" nudge so the agent
    /// builds on prior work. Unattended by design — always uses the plain sink
    /// (no TUI); pair with `--log` to keep a transcript.
    Loop {
        /// The task to carry out, repeated each iteration.
        task: String,
        /// Sleep this many seconds between iterations (default: none).
        #[arg(long)]
        interval: Option<u64>,
        /// Stop after this many iterations (capped by a hard safety backstop).
        #[arg(long = "max-iterations", value_name = "N")]
        max_iterations: Option<u64>,
        /// Stop after this much wall-clock time (e.g. 30m, 2h, 1h30m, 90s).
        #[arg(long = "max-wall", value_name = "DUR")]
        max_wall: Option<String>,
        /// Stop at this absolute time (RFC3339, e.g. 2026-10-25T18:00:00Z).
        #[arg(long, value_name = "TS")]
        deadline: Option<String>,
    },
    /// Autonomously pursue a goal: iterate toward it, with a code-owned stop engine.
    ///
    /// Each iteration works toward `--goal`, then the harness asks the model for a
    /// structured self-assessment and a code-owned engine decides whether to
    /// continue, force a different approach (on stagnation), demand a concrete
    /// action, finish (only with banked evidence), or hand back to the operator.
    /// A budget (`--max-iterations`/`--max-wall`/`--deadline`) backstops the run;
    /// a final write-up iteration is forced before a budget cutoff. Always
    /// persists a resumable session; pair with `--log` to keep a transcript.
    Hunt {
        /// The goal to pursue (fixed for the whole run).
        #[arg(long, value_name = "TEXT")]
        goal: String,
        /// Sleep this many seconds between iterations (default: none).
        #[arg(long)]
        interval: Option<u64>,
        /// Stop after this many iterations (capped by a hard safety backstop).
        #[arg(long = "max-iterations", value_name = "N")]
        max_iterations: Option<u64>,
        /// Stop after this much wall-clock time (e.g. 30m, 2h, 1h30m, 90s).
        #[arg(long = "max-wall", value_name = "DUR")]
        max_wall: Option<String>,
        /// Stop at this absolute time (RFC3339, e.g. 2026-10-25T18:00:00Z).
        #[arg(long, value_name = "TS")]
        deadline: Option<String>,
    },
    /// Resume a persisted session, reloading its full transcript and continuing.
    Resume {
        /// The session id to resume (see `berserker sessions`).
        id: String,
        /// An optional new instruction to append before continuing.
        instruction: Option<String>,
    },
    /// List persisted sessions (most recently updated first).
    Sessions,
    /// Show the `shell` write-sandbox status (Landlock on Linux, Seatbelt on macOS) and the writable set here.
    ///
    /// Diagnostic only — no model call. In default mode the `shell` tool confines
    /// writes (kernel-enforced via Landlock on Linux or Seatbelt on macOS when available)
    /// to the project dir + `--allow-write` dirs + system scratch roots; `--slayer`
    /// disables confinement. Prints whether kernel confinement is active and which
    /// paths are writable.
    Sandbox,
    /// List findings recorded during hunts (optionally scoped to one session).
    ///
    /// Each finding carries the house triage model — a binary proven/chain-element
    /// kind, a structured impact (count + denominator + restraint), evidence (PoC
    /// path + recovered value + liveness fingerprint), and a VRT path / priority.
    /// With no session id, lists findings across all sessions (newest first).
    Findings {
        /// Limit to one session id (see `berserker sessions`); omitted ⇒ all sessions.
        session: Option<String>,
    },
    /// List actions an autonomous hunt parked for the operator (open items).
    ///
    /// During an unattended `hunt`/`loop` the agent records outward / operator-only
    /// actions (submitting a finding, notifying someone, a VPN/region change,
    /// ambiguous scope) with the `park` tool instead of doing them. Review them
    /// here, then settle each one interactively on `berserker resume <session>`.
    Parked,
    /// Inspect and manage system-prompt (BERSERKER.md body) versions.
    Prompt {
        #[command(subcommand)]
        action: PromptCmd,
    },
    /// Schedule autonomous jobs to fire later, and run the scheduler daemon.
    ///
    /// `add` arms a job (one-shot in v1), `list`/`rm` manage them, and `run` is the
    /// foreground daemon that fires due jobs — headless, with the same safety gates
    /// as `hunt`/`loop`. Jobs fire only while `schedule run` is attached.
    Schedule {
        #[command(subcommand)]
        action: ScheduleCmd,
    },
    /// Show the spend ledger (offline; no model call).
    ///
    /// With no flags: the current UTC month by profile and session. `--session`
    /// narrows to one session; `--all` includes every month.
    Spend {
        /// Only rows for this session id (see `berserker sessions`).
        #[arg(long, value_name = "ID")]
        session: Option<String>,
        /// Every month, not just the current one.
        #[arg(long)]
        all: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum PromptCmd {
    /// List saved prompt-body versions (oldest first).
    Log,
    /// Print a version's body, or the current BERSERKER.md body if omitted.
    Show { version: Option<i64> },
    /// Diff two versions, or the latest saved version vs the current body.
    Diff { a: Option<i64>, b: Option<i64> },
    /// Save the current BERSERKER.md body as a new version (no-op if unchanged).
    Save { note: Option<String> },
    /// Restore an earlier version's body to BERSERKER.md (records it as a new version).
    Revert { version: i64 },
    /// Print the path to the BERSERKER.md body file.
    Path,
}

#[derive(Subcommand, Debug)]
pub enum ScheduleCmd {
    /// Arm a job to fire at a time (`--at`) and/or on a repeating interval (`--every`).
    /// Give exactly one of --hunt / --loop / --run.
    Add {
        /// First-fire time: `+DURATION` from now (`+30m`, `+2h`, `+1h30m`, `+1d`) or an
        /// absolute RFC3339 time (`2026-11-01T18:00:00Z`). A past absolute time fires on
        /// the next daemon tick (catch-up). Optional when `--every` is given (the first
        /// fire is then one interval from now).
        #[arg(long, value_name = "WHEN")]
        at: Option<String>,
        /// Repeat every this long (`1h`, `30m`, `12h`, `1d`) — a recurring job. The daemon
        /// re-arms it for `now + DURATION` after each run. Omit for a one-shot. Combine with
        /// `--at` to set the first fire explicitly, then repeat from there.
        #[arg(long, value_name = "DUR")]
        every: Option<String>,
        /// Repeat on a 5-field cron schedule, in UTC (e.g. `"0 9 * * 1-5"` = 09:00 UTC on
        /// weekdays; `@daily`/`@hourly`/`@weekly`/`@monthly` nicknames work). Use on its own,
        /// not with `--at`/`--every`. Sub-minute cadence: use `--every` instead.
        #[arg(long, value_name = "EXPR")]
        cron: Option<String>,
        /// Pursue this goal autonomously (fires a `hunt`).
        #[arg(long, value_name = "TEXT")]
        hunt: Option<String>,
        /// Repeat this task on a loop until a budget is hit (fires a `loop`).
        #[arg(long = "loop", value_name = "TASK")]
        loop_task: Option<String>,
        /// Carry out this task once (fires a `run`; budget flags below are ignored).
        #[arg(long = "run", value_name = "TASK")]
        run_task: Option<String>,
        /// Sleep this many seconds between iterations of a fired hunt/loop.
        #[arg(long)]
        interval: Option<u64>,
        /// Stop a fired hunt/loop after this many iterations.
        #[arg(long = "max-iterations", value_name = "N")]
        max_iterations: Option<u64>,
        /// Stop a fired hunt/loop after this much wall-clock time (e.g. 30m, 2h, 90s).
        #[arg(long = "max-wall", value_name = "DUR")]
        max_wall: Option<String>,
        /// Stop a fired hunt/loop at this absolute time (RFC3339).
        #[arg(long, value_name = "TS")]
        deadline: Option<String>,
    },
    /// List scheduled jobs (soonest first). No key required.
    List,
    /// Remove a scheduled job by id (see `berserker schedule list`). No key required.
    Rm {
        /// The schedule id to remove.
        id: String,
    },
    /// Run the foreground scheduler: tick, fire due jobs, repeat until Ctrl-C.
    ///
    /// Jobs fire **only while this is running** — keep it attached (e.g. in tmux). A
    /// fired job runs headless and makes live model calls; due jobs fire one at a time.
    Run {
        /// Seconds between checks for due jobs (default 30).
        #[arg(long, default_value_t = 30)]
        tick: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn provider_sugar_flags_are_a_single_choice() {
        assert!(Cli::try_parse_from(["berserker", "--mythos", "chat", "hi"]).is_ok());
        assert!(Cli::try_parse_from(["berserker", "--deepseek", "chat", "hi"]).is_ok());
        assert!(Cli::try_parse_from(["berserker", "--llama", "chat", "hi"]).is_ok());
        assert!(
            Cli::try_parse_from(["berserker", "--mythos", "--deepseek", "chat", "hi"]).is_err()
        );
        assert!(
            Cli::try_parse_from([
                "berserker",
                "--mythos",
                "--profile",
                "deepseek",
                "chat",
                "hi"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "berserker",
                "--deepseek",
                "--profile",
                "mythos",
                "chat",
                "hi"
            ])
            .is_err()
        );
        assert!(Cli::try_parse_from(["berserker", "--llama", "--deepseek", "chat", "hi"]).is_err());
        assert!(Cli::try_parse_from(["berserker", "--llama", "--mythos", "chat", "hi"]).is_err());
        assert!(
            Cli::try_parse_from(["berserker", "--llama", "--profile", "local", "chat", "hi"])
                .is_err()
        );
    }

    #[test]
    fn retired_saved_chat_limit_flag_is_rejected() {
        assert!(
            Cli::try_parse_from(["berserker", "--mythos", "--max-project-tool-calls", "64"])
                .is_err()
        );
    }

    #[test]
    fn max_tool_rounds_is_global_for_every_model_facing_entrypoint() {
        let cases = [
            vec!["berserker", "--max-tool-rounds", "77"],
            vec!["berserker", "--max-tool-rounds", "77", "chat", "hi"],
            vec!["berserker", "--max-tool-rounds", "77", "repl"],
            vec!["berserker", "--max-tool-rounds", "77", "run", "task"],
            vec!["berserker", "--max-tool-rounds", "77", "loop", "task"],
            vec![
                "berserker",
                "--max-tool-rounds",
                "77",
                "hunt",
                "--goal",
                "goal",
            ],
            vec!["berserker", "--max-tool-rounds", "77", "resume", "id"],
            vec!["berserker", "--max-tool-rounds", "77", "schedule", "run"],
        ];
        for args in cases {
            let cli = Cli::try_parse_from(args).unwrap();
            assert_eq!(cli.max_tool_rounds, Some(77));
        }

        let unlimited =
            Cli::try_parse_from(["berserker", "--max-tool-rounds", "0", "run", "task"]).unwrap();
        assert_eq!(unlimited.max_tool_rounds, Some(0));
    }

    #[test]
    fn diagnostic_path_override_and_explicit_opt_out_are_mutually_exclusive() {
        let cli = Cli::try_parse_from([
            "berserker",
            "--debug-log",
            "/tmp/fixture.jsonl",
            "chat",
            "hi",
        ])
        .unwrap();
        assert_eq!(cli.debug_log, Some(PathBuf::from("/tmp/fixture.jsonl")));
        assert!(!cli.no_debug_log);

        let cli = Cli::try_parse_from(["berserker", "--no-debug-log", "chat", "hi"]).unwrap();
        assert!(cli.no_debug_log);
        assert!(cli.debug_log.is_none());

        assert!(
            Cli::try_parse_from([
                "berserker",
                "--debug-log",
                "/tmp/fixture.jsonl",
                "--no-debug-log",
                "chat",
                "hi",
            ])
            .is_err()
        );
    }

    #[test]
    fn kiroku_only_parses_globally_and_conflicts_with_incompatible_modes() {
        let cli = Cli::try_parse_from([
            "berserker",
            "--profile",
            "deepseek",
            "--kiroku-only",
            "--kiroku-agent",
            "deepseek",
            "--no-tui",
            "--no-stream",
            "run",
            "consolidate",
        ])
        .unwrap();
        assert!(cli.kiroku_only);
        assert_eq!(cli.kiroku_agent.as_deref(), Some("deepseek"));

        for conflict in ["--no-kiroku", "--slayer", "--read-only"] {
            assert!(
                Cli::try_parse_from(["berserker", "--kiroku-only", conflict, "run", "hi"]).is_err(),
                "--kiroku-only must conflict with {conflict}"
            );
        }
    }

    #[test]
    fn context_mode_parses_globally() {
        let cli =
            Cli::try_parse_from(["berserker", "--context-mode", "rotate", "run", "task"]).unwrap();
        assert_eq!(cli.context_mode.as_deref(), Some("rotate"));
    }

    #[test]
    fn no_hooks_parses_globally() {
        let cli = Cli::try_parse_from(["berserker", "--no-hooks", "run", "task"]).unwrap();
        assert!(cli.no_hooks);
    }
}
