# berserker CLI surface — enumerated from the built binary

Binary: `target/debug/berserker` (package `berserker` 0.1.0, `src/main.rs`)
Source of truth: `src/cli.rs` (clap derive) — every item below was reproduced by
running `--help` on the real binary, not inferred.

`berserker --version` → `berserker 0.1.0` (exit 0)

## Top-level subcommands (8 + clap's `help`)

| Subcommand | Purpose | Positional args |
|---|---|---|
| `chat` | Run one full-tool agentic prompt until the reply settles | `<PROMPT>` (required) |
| `repl` | Interactive full-tool multi-turn agent; Ctrl-D or `/exit` to quit | none |
| `run` | Agentic task: model may call tools (shell, …) | `<TASK>` (required) |
| `loop` | Re-run a task on a loop until budget/Ctrl-C; transcript continued across iterations | `<TASK>` (required) |
| `hunt` | Autonomously pursue a goal with a code-owned stop engine | `--goal <TEXT>` (required) |
| `resume` | Resume a persisted session from its full transcript | `<ID>` (required), `[INSTRUCTION]` (optional) |
| `sessions` | List persisted sessions, most recently updated first | none |
| `prompt` | Inspect/manage system-prompt (BERSERKER.md body) versions | nested subcommands |

Unknown subcommand is rejected: `berserker frobnicate` →
`error: unrecognized subcommand 'frobnicate'`.

### Per-subcommand options

- `run`: `--session` (persist as resumable session, prints id)
- `loop`: `--interval <SECS>`, `--max-iterations <N>`, `--max-wall <DUR>`
  (`30m`, `2h`, `1h30m`, `90s`), `--deadline <RFC3339 TS>`
- `hunt`: `--goal <TEXT>` (required) plus the same four budget flags
  (`--interval`, `--max-iterations`, `--max-wall`, `--deadline`)
- `chat`, `repl`, `sessions`, `resume`: no command-specific options

`hunt` without its goal fails closed:
`error: the following required arguments were not provided: --goal <TEXT>`

## Nested `prompt` subcommands (6 + `help`)

| Subcommand | Purpose | Args |
|---|---|---|
| `log` | List saved prompt-body versions (oldest first) | none |
| `show` | Print a version's body, or current BERSERKER.md if omitted | `[VERSION]` |
| `diff` | Diff two versions, or latest saved vs current body | `[A] [B]` |
| `save` | Save current BERSERKER.md body as a new version (no-op if unchanged) | `[NOTE]` |
| `revert` | Restore a version's body to BERSERKER.md (records as new version) | `<VERSION>` (required) |
| `path` | Print path to the BERSERKER.md body file | none |

Verified offline:
- `prompt path` → `$HOME/.config/berserker/BERSERKER.md`
- `prompt log` → `* v1  2026-10-24T23:32:53Z  You are berserker, an autonomous agent ...`
- `prompt show` → prints the current prompt body

## Global options (accepted by every subcommand)

| Flag | Meaning |
|---|---|
| `--profile <PROFILE>` | `deepseek` \| `openrouter` \| `openai` \| `local` \| `llama` \| `mythos` |
| `--deepseek` | select the direct DeepSeek profile |
| `--llama` | select llama.cpp; discover the active alias/context from the server |
| `--mythos` | select the Claude Agent SDK bridge profile |
| `--model <MODEL>` | override model; for llama, disables alias discovery only |
| `--base-url <URL>` | override provider base URL; llama accepts a server root or `/v1` root |
| `--no-stream` | buffer whole reply instead of streaming tokens |
| `-q`, `--quiet` | suppress activity log; only final answer |
| `--no-thinking` | hide `[thinking]` reasoning blocks |
| `--no-tools` | hide routine tool activity (compact TUI count; plain call/result lines); safety blocks remain visible |
| `--scope <HOST>` | in-scope host for networked tools (repeatable) |
| `--bb-handle <HANDLE>` | sent as `X-Bug-Bounty` self-ID header |
| `--rate <F64>` | `http_fetch` pacing req/s per host (default 6; 0 = unlimited) |
| `--prompted` | prompted text tool-call protocol for models w/o native tool calls |
| `--remember` | enable the `remember` tool (persist facts to memory) |
| `--read-only` | drop write_file/edit_file and `remember` (shell can still redirect) |
| `--no-tui` | disable full-screen TUI for `run`/`resume` |
| `--no-markdown` | plain text instead of markdown in TUI answer blocks |
| `--redacted` | redact streamed output (URLs/hosts/IPs/emails/tokens/program names); sticky, forces buffering |
| `--redact-style <STYLE>` | `mask` (default) or `pseudonym` (HOST-1 style labels) |
| `--redact-words <FILE>` | extra words to redact (`#` comments allowed) |
| `--log <FILE>` | tee session to a plain-text transcript (append-only) |
| `--debug-log <FILE>` | override the default privacy-safe JSONL diagnostic-journal path |
| `--no-debug-log` | explicitly disable the default-on diagnostic journal |
| `--context-window <TOKENS>` | override context window (0 = unknown, disables auto-compaction) |
| `--compact-at <TOKENS>` | fold context at N tokens (capped by window ceiling) |
| `--max-tool-rounds <N>` | tool-bearing model responses per `Agent::run` (default 400; 0 = unlimited; a batch is one round) |

`--redact-style` validates its value: `nope` →
`Error: unknown --redact-style 'nope' (mask | pseudonym)`.

Every model-facing process creates a unique journal under the platform state
directory (`$XDG_STATE_HOME/berserker/debug/`, normally
`~/.local/state/berserker/debug/`) unless one of the two diagnostic flags above is
used. Utility-only commands do not create a journal. The diagnostic artifact is
structured metadata only and is independent of the human `--log` transcript.

## Tools exposed to every model-facing mode

Bare interactive sessions, `chat`, `repl`, `run`, `loop`, `hunt`, `resume`, and
scheduled jobs all use `Agent` plus the standard registry built in `build_agent`
(`src/main.rs`):

- `shell` — always; isolated process group, whole-group timeout cleanup, bounded
  partial output returned to the model; catastrophic commands are checked per active
  lexical command rather than by combining tokens across a compound script
- `read_file` — always
- `grep` — always
- `http_fetch` — always (paced, scope-checked, attaches `X-Bug-Bounty`)
- `write_file` — unless `--read-only`
- `edit_file` — unless `--read-only`
- `remember` — on by default unless `--no-remember` or `--read-only`
- `compact`, `context_usage` — always
- configured skill, agent-bbs, and Telegram tools when their integrations are active

`--read-only` is the explicit opt-out for `write_file`, `edit_file`, and `remember`.
It does not remove `shell`, whose documented redirect/write caveat still applies.
Bare Mythos sessions persist automatically. Legacy limited Mythos chats are
promoted to the full-tool transcript path on first resume.

`--max-tool-rounds` is inherited by bare interactive, `chat`, `repl`, `run`,
`loop`, `hunt`, `resume`, and jobs fired by `schedule run`. Its config equivalent is
`[agent] max_tool_rounds`; CLI wins. A finite cap denies every later call without
dispatch and leaves no pending provider tool id before the next assessment or turn.

The default diagnostic journal uses schema v2. Every dispatched, rejected, or
unknown call emits a metadata-only `tool_result` row before the exact
`tool_results_settled` batch barrier. Rows contain an opaque call ID, sanitized tool
name, outcome/error category, elapsed/timeout milliseconds, and optional numeric
exit/signal status—never arguments, commands, paths, stdout/stderr, or result text.
Mythos `response_usage` rows likewise contain numeric token/cache buckets only.
The SDK `message_id`/`uuid` values used to suppress duplicate response frames stay
inside the sidecar and never enter the bridge protocol or journal.

When policy denies a shell call, the plain and TUI operator surfaces add the exact
call's bounded `command: …` preview even under `--no-tools`. The full command passes
through the active redaction channel before whitespace flattening and 240-character
elision. It remains structured with its own blocked event so a concurrent batch cannot
pair it with another call. The preview is not added to the diagnostic journal or
reflected into the model-facing tool error; `--quiet` still suppresses activity output.

The catastrophic shell floor uses the quote/heredoc/substitution-aware lexer shared
with write-target detection. It evaluates `rm` executable/options/operands within one
active lexical command, follows active command/process substitutions and shell-program
heredocs within the existing bounds, and understands supported `sudo`, `env`, and
`command` wrappers. Thus `rm -rf new-all && echo /` is allowed, while `rm -fr /*`,
quoted protected operands, and `rm --recursive --force -- /home` remain blocked in
default and `--slayer` modes.

The TUI footer renders separate context and API-traffic measurements as
`ctx 47.6k . 4.8% . turn I/O 1.42m in / 317 out . ~$1.05`. Context is the latest
provider response's occupancy and can decrease after compaction. Turn I/O is the
monotonic sum of unique top-level responses in the visible exchange; cache reads
and cache creation are included in input. Final `ResultMessage.usage` replaces the
provisional turn aggregate atomically, remains visible while idle, and resets at
the next visible turn. During an in-flight Mythos query, the same deduplicated
responses separately accumulate an approximate two-decimal list-rate total
(`~$…`) across tool pauses; the exact cumulative SDK result replaces it at
settlement. Unknown/managed pricing retains the last exact total with `+pending`.
An active visible turn adds a monotonic `Working for …` timer covering streaming,
tool execution, and provider continuations. The unified timeline's per-exchange
metadata combines individual tool-call count with the settled API input/output
traffic, and `--no-tools` leaves token traffic visible. Internal
assessment/compaction calls remain in accounting and diagnostics but do not
overwrite the work gauge, timer, turn I/O, or visible-turn metadata.
Sidecar restarts inside one visible exchange do not reset accumulated traffic;
settled cancellation, refusal, and authentication stops use their final provider
usage, while an un-settled transport failure leaves the observed provisional I/O
visible until the next turn starts.

The interactive command palette includes `/login`. It is a local, zero-provider-call
note showing `bsk-mythos-auth` for the standard isolated profile and
`claude auth login --console` for a same-profile setup; it clears the draft but adds no
user turn or tool round. When Mythos reports an expired/rejected stored Console credential,
interactive sessions return idle and remain resumable, while `run`, `loop`, `hunt`, and
scheduled work stop before any automatic retry or follow-up model call.

`/skills` opens a skills-only popup rather than writing the catalog into the timeline.
The existing palette keys filter, navigate, invoke, complete, and dismiss it; its viewport
follows the highlighted row across catalogs larger than eight skills. Opening and browsing
the popup makes no provider call and adds no model-context turn.

## Other runtime behaviors

- REPL slash commands: `/exit`, `/quit` (quit), `/reset` (clear history), and `/login`
  (show external Mythos authentication guidance without a provider call).
- Provider profiles and defaults (`src/provider/profile.rs`):
  `deepseek` → `https://api.deepseek.com` / `deepseek-flash`;
  `openrouter` → `https://openrouter.ai/api/v1` / `deepseek/deepseek-chat`;
  `openai` → `https://api.openai.com/v1` / `gpt-4o-mini`;
  `local` → `http://localhost:11434/v1` / `llama3` and requires no key;
  `llama` → `http://127.0.0.1:8081/v1`, no key required, with the active alias and
  context discovered once from `/v1/models` (`/props` context fallback, then the
  1,048,576-token profile default). Set `BERSERKER_API_KEY` only when llama-server
  authentication is enabled.
- Config file: `~/.config/berserker/config.toml` (ProjectDirs, qualifier `""`,
  org `evildojo`, app `berserker`).
- Fails fast without a key: `chat hi` with no key →
  `Error: no API key for profile 'deepseek' — set DEEPSEEK_API_KEY (or BERSERKER_API_KEY)`.
- `sessions` reads a SQLite store and works fully offline (listed 14 rows).
- `resume <bogus-id>` → `Error: no session with id 'deadbeef' (see: berserker sessions)`.
