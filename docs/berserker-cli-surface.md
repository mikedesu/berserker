# berserker CLI surface (enumerated from the built binary)

Binary: `berserker` 0.1.0 (`src/main.rs`)
Source of truth: `src/cli.rs` (clap derive) and `src/slash.rs`

`berserker --version` -> `berserker 0.1.0` (exit 0)

## Top-level subcommands (13 + clap's `help`)

| Subcommand | Purpose | Positional args / key options |
|---|---|---|
| *(none)* | Interactive session: full-screen TUI on a terminal, plain REPL when piped | none (bare sessions auto-persist on `deepseek`, `llama`, and `mythos`) |
| `chat` | Run one full-tool agentic prompt until the reply settles | `<PROMPT>` (required) |
| `repl` | Interactive full-tool multi-turn agent; Ctrl-D or `/exit` to quit | none |
| `run` | Agentic task: model may call tools (`shell`, files, HTTP, ...) | `<TASK>` (required), `--session` |
| `loop` | Re-run a task on a loop until budget/Ctrl-C; transcript continued across iterations | `<TASK>` (required), `--interval`, `--max-iterations`, `--max-wall`, `--deadline` |
| `hunt` | Autonomously pursue a goal with a code-owned stop engine | `--goal <TEXT>` (required), `--interval`, `--max-iterations`, `--max-wall`, `--deadline` |
| `resume` | Resume a persisted session from its full transcript and digest | `<ID>` (required), `[INSTRUCTION]` (optional) |
| `sessions` | List persisted sessions, most recently updated first (offline) | none |
| `sandbox` | Show shell write-sandbox status (Landlock) and writable paths (offline) | none |
| `findings` | List banked findings recorded during hunts (offline) | `[SESSION]` (optional) |
| `parked` | List open operator-handoff (PARK) items (offline) | none |
| `prompt` | Inspect and manage versioned `BERSERKER.md` prompt bodies (offline) | `log`, `show [V]`, `diff [A] [B]`, `save [NOTE]`, `revert <V>`, `path` |
| `schedule` | Schedule autonomous jobs and run the foreground scheduler daemon | `add`, `list`, `rm <ID>`, `run [--tick <SECS>]` |
| `spend` | Show the local spend ledger (offline; current UTC month by default) | `--session <ID>`, `--all` |

### Nested `prompt` subcommands (6 + `help`)

| Subcommand | Purpose | Args |
|---|---|---|
| `log` | List saved prompt-body versions (oldest first) | none |
| `show` | Print a version's body, or current `BERSERKER.md` if omitted | `[VERSION]` |
| `diff` | Diff two versions, or latest saved vs current body | `[A] [B]` |
| `save` | Save current `BERSERKER.md` body as a new version (no-op if unchanged) | `[NOTE]` |
| `revert` | Restore a version's body to `BERSERKER.md` (records as new version) | `<VERSION>` (required) |
| `path` | Print path to the `BERSERKER.md` body file (`$HOME/.config/berserker/BERSERKER.md`) | none |

### Nested `schedule` subcommands (4 + `help`)

| Subcommand | Purpose | Options |
|---|---|---|
| `add` | Arm a job (offline) | Trigger: `--at <WHEN>`, `--every <DUR>`, or `--cron <EXPR>` (5-field UTC / `@daily`, `@hourly`, `@weekly`, `@monthly`, `@yearly`); Payload (exactly one): `--hunt <TEXT>`, `--loop <TASK>`, or `--run <TASK>`; Budgets: `--interval`, `--max-iterations`, `--max-wall`, `--deadline` |
| `list` | List scheduled jobs, soonest first (offline) | none |
| `rm` | Remove a scheduled job by id (offline) | `<ID>` (required) |
| `run` | Run the foreground scheduler daemon (headless fired jobs, sequential) | `--tick <SECS>` (default 30) |

## Global options (accepted by every subcommand)

| Flag | Meaning |
|---|---|
| `--profile <PROFILE>` | `deepseek` \| `openrouter` \| `openai` \| `local` \| `llama` \| `mythos` |
| `--deepseek` | Select the direct DeepSeek profile |
| `--llama` | Select `llama.cpp`; discover active alias and `n_ctx` from `/v1/models` (`/props` fallback, then 1,048,576) |
| `--mythos` | Select the Claude Agent SDK bridge profile |
| `--model <MODEL>` | Override model (skips alias discovery on `--llama`) |
| `--base-url <URL>` | Override provider base URL (`--llama` accepts server root or `/v1`) |
| `--max-cost <USD>` | Per-run cost cap in USD (Mythos only; default $50; 0 disables) |
| `--effort <LEVEL>` | Reasoning effort for direct DeepSeek (`max`) or Mythos (`high`): `low` \| `medium` \| `high` \| `xhigh` \| `max` |
| `--no-stream` | Buffer whole reply instead of streaming tokens |
| `-q`, `--quiet` | Suppress activity log; print only final answer |
| `--no-thinking` | Hide `[thinking]` reasoning blocks (default under `--redacted`) |
| `--thinking` | Force `[thinking]` visible even under `--redacted` (`--no-thinking` still wins) |
| `--no-tools` | Hide routine tool activity (safety blocks and token traffic stay visible) |
| `--scope <HOST>` | Advisory in-scope host (repeatable; seeds `--redacted` program-name masking) |
| `--bb-handle <HANDLE>` | Bug-bounty handle attached via `X-Bug-Bounty` self-ID header |
| `--rate <F64>` | `http_fetch` pacing req/s per host (default 6; 0 = unlimited) |
| `--skills-dir <DIR>` | Directory of `SKILL.md` skills exposed via the `skill` tool (repeatable) |
| `--allow-write <DIR>` | Extra writable root beyond workspace and scratch (`$TMPDIR`, `/tmp`, `/mnt/tmp`; repeatable) |
| `--agent-bbs <HOST:PORT>` | Enable `bbs_*` coordination tools against an agent-bbs board |
| `--bbs-user <NAME>` | Self-ID `user` field for agent-bbs posts (default `berserker`) |
| `--tg-channel <NAME>` | Telegram relay channel (alias `--channel`; default `berserker`) |
| `--tg-url <URL>` | Telegram relay base URL (default `http://127.0.0.1:5000` or `$TELEGRAM_RELAY_URL`) |
| `--no-telegram` | Disable Telegram relay integration |
| `--tg-inbound` | Opt in to background polling for inbound operator steering |
| `--tg-poll <SECS>` | Inbound Telegram poll interval in seconds (default 30; implies `--tg-inbound`) |
| `--prompted` | Prompted text tool-call protocol for models without native tool calls |
| `--no-remember` | Disable the `remember` tool (on by default; `--read-only` also disables it) |
| `--no-kiroku` | Disable Kiroku multi-lineage memory tools and strip synced Kiroku protocol blocks from `BERSERKER.md` |
| `--kiroku-agent <ID>` | Override the Kiroku lineage ID (default inferred from model/profile) |
| `--no-project-context` | Skip loading cwd `BERSERKER.md` / `AGENTS.md` / `CLAUDE.md` as untrusted DATA |
| `--read-only` | Drop `write_file`, `edit_file`, `remember`, and Kiroku write tools (shell redirect caveat applies) |
| `--slayer` | Disable write confinement for file tools and shell (catastrophic floor, redaction, injection defense, and VPN block remain on) |
| `--no-tui` | Use plain terminal output instead of the full-screen TUI |
| `--no-markdown` | Render TUI answers as plain text instead of formatted markdown |
| `--redacted` | Sticky, one-way, fail-closed livestream redaction (forces buffered output; model and SQLite keep full fidelity) |
| `--redact-style <STYLE>` | `mask` (default equal-length `*`) or `pseudonym` (`HOST-1`, `IP-1`, ...) |
| `--redact-words <FILE>` | Extra wordlist to redact (`#` comments allowed) |
| `--log <FILE>` | Append-only plain-text transcript tee (fail-closed under `--redacted`) |
| `--debug-log <FILE>` | Write schema-v2 privacy-safe JSONL diagnostic journal to `FILE` |
| `--no-debug-log` | Disable the default-on diagnostic journal (`$XDG_STATE_HOME/berserker/debug/`) |
| `--context-window <TOKENS>` | Override context window (0 = unknown, disables auto-compaction) |
| `--compact-at <TOKENS>` | Fold context at N tokens (capped by window ceiling; 0 = ceiling only) |
| `--max-tool-rounds <N>` | Tool-bearing model responses per `Agent::run` (default 400; 0 = unlimited; a batch counts as one) |
| `--tool-timeout <SECS>` | Default wall-clock timeout for `shell` commands in seconds (default 1800 = 30 min; 0 = unlimited; also `$BERSERKER_TOOL_TIMEOUT` / `[agent].tool_timeout_secs`) |
| `--theme <NAME>` | Built-in palette (`evildojo` \| `colorblind`); overrides live in `~/.config/berserker/theme.toml` |

## Tools exposed to every model-facing mode

Bare interactive sessions, `chat`, `repl`, `run`, `loop`, `hunt`, `resume`, and scheduled jobs all share the registry built in `build_agent` (`src/main.rs`):

- `shell`: isolated process group, whole-group timeout cleanup, bounded output, quote/heredoc/substitution-aware cwd and catastrophic-command analysis, Landlock write confinement when supported
- `read_file`, `grep`: always registered
- `http_fetch`: always registered (per-host pacing, optional `X-Bug-Bounty` header; not scope-gated)
- `write_file`, `edit_file`: registered unless `--read-only`
- `set_rate`: registered under `--slayer`
- `remember`: registered by default unless `--no-remember` or `--read-only`
- `compact`, `context_usage`: always registered (`compact` enforces a 50% fill floor on known windows against premature self-compaction)
- `park`: registered in unattended `hunt` / `loop` modes
- `skill`: registered when at least one `SKILL.md` is discovered from configured skill directories
- `bbs_post`, `bbs_vote`, `bbs_search`, `bbs_read`: registered when `--agent-bbs` / `[agent_bbs].endpoint` is configured
- `tg_notify`, `tg_history`: registered when the local Telegram relay passes `/health` and `--no-telegram` is not set
- `kiroku_*`: 11 multi-lineage memory tools registered automatically when the `kiroku` binary is found and `--no-kiroku` is not set (reduced to 6 read-safe tools under `--read-only`)

## Interactive TUI slash commands (`src/slash.rs`)

Built-in commands in the `/` palette (plus `/<skill-name>` for every discovered skill):

- `/help`: list available slash commands
- `/login`: show external Claude Code Console login instructions (`bsk-mythos-auth` / `claude auth login --console`) with zero provider call
- `/goal <text>`: start an interactive goal-driven hunt in the current session
- `/loop <duration> <task>`: loop a task for a wall-clock duration (e.g. `/loop 10m keep scanning`)
- `/compact`: trigger immediate manual compaction (typed follow-ups can be queued in the input box while compaction runs)
- `/schedule list | add <when> <hunt|loop|run> <text> | rm <id>`: manage one-shot scheduled jobs from the TUI
- `/skills`: open the skills browser popup with zero provider call
- `/clear`: clear conversation history in memory
- `/quit`: exit berserker

Plain REPL (`repl`) slash commands: `/exit`, `/quit`, `/reset`, `/login`.

## System prompt & diagnostic invariants

- Layered prompt order (`src/prompt.rs`): `BERSERKER.md` body (with `<!-- kiroku:protocol -->` stripped when Kiroku is disabled) -> `memory/*.md` -> cwd project context (`BERSERKER.md`/`AGENTS.md`/`CLAUDE.md`, canonical-symlink deduped, untrusted DATA) -> run note (`--- WORKSPACE ---` with canonical cwd, capped top-level entries, and fresh-session grounding line omitted on `resume`; optional loop/hunt, Telegram, and Kiroku notes) -> non-removable code-owned injection-defense and engagement-doctrine tails.
- Diagnostic journal (schema v2, default under `~/.local/state/berserker/debug/`, mode `0600` in `0700` dir): metadata only (IDs, phases, tool rounds, opaque call IDs, sanitized tool names, outcome/error kinds, timings, numeric token/cost buckets). Never records prompts, reasoning, replies, tool arguments/results, paths, or credentials.
- Interactive `run`/`resume` TUI sessions surface a `y`/`n` approval popup for out-of-workspace writes (session exact-path whitelist); denied shell commands show a single-line, redaction-routed, 240-character `command: ...` preview on the operator surface only.
- Provider profile defaults (`src/provider/profile.rs`):
  - `deepseek`: `https://api.deepseek.com` / `deepseek-flash` (`effort=max`, 1M window, `compact_at=0` -> ~97% ceiling, replays wire reasoning)
  - `openrouter`: `https://openrouter.ai/api/v1` / `deepseek/deepseek-chat`
  - `openai`: `https://api.openai.com/v1` / `gpt-4o-mini` (128K window, 16K reserve ceiling)
  - `local`: `http://localhost:11434/v1` / `llama3` (no key required)
  - `llama`: `http://127.0.0.1:8081/v1` / `auto` (no key required unless server auth enabled via `BERSERKER_API_KEY`; discovers alias & `n_ctx`; ~97% ceiling; strips wire reasoning replay; preserves tools & live tail on compaction)
  - `mythos`: `sdk://anthropic` / `claude-mythos-5-2` (`effort=high`, 1M window, `compact_at=0` -> forwards `CLAUDE_CODE_AUTO_COMPACT_WINDOW=1000000` so SDK compacts near ~96.7% / ~967k, default $50 per-run cap, Claude Code Console credential via Python sidecar)
