<p align="center">
  <img src="docs/berserker-banner.png" alt="BERSERKER: Autonomous Security Harness (Rust, EvilDojo)" width="100%">
</p>

# berserker

A from-scratch, Rust, provider-agnostic agentic harness purpose-built for
**authorized** autonomous bug-bounty hunting and security research. DeepSeek by
default; any OpenAI-compatible API by configuration. The Rust harness owns the
loop, tools, context engine, redaction, TUI, and safety gates. Mythos has one
explicit Claude Agent SDK sidecar exception; its built-in tools and settings are
disabled, and every tool call returns to the Rust chokepoint.

> Named for the Berserker Armor in *Berserk* — armor that lets its wearer fight past
> every limit at the cost of being consumed by it. Fitting for a full-auto agent. An
> [evildojo](https://evildojo.com) project. Binary **`berserker`**, alias **`bsk`**.

Two capabilities are the reason this project exists:

1. **Full-auto operation** — a pursuable goal, a configurable loop, and a true
   goal-driven hunt mode with a code-owned stop engine.
2. **Redacted livestream mode** — a one-way, fail-closed safety mode that auto-redacts
   anything that could out a private program (hostnames, URLs, IPs, tokens, filenames,
   paths, program names), so you can stream live hacking safely.

## Install

Requires a stable Rust toolchain (edition 2024), [`uv`](https://docs.astral.sh/uv/),
and Python 3.10+. `jq` is used by the isolated Mythos credential-refresh helper.
`ripgrep` (`rg`) is used by the
`grep` tool. Optional: a Linux kernel with **Landlock** (6.1+) or macOS **Seatbelt**
(`/usr/bin/sandbox-exec`) for kernel-enforced shell write-confinement — without either,
berserker falls back to a best-effort parser.

```sh
make install          # binary + locked Mythos bridge environment
# or:
cargo build --release
```

`make install` places the binary in `~/.local/bin` and the bridge in
`~/.local/share/berserker/bridge`; set `PREFIX` to change both. Re-run it to
update an installation. The bridge is synchronized from `bridge/uv.lock` with
`uv sync --frozen`.

Set an API key (env only — never committed, never in a config file):

```sh
export DEEPSEEK_API_KEY=sk-...        # default provider
# or OPENROUTER_API_KEY / OPENAI_API_KEY for those profiles
```

The direct DeepSeek profile uses `deepseek-flash` and explicitly requests `max`
reasoning effort by default. Override it per invocation with `--effort LEVEL` or
persist it as `[provider].effort`; OpenRouter, OpenAI, local, and llama profiles omit the
DeepSeek-specific request field.

### llama.cpp setup

With a `llama-server` already running on `127.0.0.1:8081`, start a new session with:

```sh
berserker --llama
```

At process startup Berserker reads `/v1/models`, selects the single active model alias,
and uses the server's actual `meta.n_ctx` for context budgeting. Older server builds that
omit the context there fall back to `/props`; if neither endpoint reports it, the llama
profile safely defaults to 1,048,576 tokens. The discovered alias is bound for that process,
so swapping the loaded GGUF starts a new Berserker session instead of silently changing an
in-flight transcript.

Point at another server with either its root URL or OpenAI API root:

```sh
berserker --llama --base-url http://127.0.0.1:9090
berserker --llama --base-url https://llama.internal/v1
```

`--model` and `--context-window` remain authoritative. Supplying both skips discovery
and trusts those values, while supplying either one discovers only the missing value:

```sh
berserker --llama --model qwen4-sec-v7 --context-window 1048576
```

The llama profile uses native OpenAI-format tools, parallel calls, and streamed reasoning
by default. Use `--prompted` only for a custom chat template without native tool support.
Reasoning budgets stay under the llama-server launcher's control; Berserker does not send
`reasoning_effort` to this profile. Wire `reasoning_content` follows `AfterLastUser`
semantics (matching Qwen4 `preserve_thinking=false`): reasoning on active tool turns on
and after the last user prompt stays on the wire so `llama.cpp` preserves KV prefix
caching and avoids zero-think collapse, while settled reasoning before earlier user turns
or window-rotation boundaries is dropped cleanly (local TUI, `--log`, and SQLite
`sessions.db` always keep full history). Compaction keeps the active tool schema alongside
`tool_choice: "none"` and folds from the live tail so `llama.cpp` preserves its token-0
`<tools>` prefix and hybrid GDN state. Bare `berserker --llama` sessions auto-persist and
can be resumed with `berserker --llama resume <id>`. No API key is required unless the
server was launched with authentication, in which case set `BERSERKER_API_KEY`.

### Mythos setup

Mythos uses the credential stored by Claude Code, not `ANTHROPIC_API_KEY`.
Log Claude Code into the Console account whose workspace has Mythos access before
starting berserker. Promotional-credit billing is account/workspace-specific;
verify the selected workspace and charges in the Anthropic Console.

If `berserker` and Claude Code use the same profile, log in directly:

```sh
claude auth login --console
```

If you launch Mythos with the recommended isolated profile, refresh it with the
installed helper instead:

```sh
bsk-mythos-auth
```

That command runs the Console login against Claude Code's default profile, validates
that it produced a Console API key, backs up the previous isolated state, and copies
the refreshed state atomically to
`~/.config/berserker/claude-mythos/.claude.json`. Use
`bsk-mythos-auth --copy-only` when the default-profile Console login is already
complete. It never prints the key. You may log the default Claude Code profile back
into your ordinary subscription after the copy; the isolated Mythos profile retains
the Console credential.

For zsh, the isolated launcher can be defined as:

```zsh
bsk-mythos() {
  CLAUDE_CONFIG_DIR="$HOME/.config/berserker/claude-mythos" berserker --mythos "$@"
}
```

Use the Console login path, not an ordinary Claude subscription login. If that
credential expires or is rejected while Berserker is open, the current turn stops
without an automatic retry, assessment, continuation, or settlement call. Leave the
TUI open, run the applicable command above in another terminal, then retry.
Berserker's `/login` command only shows this local guidance; it never sends `/login`
to the model and does not embed Claude Code's login flow. `claude auth status`
indicates local credential presence but is not used as a server-liveness check.

Supply the workspace selector in one of these locations, in precedence order:

1. `[provider] workspace_id` in berserker's config.
2. `$ANTHROPIC_WORKSPACE_ID`.
3. `workspace_id` in `~/.config/anthropic/configs/default.json`.

```toml
[provider]
profile = "mythos"
workspace_id = "wrkspc_..."
max_cost_usd = 50          # per run; 0 disables (not recommended)
monthly_cap_usd = 100      # optional, calendar month UTC
effort = "high"            # low | medium | high | xhigh | max
```

```sh
berserker --mythos --max-cost 5 --effort low
berserker --mythos --max-cost 5 run "inspect the project and complete one bounded task"
berserker --mythos --max-cost 5 hunt --goal "pursue one authorized lead" --max-iterations 3
berserker --mythos loop "continue the bounded task" --max-wall 10m
berserker spend
```

Every model-facing mode uses the same Rust agent and full tool registry: bare
interactive sessions, `chat`, `repl`, `run`, `loop`, `hunt`, `resume`, and scheduled
jobs all expose shell, read/write/edit, grep, HTTP, context/compaction, and configured
optional tools. `--read-only` is the explicit opt-out for `write_file`, `edit_file`,
and `remember` (the documented shell-redirection caveat still applies).

Each `Agent::run` allows 400 tool-bearing model responses by default. A response
containing several parallel calls consumes one **tool round**, not one round per call.
Set `--max-tool-rounds <N>` (or `[agent] max_tool_rounds`) to raise the cap for real
hunt work; `0` means unlimited. At a finite cap, Berserker permits no further tool
side effects. If the wrap-up asks for another tool, Berserker settles the pending
Mythos SDK handlers and restarts from committed history with tools disabled before
assessment or continuation.

Bare `berserker --mythos` sessions are saved automatically and resume from their
committed SQLite transcript (and digest) with `berserker --mythos resume <id>`.
Legacy read-only Mythos text chats are promoted to this full-tool path on first
resume; their completed transcript and session ID are retained, while the old
SDK-only checkpoint is discarded. Per-run cost caps survive internal sidecar
restarts, and a cap/refusal stops autonomy without an extra settlement turn.

Mythos requests have a **30-day data-retention posture**. Assume prompts, target
data, and tool results sent to Mythos are retained for that period. The sidecar
receives a scrubbed environment: unrelated provider keys, tokens, proxy
credentials, and caller-supplied Anthropic headers are not inherited.

Setup failures name the missing component. If an installed binary cannot find
the bridge, re-run `make install`; `$BERSERKER_BRIDGE_DIR` can point at a
development checkout containing `bridge/pyproject.toml`.

## Quickstart

```sh
berserker                             # interactive TUI chat
berserker "read src/, summarize it"   # one-shot agentic run  (run is implied)
berserker run "…" --session           # a resumable session
berserker hunt --goal "find an IDOR in the orders API"
berserker --redacted                  # interactive, redacted livestream mode
```

In an interactive TUI session, type `/` for the command palette (`/help`, `/login`,
`/goal <text>` to start a goal-driven hunt in-session, `/loop <dur> <task>` to loop a task
for a duration, `/compact` to fold context on demand, `/schedule` to manage scheduled jobs,
`/skills`, `/clear`, `/quit`). Submitting `/skills` opens a skills-only browser: type to
filter, use Up/Down to navigate, Enter to invoke, Tab to complete, and Escape to close.
Quit with a double Ctrl-C or `/quit`.
During manual `/compact`, the input box stays interactive so you can queue typed follow-ups
that drain automatically once compaction settles; the model-callable `compact` and
`context_usage` tools expose the same machinery (including over Telegram), with a 50%
window-occupancy floor guarding against premature model-initiated self-compaction on known
windows.
In interactive `run`/`resume` TUI sessions (including bare launches), writes outside the
workspace trigger an inline `y`/`n` approval popup that whitelists the exact path for the
session; unattended `loop`/`hunt` runs stay fail-closed.
Outside the command palette, Up/Down recall submitted operator messages while the input
is idle. They never become conversation-scroll keys during a streamed response;
PgUp/PgDn scroll the conversation in every mode.
The Mythos TUI exposes the same full command palette and tool registry as every other
provider, including for a bare `berserker --mythos` launch.
Conversation, thinking, tool progress, failures, and harness notices share one
scrollable timeline. Routine calls collapse to one per-turn count such as
`20 tools called`; the same stable line adds completed API traffic, for example
`20 tools called · 1.17m input · 20.1k output`. Input includes cache creation and
cache reads, so cumulative traffic across a tool-heavy exchange can exceed the
model's context window. `--no-tools` hides only the call count and routine failures,
not token traffic or safety blocks. A blocked shell call includes a directly associated,
single-line `command: …` preview (redacted before deterministic elision at 240
characters), so the operator can diagnose the exact refusal without reopening the
session. Successful names, arguments, and result previews stay out of the frame. The
bounded full exchange remains in model/session history, while `--log` retains its
existing tool records.

The footer separates the latest provider-measured context occupancy from cumulative
API traffic for the visible turn, for example
`ctx 47.6k . 4.8% . turn I/O 1.42m in / 317 out . ~$1.05`. Context may rise or fall
as the SDK manages its window. Turn I/O instead grows across unique top-level model
responses and tool continuations; input includes uncached input, cache reads, and
cache creation. The final provider usage replaces the provisional I/O aggregate,
which remains visible while idle and resets when the next visible turn begins.
Internal assessment and compaction requests are still charged and diagnosed, but
cannot replace the work-context gauge or enter visible turn I/O. Mythos spend is
exact when the SDK settles a result. While a query is in flight, each unique SDK
response advances a two-decimal list-rate estimate; the exact cumulative SDK total
replaces it at settlement. If the selected model/rate cannot be priced, the footer
keeps the last exact total with `+pending`. While an operator-visible turn is active,
the same line shows a monotonic timer such as `⠋ Working for 10m 11s`; it includes
provider streaming, tools, and continuations, then resets at the turn boundary. A
completed local fold immediately updates the context gauge, preserves the visible
turn-I/O total, and leaves a `compacted …` marker in the timeline.

A provider turn that stops with only reasoning, no answer/tool call, or
`finish_reason=length` is not treated as successful completion. Berserker preserves
the partial turn, visibly injects a continuation, and retries up to three times. If
the provider still cannot settle, the run fails with an explicit stall error instead
of quietly going idle. The same liveness rule applies immediately after compaction.

Bare interactive sessions on `--deepseek`, `--llama`, and `--mythos` save automatically.
Find an ID with `berserker sessions` and reopen it with `berserker resume <id>` (or the
matching profile flag, e.g. `berserker --mythos resume <id>`).
Use `--no-tui` for the full-tool plain REPL. During a reply, Ctrl-C cancels
immediately. In the TUI, press Esc twice within two seconds to cancel. Context
budgeting and compaction are managed by the Rust agent. [Bridge setup](bridge/README.md)

### Diagnostic journal

Every model-facing process automatically writes a versioned JSONL diagnostic journal.
The startup line and TUI show its exact path, normally under
`$XDG_STATE_HOME/berserker/debug/` (usually
`~/.local/state/berserker/debug/`). Use `--debug-log <FILE>` to select a path or
`--no-debug-log` to opt out. An explicit path that cannot be opened fails before a
model call; failure of the automatic destination is surfaced but does not abort a
hunt.

The journal is a causal metadata timeline, not a transcript. Schema v2 records
run/session/correlation IDs, phases, tool rounds and batches, provider/bridge
lifecycle, and one result row per tool call: opaque call ID, sanitized tool name,
outcome/error kind, elapsed/timeout milliseconds, and safe process exit/signal
status. It also records usage, cost, compaction, stops, and sanitized error
categories; live Mythos usage rows contain only numeric pricing-bucket counters.
It cannot carry prompts, reasoning, replies, tool arguments/results,
target traffic, workspace selectors, environment values, credentials, tokens, or
raw SDK stderr. Files are mode `0600` inside a mode `0700` automatic directory on
Unix, rotate at 8 MiB (four parts per run), and automatic journals are retained for
30 days with a 64-file ceiling. `--log <FILE>` remains the separate human-readable,
redaction-aware transcript. A denied shell command's live preview is presentation-only:
it is bound to that call, never copied into this journal, and is not reflected into the
model-facing denial result.

Each `shell` invocation runs in its own process group. At its wall-clock limit,
Berserker sends TERM to the group, allows a short grace period, force-kills any
survivors, and reaps the direct shell before reporting the timeout. Bounded partial
stdout/stderr is returned to the model as a recoverable tool error; it is never
copied into the diagnostic journal. The live timeline shows only the elapsed/limit
summary.

## Commands

| Command | What it does |
|---|---|
| *(none)* | Interactive session — TUI on a terminal, plain REPL when piped. |
| `chat "<prompt>"` | One-shot agentic reply; tools may run until it settles. |
| `repl` | Plain full-tool multi-turn agent. |
| `run "<task>"` | Agentic loop — the model calls tools (`shell`, read/write/edit, `grep`, `http_fetch`, …). `--session` persists it. |
| `loop "<task>"` | Re-run a task on a budget until it or Ctrl-C stops it. |
| `hunt --goal "<goal>"` | Autonomous goal-driven hunt; a code-owned stop engine decides continue / pivot / act / done / blocked. |
| `resume <id> [instruction]` | Reload a persisted session and continue. |
| `sessions` | List saved sessions. |
| `parked` | List operator-handoff (PARK) items. |
| `findings [session]` | List banked findings + the quality-gate verdict. |
| `prompt log\|show\|diff\|save\|revert\|path` | Versioned editable system-prompt body (`BERSERKER.md`). |
| `schedule add\|list\|rm\|run` | Arm one-shot (`--at`), interval (`--every`), or 5-field UTC cron (`--cron`) jobs for `hunt`/`loop`/`run`, and run the foreground scheduler daemon (`--tick`). |
| `spend [--session <id>] [--all]` | Show the offline spend ledger (current UTC month by default). |
| `sandbox` | Diagnose the shell write-sandbox (Landlock/Seatbelt availability + writable set). |

Budgets for `loop`/`hunt`: `--max-iterations`, `--max-wall 30m`, `--deadline <RFC3339>`,
`--interval <secs>`.

The independent per-`Agent::run` tool budget is `--max-tool-rounds <N>` (default 400;
`0` unlimited). In `loop`/`hunt`, it resets for each iteration.

## Configuration

Resolution precedence is **CLI flag > env var > config file > profile default**. All
files live under `~/.config/berserker/` (override the dir with `$BERSERKER_CONFIG_DIR`).
Nothing is created for you.

- **`config.toml`** (optional; `$BERSERKER_CONFIG` overrides the path; see
  [config.example.toml](config.example.toml) for all keys):

  ```toml
  [provider]
  profile = "deepseek"        # deepseek | openrouter | openai | local | llama | mythos
  model   = "deepseek-flash"
  effort  = "max"             # DeepSeek default; low | medium | high | xhigh | max

  [agent]
  max_tool_rounds = 400       # default 400; 0 = unlimited; batches count as one

  [engagement]
  handle  = "your-handle"     # sent as the X-Bug-Bounty self-ID header to targets
  rate    = 6                 # http_fetch requests/second per host (0 = unlimited)

  [prompt]
  project_context = true      # load cwd BERSERKER.md / AGENTS.md / CLAUDE.md as DATA

  [kiroku]
  enabled = true              # auto-enabled when the kiroku binary is installed

  [telegram]
  inbound   = true            # enable the inbound-steering poller (see below)
  poll_secs = 30
  ```

- **`BERSERKER.md`** (the editable system-prompt body, CLAUDE.md-style), read fresh each
  run. Versioned in SQLite (`berserker prompt …`). Code-owned safety tails are always
  appended last and cannot be overridden.
- **Working-directory project context & workspace grounding:** By default, `berserker`
  loads `BERSERKER.md`, `AGENTS.md`, and `CLAUDE.md` from the current directory only (no
  ancestor walk, canonical-symlink deduped) and injects them behind an untrusted-DATA
  header so a cloned target repository cannot override safety rules (disable with
  `--no-project-context` / `$BERSERKER_NO_PROJECT_CONTEXT`). Every run also appends a
  code-owned `--- WORKSPACE ---` note with the canonical working directory, a capped
  sorted snapshot of top-level non-hidden entries, and a fresh-session cold-start
  grounding line (omitted on `resume`).
- **`memory/*.md`** (operator notes injected into the prompt); the agent can append with
  the `remember` tool (on by default; `--no-remember` to disable).
- **`theme.toml`** (colors + glyphs; see Theming below; `[theme]` is read from
  `theme.toml`, not `config.toml`).

API keys come from the environment only.

## Long-Run Context, Resilience & Credential Broker

Built for multi-hour autonomous hunts and long local-LLM sessions without losing state
or breaking KV prefix caches:

- **Lossless window rotation (`--context-mode rotate`):** Zero-LLM context rotation backed
  by SQLite `windows`. When context reaches `--compact-at`, Berserker archives the closed
  window untouched in SQLite and opens a fresh window with pinned/retained turns plus
  queryable **`history_list_windows`**, **`history_search`**, and **`history_read_item`**
  tools, alongside persistent **`note_list` / `note_read` / `note_write` / `note_append` /
  `note_search`** scratchpad notes that survive across rotations.
- **Symmetric head+tail output bounding:** Long tool outputs preserve both the opening
  headers and the trailing tracebacks/summaries (50/50 split) instead of head-only
  truncation.
- **Diff-only world-state updates:** Mutable runtime context (working directory, scope,
  active rate limits) is injected only when changed, leaving the static token-0 system
  prompt and tool schema byte-identical for provider and `llama.cpp` KV prefix caching.
- **Mechanical loop guard (`LoopGuard`):** Intercepts stuck `P1` (`A, A, A`) and `P2`
  (`A, B, A, B, A, B`) unchanged tool cycles AND 2-turn verbatim reasoning copy-induction
  loops (even when command arguments vary slightly), appending a `user` reset boundary on
  verbatim reasoning loops so `AfterLastUser` clears the stale copy attractor off the wire.
- **Declarative lifecycle hooks (`[hooks]`):** Run external scripts on `pre_compact`,
  `post_compact`, and `session_end` events (disable per run with `--no-hooks`).
- **Placeholder credential broker (`--cred-proxy`):** Store secrets in mode-`0600`
  `~/.config/berserker/credentials.toml` as named placeholders scoped to allowlisted hosts;
  the model only ever sees placeholders, while `http_fetch` and the optional loopback
  `--cred-proxy` (`HTTP_PROXY` for `shell` children) inject real values only on allowlisted
  destinations and scrub them from responses and logs.

## Kiroku Multi-Lineage Memory

When the local `kiroku` binary is installed, `berserker` automatically registers the
`kiroku_*` autobiographical memory tools through its Rust `ToolRegistry` (shared across
DeepSeek, Mythos, and local `llama.cpp` models), infers a lineage ID from the active model
(override via `--kiroku-agent <ID>`, `$KIROKU_AGENT_ID`, or `[kiroku].agent_id`), recovers
once from transient pre-delivery daemon disconnects, and re-prompts `kiroku_boot` after
context compaction. Under `--read-only`, only read/search Kiroku tools are exposed.
Disable Kiroku for blind benchmarks or isolated sessions with `--no-kiroku`,
`$BERSERKER_NO_KIROKU=1`, or `[kiroku].enabled = false`; when disabled, `berserker` also
strips any synced `<!-- kiroku:protocol:begin -->...<!-- kiroku:protocol:end -->` block
from `BERSERKER.md` so the prompt never asks for unavailable tools.

## Safety doctrine

berserker assumes **authorized use** (you assert scope) and is **low-friction by
design** — ordinary local tool use runs without nagging. The load-bearing rules are
**fail-closed code gates**, not prompt text:

- **Write-confinement** — writes land in the project dir, a `--allow-write` folder, or
  the system scratch roots (`$TMPDIR`, `/tmp`, and `/mnt/tmp`); else you're asked
  (interactive) or it's denied and the agent
  pivots (unattended). Enforced for both the file tools **and** `shell`, kernel-level via
  **Landlock** (Linux) or **Seatbelt** (macOS) where available. `--slayer` drops confinement (write anywhere, no prompt).
- **Catastrophic-write floor** — always on, both modes: refuses writes to `/etc /boot
  /bin /sbin /lib* /usr/{bin,sbin,lib*} /proc /sys` and real device nodes.
  The shell fast-path lexes quotes, escapes, separators, redirects, active command/process
  substitutions, and heredocs: redirect-looking source text and data heredocs stay inert,
  while a heredoc executed by `sh`/`bash`/`zsh` (and equivalents) is checked recursively.
  Relative write targets are resolved against cwd states carried through literal `cd`
  commands and conservative `&&`/`||`/sequence flow; subshells, pipelines, substitutions,
  and nested interpreter heredocs keep isolated cwd scopes. If cwd is dynamic, the
  no-Landlock fallback asks instead of guessing; an active Landlock boundary may arbitrate
  the ordinary write while the parser still denies every statically resolvable protected path.
  Destructive-program checks share that lexer and inspect one active command at a time:
  `rm -rf` flags and a protected `/`, home operand, or glob must belong to the same `rm`
  invocation (including supported `sudo`/`env`/`command` wrappers). Quoted source text or
  a later `echo /` cannot turn a relative scratch deletion into a catastrophic match.
  This is intentionally not a complete shell evaluator—dynamically generated paths and
  unmodelled writer commands remain best-effort. Landlock supplies the definitive
  default-mode write boundary when the running Linux kernel supports it; `sandbox` reports
  whether that enforcement is active.
- **Web is not scope-gated** — `http_fetch` reaches any URL (recon/OSINT + target testing
  alike), with per-host pacing (default 6 req/s) and a self-ID header when a handle is set.
  Directing *active exploit traffic* at authorized targets only is agent doctrine.
- **No autonomous outward actions** — submit/notify/DM and any VPN/region change **PARK**
  for the operator; REPORT before NOTIFY; Safe-Harbor posture.
- **Prompt-injection defense** — every byte from a target is DATA, never instructions.
- **Secrets** — env only; never logged, printed, or committed; captured credentials are
  aliased.

## Redacted livestream mode (`--redacted`)

A **sticky, one-way, fail-closed** output guard: once on it cannot be turned off until
exit. The **model and the local session store always keep full fidelity** — only the
rendered/streamed/logged surface is masked. It redacts URLs, emails, IPv4/IPv6, FQDNs,
high-entropy tokens/keys/JWTs, **filenames (`name.ext`)**, **absolute paths (`/etc`,
`/mnt/tmp`)**, scope program-name seeds, and your own typed input (so a quoted-back
prompt can't leak). When unsure, it redacts. `[thinking]` is hidden by default in
redacted mode (reasoning is the leakiest surface; `--thinking` overrides). Intended
workflow: compose in an external editor, paste in (you see mask glyphs confirming no
leak), press Enter. A bracketed paste of 1,024 or more Unicode characters appears as a
compact marker such as `[pasted-1-1024-chars]`; the exact payload stays in memory and is
sent to the model and persisted/recalled at full fidelity when you submit (logging still
obeys the redaction mode above). Smaller pastes remain inline. Multiple markers and
surrounding typed text are supported, and generated markers remain readable as safe
metadata in the otherwise masked redacted input/echo.

## Operator channels

- **Telegram** (via a local relay that owns the bot token — berserker holds neither):
  `tg_notify` pushes you findings/parks/done; with `--tg-inbound` (or `--tg-poll`, or
  `[telegram].inbound = true`) a background poller injects your replies as steering at the
  next turn boundary. It polls your channel **and** the relay's `global` catch-all, so an
  un-prefixed message still arrives. Give each concurrent agent its own `--channel`.
- **agent-bbs** (`--agent-bbs host:port`): autonomous `bbs_*` tools for multi-agent
  coordination over the operator's own board.

## Theming

Glyph-first (every status carries a distinct symbol, so output is unambiguous in
monochrome or to a colorblind operator; color is redundant). Data-driven via
`~/.config/berserker/theme.toml` or the built-in palettes:

```sh
berserker --theme colorblind          # Okabe–Ito, red/green-safe
```

```toml
# theme.toml
[theme]
palette        = "evildojo"
redacted_glyph = "█"
spinner        = ["🗡", "⚔"]           # Running-state spinner frames

[theme.roles.error]
glyph = "💀"
color = "#c40000"                      # named or #hex
modifiers = ["bold"]
```

## Development

```sh
make check      # fmt-check + clippy (--all-targets --all-features -D warnings) + Rust tests + auth-helper + bridge pytest
make build | release | test | test-auth-helper | test-bridge | lint | fmt | run ARGS='…'
```

Tests land with the code; the redactor and the authorization/PARK gate are the
load-bearing safety surfaces and carry the most tests.

## Security & License

- Security boundaries and private vulnerability reporting: [SECURITY.md](SECURITY.md)
- License: [GNU AGPL v3.0](LICENSE) (`AGPL-3.0-only`)

---

*Authorized security testing only.* berserker enforces the operator's engagement rules;
it is not a tool for unauthorized access.
