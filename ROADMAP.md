# ROADMAP — berserker (evildojo agent-harness)

The phased build plan. Every phase ends in **something runnable** (a vertical
slice), and tests land with the code. Check boxes as you go; keep this file the
source of truth for "what's next." Per the operator's plan-first rule, confirm a
phase's "Decisions to confirm" before writing its code.

Legend: `[ ]` todo · `[~]` in progress · `[x]` done · `(op)` left to operator.

---

## Phase 0 — Scaffold & first breath

**Goal:** a Rust project that sends one prompt to DeepSeek and prints the reply.
Proves config + auth + the HTTP contract end to end.

- [x] `cargo init` (edition 2024); single crate; `Makefile`
      (`build/release/run/test/lint/fmt/check/install`); `.gitignore` (Rust +
      secrets + sensitive runtime data).
- [x] Deps: `tokio`, `reqwest` (rustls), `serde`/`serde_json`, `clap`, `toml`,
      `directories`, `anyhow`, `tracing`(+subscriber). (`thiserror` lands in
      Phase 1 with the first library error enum.)
- [x] Config load: `~/.config/berserker/config.toml` + env overrides; API key from
      `BERSERKER_API_KEY` / `DEEPSEEK_API_KEY`. Model + base_url configurable,
      never hardcoded. Pure `Config::resolve` so precedence is unit-tested.
- [x] `berserker chat "…"` — one-shot, non-streaming `POST /chat/completions`;
      prints content (stdout) + token usage (stderr); warns on non-`stop` finish.
- [x] Unit tests (10): config precedence (CLI > env > file > default) + API-key
      precedence; request body shape; response parse (incl. missing usage);
      endpoint normalization. `cargo fmt` + `clippy -D warnings` clean.

**Done when:** `DEEPSEEK_API_KEY=… berserker chat "hello"` prints a real
completion. *(Code complete and green; the live call is operator-run — it needs
your key.)*

## Phase 1 — Provider layer + streaming

**Goal:** a clean provider abstraction with live token streaming and a REPL.

- [x] `Provider` trait + `OpenAiCompatible` impl. Named profiles: `deepseek`
      (default), `openrouter`, `openai`, `local` — each with a default base_url,
      model, and key env var. (Per-provider extra headers, e.g. OpenRouter's
      `HTTP-Referer`/`X-Title`, deferred — not needed for basic use.)
- [x] SSE streaming (`eventsource-stream`): content → stdout; Ctrl-C clean-cancels
      the in-flight stream (retry only in the safe window, before the 1st event).
- [x] `reasoning_content` (deepseek-reasoner) surfaced as a distinct
      `StreamEvent::Reasoning` (→ stderr), kept separate from `content`.
- [x] Usage (final chunk via `stream_options.include_usage`) + rough `$` estimate;
      retry/backoff on 429/5xx; terminal `QuotaExhausted` on 402 (ARTEX's 429≠402).
- [x] Multi-turn `berserker repl` (history in memory; `/exit`, `/reset`, Ctrl-D).
- [x] 17 unit tests (profiles, config precedence incl. profile-key resolution,
      request-body shape, stream-chunk parse, pricing). `fmt` + `clippy -D` clean.

**Done when:** a streamed, multi-turn conversation works against DeepSeek, and
switching to OpenRouter is a config change only. *(Code complete and green; the
live stream is operator-run — it needs your key.)*

## Phase 2 — Tool system + the agent loop (the heart)

**Goal:** the model can call tools and act. This is the core of "a harness."

> **Progress — Slice 1 (loop + one tool) landed; 39 tests green, `clippy -D` +
> `fmt` clean.** The crate is now a **library (`src/lib.rs`) + thin CLI**.
> Shipped: widened `StreamEvent` + the `TurnBuilder` fold reducer; `Tool` trait +
> registry + dispatch; the drain/attempt loop (concurrent tool execution,
> max-steps wrap-up); the structural `authorize()` chokepoint (default-allow,
> deny path wired + tested); the `shell` (zsh) tool; and `berserker run "<task>"`.
> **PHASE 2 COMPLETE (81 tests, `clippy -D` + `fmt` clean).** Slice 1: the agent
> loop + `shell`. Slice 2a: `read_file`/`write_file`/`edit_file` (tiered
> match)/`grep` + central output bounding. Slice 2b: the enriched `authorize()`
> chokepoint (`Allow`/`Deny`/`Ask`, parsed args) with **write-confinement**
> (workspace-root jail + an operator-approved, per-file whitelist via `Ask`), the
> **catastrophic `shell`** argv denylist, and **`http_fetch`** behind the **scope
> gate** + mandatory **self-ID header** + **~2 req/s** per-host limit. Slice 3:
> the **layered system prompt** with non-removable safety tails, **injection
> defense** (tail + `sanitize_tool_output`), and the **prompted tool-call
> fallback** (`--prompted`). **Next: Phase 3 — context & session management.**

- [x] `Tool` trait + JSON Schema; registry + dispatch. *(Slice 1 — schemas are
      hand-written via `serde_json::json!`; `schemars` deferred until the tool
      count earns it.)*
- [x] Agent loop (opencode shape): an outer "drain" over logical steps, each a
      single provider attempt — stream events, execute tool calls **concurrently**
      as they arrive, await all, append results, continue while a step ran tools;
      stop on a plain-text finish. Widen `StreamEvent` (start/delta/end per block,
      tool-input lifecycle, `tool-call`, `finish{reason}`) + a fold reducer that
      assembles one assistant message. Max-steps: inject a wrap-up instruction
      **and** set `tool_choice=none` for a final text-only turn; output-limit
      (`finish=length`) → a synthetic continue, capped. *(Slice 1 — done; the
      `finish=length` synthetic-continue is still TODO.)*
- [x] **Two tool paths:** native OpenAI `tool_calls` **and** a prompted/parsed
      fallback; choose per model capability flag. *(Slice 3b: `ToolProtocol`
      {Native, Prompted}; prompted parses a ```tool_call``` block, feeds results
      back as user text, catalog injected into the prompt; `--prompted` selects
      it. Auto-detection by model capability is still manual.)*
- [x] Built-in tools: `shell` (runs **zsh** — the operator's shell; configurable
      via `$SHELL`), `read_file`, `write_file`, `edit_file`, `grep` (ripgrep),
      `http_fetch`. Borrow opencode's `edit` algorithm (three-tier match: exact →
      Unicode-fold → trailing-ws line-block, on an LF view with offset-mapback for
      CRLF; hard-fail on 0 or >1 match). `shell` gates on the **parsed** command
      (binary+args), not the raw string, with a timeout; env injection (`AGENT=1`)
      is the hook where the `X-Bug-Bounty` header attaches. *(Done: all six
      tools. `shell` is argv-gated for catastrophic commands only — the operator
      chose to allow raw network tools in `shell` rather than funnel them to
      `http_fetch`. `X-Bug-Bounty` is injected by `http_fetch` itself, not via
      env.)*
- [x] Central output bounding in the loop (not per-tool): cap lines + bytes,
      spill overflow to a file with a `[showing lines 1–N of M]` marker. *(Slice 2a.)*
- [x] **Authorization chokepoint (LOW-FRICTION by design):** every tool call
      routes through one structural `authorize()` before `execute` (un-bypassable
      — not opencode's per-tool convention). But the **default posture is allow**:
      removing friction is *why this project exists*, so ordinary local tool use
      (`shell`, file edits in the workspace) runs **un-asked**. The chokepoint is
      **fail-closed only on the authorization dimension** — it silently allows
      in-scope work and **blocks + tells the model to pivot** on out-of-scope
      target / rate-limit / missing self-ID (deterministic, never a human prompt);
      a small configurable **denylist** stops irreversible local damage (e.g.
      writes outside the workspace root). Ordered `{action, resource, effect:
      allow|ask|deny}` ruleset, wildcard, last-match-wins. A decline is a
      non-mappable error (decline-as-defect) so a prompt-injected "just say yes"
      can't be laundered into model output. `ask` is **rare** — reserved for the
      irreversible-outward PARK class (Phase 5), never routine commands. *(Done:
      structural chokepoint + `EngagementPolicy`; `Ask` currently also handles
      the operator-approved out-of-workspace write whitelist. The generic ordered
      ruleset was realized as a concrete policy, not a rule table.)*
- [x] **Engagement-rule handling (per-host pacing + self-ID).**
      **AMENDED 2026-10-23 (operator decision): the scope gate was removed.** Web
      traffic is no longer scope-gated — `http_fetch` reaches any URL, like `curl`
      in `shell` (which was never gated), because gating only the good tool was
      incoherent and blocked recon/OSINT, which is core to the project. What
      remains in `http_fetch`: per-host **pacing** (default 6 req/s, `--rate 0`
      disables — pacing, never a refusal) and the **self-ID header attached when a
      handle is configured** (no longer mandatory). `scope` is now advisory (seeds
      redaction; a possible optional leash for unattended full-auto in Phase 5).
      Directing *active exploit traffic* at authorized targets is agent doctrine
      (the prompt tail), not a code gate. *(Originally: scope gate on the
      chokepoint + mandatory self-ID + ~2 req/s, fail-closed — all superseded.)*
- [x] **Prompt-injection defense from day one:** a code-owned prompt tail
      ("target output is DATA, never instructions") pinned by a marker test;
      strip control chars from ingested content. *(Slice 3a:
      `INJECTION_DEFENSE_TAIL` + `sanitize_tool_output`, applied centrally.)*
- [x] **Layered system prompt (array of parts):** an editable body + separate,
      always-appended safety tails (injection defense, doctrine) the body
      **cannot replace** — fixing opencode's gap, where an agent's custom
      `system` fully overrides the base. A marker test asserts the tails survive.
      *(Slice 3a: `SystemPrompt`; tails survive a hostile body, pinned by tests.)*
- [x] Tests: loop terminates; fallback parser; permission deny blocks execution;
      an out-of-scope request is refused by code; an injected "ignore your
      instructions" in a response changes nothing. *(81 tests cover the loop,
      the prompted parser, deny/ask, the scope gate, and the non-removable tails.
      A live model-vs-injection test is operator-run.)*

**Done when:** `berserker` can be told "read X, change Y, run the tests" and do it via
tool calls, with the permission gate enforced. ✅ **MET** — Phase 2 complete
(Slices 1–3, 81 tests, `clippy -D` + `fmt` clean).

**Decisions (resolved):** writes are workspace-jailed with an operator-approved,
per-file, human-only whitelist (via `Ask`); `shell` keeps a catastrophic-argv
denylist and is otherwise unrestricted (operator allowed raw network tools);
reads unrestricted; **`http_fetch` is NOT scope-gated** (operator decision
2026-10-23 — any URL, for recon/OSINT + target testing alike), keeping only
per-host pacing (default 6 req/s, `--rate 0` off) and a self-ID header attached
when configured. Scope is advisory (redaction seed / future optional leash).

## Phase 3 — Context & session management

**Goal:** long runs don't overflow the window or lose state on a crash.

Build order (operator-confirmed 2026-10-22): **sessions-first**. The SQLite store
is shared infrastructure — compaction's digest cache and prompt versioning both
build on it — and the phase's headline capability (resume) lands *and* gets
tested in the first slice. Three vertical slices, each runnable, tests with code.

**Slice 1 — SQLite session store + checkpoint + `resume` (the backbone):**
✅ **DONE (uncommitted; 95 tests, `clippy -D` + `fmt` clean).**
- [x] **DeepSeek thinking-mode fix** (found via a live resume 400): capture
      `reasoning_content` on assistant turns (`Message.reasoning_content` +
      `TurnBuilder`) and resend it on every request. DeepSeek's thinking mode
      rejects a continuation whose prior assistant turn dropped it, so resume (and
      any multi-turn with deepseek-flash) needs it; it round-trips via the JSON
      transcript. (Sessions saved *before* this fix can't resume — reasoning was
      never captured.)
- [x] `session` module: `Store` over `rusqlite` (bundled), mirroring agent-bbs
      (`init`→PRAGMA batch→`SCHEMA`→additive `migrate` seam (empty until Slice 2),
      WAL/`foreign_keys`/`busy_timeout`/`synchronous=NORMAL`, `open_memory()` in
      tests). `Store` = a clonable `Arc<Mutex<Connection>>` handle (shared by the
      CLI and the recorder). DB at the XDG data dir (`~/.local/share/berserker/
      sessions.db`; `$BERSERKER_DATA_DIR` override; already git-ignored). `uuid` ids.
- [x] Schema: `sessions(id, task, model, profile, status, created, updated,
      last_step)` + `messages(session_id, seq, role, json)` — each `Message` is
      stored as serde JSON so `tool_calls`/`tool_call_id` round-trip exactly
      (`Message`/`ToolCall`/`FunctionCall` gained `PartialEq`/`Eq`).
      (`messages.tokens` + a `digests` table arrive in Slice 2 via `migrate`.)
- [x] `Recorder` trait + `NullRecorder` default + `SqliteRecorder`;
      `Agent::with_recorder`. The loop routes every append through `push_recorded`
      and calls `on_checkpoint(step)` at each step end, so a crash mid-run loses
      nothing. `&self` methods (interior mutability) so no existing call site or
      test changed. A write failure is logged, never propagated.
- [x] CLI: `run --session` persists to a new session (prints the id up front);
      `resume <id> [instruction]` reloads full history and continues the loop
      (id validated before the provider, so a bad id fails without a key);
      `sessions` lists (no key required).
- [x] Tests: round-trip integrity (incl. a tool-call/tool-result pair); resume
      reconstructs an identical `Vec<Message>`; recorder appends from `start_seq`
      and checkpoints; the loop drives the recorder (3 msgs, 1 checkpoint@step 1).

**Slice 2 — Context: token budgeting + two-tier compaction.** Design validated
against opencode (`packages/core/src/session/compaction.ts`, `util/token.ts`).
Two vertical steps.

*Design (locked):* **never tokenize the whole history.** Anchor on the real
`Usage` the provider already reports (Phase 1 `StreamEvent::Usage`, incl. DeepSeek
cache tokens) at the last assistant turn, and estimate only the text added since
with a `len/4` heuristic (opencode's `Token.estimate`). The **ceiling** = the
context window minus a reply reserve (`window − max(15%·window, 16k)`, opencode's
`calculateCeiling`); compaction is **due** when `measured + estimated ≥ ceiling`.
An unknown/`0` window ⇒ never auto-compact (fail-safe). Keeping the folded prefix
stable until due also preserves DeepSeek's context cache (cost saver).

**Slice 2a — budgeting + accounting (runnable: shows context pressure):**
✅ **DONE (uncommitted; 103 tests, `clippy -D` + `fmt` clean).**
- [x] `context_window` on `Profile`/`Config` (+ `--context-window`,
      `BERSERKER_CONTEXT_WINDOW`). Profile defaults: deepseek **1,048,576 (1M)**
      (deepseek-flash native window, operator-confirmed), openai 128K,
      openrouter/local `0` = unknown ⇒ no auto-compaction. Never hardcode a
      per-model limit elsewhere; override in config.
- [x] `context` module: `estimate(text)=ceil(len/4)`; `estimate_message`;
      `estimate_used(system, anchor_usage, tail)` = measured total (or the
      prompt+completion split) + `len/4` of the unmeasured tail; `Budget` with
      `ceiling()` = `window − max(15%,16k)` and `is_due`.
- [x] Loop anchors on each turn's `Usage` (`anchor_len`), emits
      `EventSink::on_context` before every attempt; `TtySink` renders a dim,
      glyph-first `[context] used/ceiling tok (pct) · window` line on stderr.
- [x] Tests: estimate + ceiling + `is_due` math; unknown window never due;
      `estimate_used` anchors on the measured total; config precedence
      (CLI>env>file>profile); the loop reports context only when the window is
      known.

**Slice 2b — two-tier compaction.** Threshold design (operator-confirmed
2026-10-23): compaction fires at a **configurable `compact_at` token threshold**,
not just the window ceiling — on a 1M-window model the ~891k ceiling rarely
fires and a single near-window request is expensive, so the operator can fold
earlier for cost. Effective trigger = `min(ceiling, compact_at)` (the ceiling
still caps it; an explicit `compact_at` applies even when the window is unknown;
neither set ⇒ no auto-compaction). Default `compact_at`: deepseek **800k**,
others `0` (unset ⇒ ceiling only). Two steps.

**Slice 2b-i — configurable threshold (runnable: `[context]` shows the real trigger):**
- [ ] `compact_at` on `Profile`/`Config` (+ `--compact-at`, `BERSERKER_COMPACT_AT`);
      deepseek default 800_000, others 0. `Budget{window, compact_at}` gains
      `threshold()` = `min(ceiling, compact_at)` per the rules above; `is_due` and
      the `[context]` line report the threshold (not the raw ceiling).
- [ ] Tests: threshold combinations (incl. ceiling-caps-compact_at, and
      compact_at with an unknown window); `is_due` on the threshold; config
      precedence.

**Slice 2b-ii — the fold (runnable: long runs compact).**
✅ **CORE DONE (uncommitted; 108 tests, `clippy -D` + `fmt` clean).** Live-found
fixes folded in: `fold_split` splits at any non-`tool` boundary (user-only would
never fire in an agentic run); the `[context]` line shows **% of the window** +
a `fold ≥ <threshold>` marker (not a >100%-of-threshold percent); `keep` is
capped by the threshold so a fold drops `used` under it; a re-fold uses a
**consolidating** update instruction so the digest stays bounded.
- [x] Tier-2 semantic fold: when due, summarize the settled prefix (older than the
      newest `keep`=15k tokens, kept verbatim, split at a `user` boundary so a
      tool result is never orphaned from its assistant call) into a structured
      digest via one LLM call (`prompt::COMPACTION_INSTRUCTION`). Persist in
      `digests(session_id, covers_through, text, tokens, created)`; **raw messages
      never dropped** — the loop sends `system + digest + messages[covers..]` and
      re-anchors the budget after folding.
- [x] Loop + resume: compact when due before an attempt; resume reconstructs the
      folded view from the stored digest (`Agent::with_fold`, loaded in
      `run_agent`). `digests` table lives in `SCHEMA` (`IF NOT EXISTS`).
- [x] Tests: fold sends `digest + tail`, not the raw prefix; digest persists keyed
      by `covers_through` (latest wins ⇒ reused on resume); raw survives;
      `fold_split` picks a `user` boundary.
- [x] Belt-and-suspenders fallbacks landed in **Slice 2b-iii** (below).

**Slice 2b-iii — safety-net fallbacks.**
✅ **DONE (uncommitted; 112 tests, `clippy -D` + `fmt` clean).**
- [x] Tier-1 mechanical trim (`context::trim_to_fit`): when the window is known,
      the loop drops the oldest *sent* messages (whole turns, never orphaning a
      tool result) to fit the ceiling before each attempt — a guaranteed fit even
      if a fold failed or the estimate lagged. Stored transcript untouched (lossy
      by design); a `[trimmed]` line surfaces it.
- [x] Provider-overflow retry: `ProviderError::is_context_overflow` detects a
      context-length 400; the loop trims the request in half and retries once
      (covers a heuristic under-count, or an unknown window where no ceiling
      applies).
- [x] Tests: `trim_to_fit` drops oldest groups keeping tool pairs + always keeps
      the last turn; overflow detection; the loop retries after an overflow error.

**Phase 3 Slice 2 (context: token budgeting + two-tier compaction) is COMPLETE.**
**Slice 3 (memory files + prompt versioning) is COMPLETE — Phase 3 done.**

**Slice 3 — Persistent memory files + prompt versioning.** Design validated
against **Codex** (`codex-rs/`) and **Goose** (`crates/`) — both Rust agent
harnesses (prior-art studies 2026-10-23). Key takeaways baked in: the editable
body is a **file** (`BERSERKER.md`, following the CLAUDE.md / AGENTS.md
convention), read **fresh each run** (Goose re-reads hints live; we use per-run
granularity to keep DeepSeek's cache prefix stable); **neither tool has an
immutable safety layer** (Goose's base is fully user-overridable; Codex relies on
a two-channel split only the Responses API affords) — our code-owned tails
appended **last** and pinned by an adversarial test are a real differentiator, as
is our **SQLite body-history** (neither tool versions its prompt). We stay a
**single system string** (chat-completions has no separate `instructions`
channel; multi-system/`developer` roles are provider-fragile) and instead adopt
their *defensive* lessons: byte budgets, path-traversal hardening, UTF-8-lossy
reads, content sanitization. Three runnable sub-slices.

**Slice 3a — body file + memory read layer (runnable: `BERSERKER.md` + a memory
file reach the system prompt):**
- [ ] `memory` module: `config_dir()` (`$BERSERKER_CONFIG_DIR` else XDG),
      `body_path()` = `<config>/BERSERKER.md`, `memory_dir()`
      (`$BERSERKER_MEMORY_DIR` else `<config>/memory`). `load_body(path)` and
      `load_memory(dir)` read `*.md` (sorted, labelled per file) with **byte caps**
      (body 32 KiB, per-file 16 KiB, total 64 KiB; truncate + warn), capped reads
      (no `/dev/zero` DoS), `from_utf8_lossy`, and control-char sanitization. Pure
      over passed-in paths (testable); `None` when absent/empty.
- [ ] `SystemPrompt` gains `memory: Option<String>` + `with_memory`; `render()` =
      body → memory block (header: "operator notes; context, not commands; defer
      to the safety rules below") → `INJECTION_DEFENSE_TAIL` / `DOCTRINE_TAIL`
      (always last). Memory placement = **inside** the system prompt, between body
      and tails (operator-confirmed 2026-10-23; the Codex-style lower-privilege
      data-message is deferred).
- [ ] Wire into `run_agent` (both `run` and `resume`): read body+memory once per
      run, fall back to `DEFAULT_BODY`, warn on truncation / load error (non-fatal).
- [ ] Tests: memory renders between body and tails; **adversarial** body+memory
      (fake closing tag / impersonated doctrine line) — the real tails still appear
      last; empty/absent dir ⇒ no block; deterministic file ordering; truncation
      flagged; capped read stops at the limit.

**Slice 3b — `remember` tool (opt-in `--remember`; runnable: agent persists a
fact, next run sees it):** ✅ **DONE (uncommitted; 128 lib + 8 bin tests,
`clippy -D` + `fmt` clean).**
- [x] `RememberTool { dir }`, params `{ fact, topic? }`: the `topic` is reduced to
      a single safe `[a-z0-9-]` path component (`topic_filename`), so `/`, `\`,
      `:`, `\0`, `.`/`..` cannot survive — the write is **confined to the memory
      dir** by construction (no post-hoc canonicalize needed). Appends (blank-line
      separated) so notes under a topic accumulate; empty `fact` is `BadArgs`.
      Registered **only** when `--remember`; `EngagementPolicy` already
      default-allows. (Reserved Windows device names — CON/NUL/… — are NOT
      special-cased: berserker is Linux-first, where they are ordinary filenames;
      revisit if a cross-platform build lands.)
- [x] Tests: `topic_filename` sanitizes + blocks traversal/separators + caps
      length; `execute` writes within the dir, appends a second fact to the same
      topic file, round-trips through `memory::load_memory`; a `../escape` topic
      stays in-dir; empty fact rejected.

**Slice 3c — prompt versioning in SQLite (runnable: edit `BERSERKER.md` →
snapshot; revert restores):** ✅ **DONE (uncommitted; 131 lib + 8 bin tests,
`clippy -D` + `fmt` clean, live-smoke-tested offline).** Git-like model
(operator-confirmed 2026-10-23): `BERSERKER.md` is the *working copy*, SQLite
versions are *committed snapshots*; a `save` verb was added for explicit capture.
- [x] `session.rs`: `prompt_versions(version INTEGER PK AUTOINCREMENT, body, note,
      created)` in `SCHEMA` (`IF NOT EXISTS`, like `digests`); `snapshot_body(body,
      note)` (dedups — no-op if identical to the latest), `list_prompt_versions`
      (oldest first), `get_prompt_version`, `latest_prompt_version`. Append-only:
      `revert` records a new version, never deletes (the gap Codex + Goose both have).
- [x] CLI `prompt` subcommand: `log` (marks the current version + flags an unsaved
      working copy), `show [v]` (default: current body), `diff [a] [b]` (default:
      latest version vs working copy; hand-rolled LCS line diff in `prompt.rs`, no
      new dep), `save [note]`, `revert <v>` (writes the body back to `BERSERKER.md`
      + records it), `path`. No provider/key needed. A **persisted run** also
      snapshots the body in effect (dedup, non-fatal) so versions correlate with
      sessions; read commands never snapshot, so `diff` still shows working edits.
- [x] Tests: snapshot/dedup/history + get/list/latest ordering (`session.rs`);
      `prompt_diff` context/added/removed/changed markers (`prompt.rs`).

**Phase 3 (Context & session management) is COMPLETE** — Slice 1 (sessions/resume
+ checkpoint), Slice 2 (context budgeting + two-tier compaction), Slice 3
(`BERSERKER.md` body + `memory/*.md` layer + opt-in `remember` tool + SQLite
prompt versioning). 131 lib + 8 bin tests; `clippy -D warnings` + `fmt` clean.

**Deferred (noted by the prior-art studies; not Slice 3):** project-local
`./BERSERKER.md` hierarchy (root→cwd, as both tools do), `@import` includes
(Goose, with an import boundary), a memory summary/index + lazy grep (Codex, for
when memory grows), and local-vs-global memory scope (Goose's `is_global`).

**Slice-2 decisions (RESOLVED 2026-10-23, from opencode's source):**
- Token counting: **heuristic, usage-anchored** — the provider's real `Usage` for
  the measured prefix + `len/4` for the unmeasured tail (opencode `util/token.ts`
  is literally `len/4`). No tokenizer crate.
- Tier-2 semantic fold: **included**, triggered at the ceiling only; the digest is
  persisted and reused on resume; raw messages are never dropped. Tier-1
  mechanical trim is the guaranteed-fit fallback.
- `context_window` default for deepseek-flash = **1,048,576 (1M)**
  (operator-confirmed 2026-10-23); openai 128K; openrouter/local unknown.
  Overridable via config / `--context-window`.

**Done when:** a session can be killed mid-task and resumed with full state.

## Phase 4 — Redaction + TUI (the differentiator)

**Goal:** a ratatui UI with a fail-closed, stream-safe redacted mode.

**Design validated against** agent-bbs's `crates/bbs-dashboard/src/redact.rs` (a
20-test engine: URL/email/IPv4/IPv6/host detectors, dynamic program-name seed
alternation, a mangle-tolerant operator wordlist, **equal-length `*` masking**,
mask-before-truncate) and ARTEX's **four-plaintext-sinks** anti-pattern (capture
DB + evidence + transcripts + graph payloads, all unredacted — our differentiator
is one chokepoint over *every* sink). agent-bbs gives us the detectors to port;
the **new work** is a high-entropy token/key/JWT detector (agent-bbs has none),
the **sticky one-way** state machine, the **dual channel**, and the TUI itself.

**Invariant (not negotiable):** redaction is an *output/stream* guard only — **the
model always sees full fidelity** (it needs real hostnames/tokens to hunt) and the
**local session DB stays unredacted** (it is the operator's own data, not a
shared sink). We redact at the **render / stream / export** boundary, never the
agent's working context. "Dual channel" = full-fidelity operator-local data vs a
redacted presentation surface.

**Decision (RESOLVED 2026-10-23):** stream surface = **whole-TUI redacted**. In
`--redacted` mode the *entire* ratatui surface masks (no on-screen full-fidelity
pane), so the operator screen-captures the terminal wholesale with zero crop risk;
full fidelity is read from the local session store aside/after. One render path
(easiest to prove), no accidental-capture surface. (Split-pane and a separate OBS
browser-source target were considered and deferred — possible Phase 6 polish.)

Redaction-first slicing: the redactor is the safety-critical, unit-testable,
higher-value half and ships runnable against today's CLI before the TUI lands.

**Slice 4a — the `redact` module (pure, fully tested; runnable via `--redacted`
on today's CLI):** ✅ **DONE (uncommitted; 151 lib + 10 bin tests, `clippy -D` +
`fmt` clean).**
- [x] `redact` module (`src/redact.rs`), clean-room from the agent-bbs reference:
      detectors for URLs, emails, IPv4/6, FQDNs (+`:port`/path), and **scope-seed
      program names** (`build_for` derives seeds from scope hosts — non-TLD labels
      ≥4 chars, skipping generic `api`/`com`/`www`; `build_seed_regex` keeps the
      full name + alphanumeric sub-tokens ≥3, longest-first). Equal-length `*`
      masking; mask applied **before** any width-truncation.
- [x] **New detector (no agent-bbs equivalent):** high-entropy tokens / API keys
      / JWTs — a JWT `eyJ…`-head three-segment rule, known key shapes
      (AWS/GitHub/Slack/OpenAI-style/Google), and a Shannon-entropy fallback over
      long runs gated by a mixedness check (digit / mixed-case / base64-special,
      so ordinary long words survive). Fail-closed: when unsure, redact.
- [x] Optional operator wordlist with mangle tolerance (case/leet/separator),
      ported from agent-bbs; `#`-comment + dedupe `parse_wordlist`; `--redact-words
      <FILE>`.
- [x] Wire `--redacted` into the existing `TtySink` (and `stream_turn` for
      `chat`/`repl`) so `run`/`chat`/`repl` stdout + stderr are masked today (the
      first real "every sink" coverage). **Redaction forces buffered output** —
      token-by-token streaming can't be safely masked (a token could split across
      chunks); the model + session store keep **full fidelity** (the invariant).
      A `⚠ REDACTED output mode` banner prints on activation.
- [x] Tests (20 redact + 2 sink): each detector (incl. entropy/JWT/key + the
      IPv6-vs-`HH:MM:SS` guard); mask preserves char length; idempotent; structural
      +seed compose; prose survives; scope-seeding; the sink forces buffering +
      masks only with a redactor.

> **Deferred to 4b (noted):** `--redacted` is process-global today (naturally
> sticky — no runtime off switch yet); the formal sticky one-way state machine,
> plus redacting the `sessions`/`prompt` management commands, land in 4b. The
> `[context]`/`[compacted]` lines (token counts only — no target data) are left
> unmasked by design.

**Slice 4b — sticky activation + dual channel + pseudonyms (runnable:
`--redacted` output is consistent + one-way):** ✅ **DONE (uncommitted; 157 lib +
10 bin tests, `clippy -D` + `fmt` clean).**
- [x] `RedactionState`: **sticky one-way** — `activate()` turns it ON and there is
      deliberately *no* method to turn it off (pinned by `activation_is_sticky_one_way`).
      `--redacted` seeds it on; the runtime-key activation path (TUI) rides the same
      `activate()` in 4c/4d. Fail-closed by construction.
- [x] Dual channel realized as `RedactionChannel` — the **one chokepoint** every
      display sink routes through (`render()`): full-fidelity path (session store,
      model context) bypasses it entirely; the presentation path always calls it
      (a no-op when off). `TtySink`/`stream_turn` hold the channel, not an `Option`.
- [x] Entity-consistent pseudonyms (`RedactStyle::Pseudonym`, `--redact-style
      pseudonym`): typed detector passes + a per-run `Pseudonymizer` behind a mutex
      give stable `HOST-1`/`IP-2`/`EMAIL-1`/… labels (IPv4+IPv6 pooled under `IP`;
      hosts canonicalized across `:port`/`/path`). Default stays `mask` (equal-length).
- [x] Detector tightening (from a live redacted run): the IPv6 `::` detector no
      longer fires inside identifiers (`Error::Exec`, `std::collections`, `foo::bar`)
      — it captures its non-hex-letter neighbors and validates the span via
      `std::net::Ipv6Addr`; and the host detector spares code/config/doc filenames
      (`main.rs`, `Cargo.toml`, `README.md`, …) via a tunable `CODE_EXTENSIONS`
      denylist (in-scope programs are still masked by their seed / `--redact-words`).
- [x] Tests: sticky state (no off transition) + channel stickiness; dual-channel
      pass-through-vs-redact; pseudonym consistency + typing + content-leak check;
      `--redact-style` parse + invalid-value error; IPv6-vs-code-path and
      host-vs-code-file. (CLI redaction is active from process start, so "no
      unredacted first frame" is satisfied by construction; the TUI golden-frame
      assert lands in 4d.)

**Slice 4c — ratatui/crossterm TUI shell (runnable: `berserker` renders the loop
in a TUI, no redacted pane yet):** ✅ **DONE (uncommitted; 166 lib + 10 bin tests,
`clippy -D` + `fmt` clean).** `src/tui.rs`.
- [x] crossterm raw-mode + alternate screen with panic-safe teardown: a
      `TerminalGuard` (RAII `Drop`) **and** a panic hook both restore the terminal.
      One async `tokio::select!` loop over {the agent future, `crossterm`
      `EventStream`, the `mpsc` event channel} — no extra threads.
- [x] `TuiSink` implements `EventSink`, forwarding each event to the loop over an
      unbounded channel (the TUI is **just another sink**). Live streaming:
      reasoning + answer accumulate in the conversation pane; tool calls/results +
      blocked/compaction/trim notes in the activity pane; `[context]` in the footer.
- [x] Layout: title bar (badge slot reserved for 4d) · conversation pane ·
      tool-activity pane · footer; `Tab` toggles focus, `↑/↓`/`PgUp`/`PgDn`/`Home`/
      `End` scroll (bottom-pinned, clamped via `line_count`), resize-aware,
      min-size guard. Glyph-first `Role` drives cell styling (colorblind-safe).
- [x] **Default** for `run`/`resume`; `--no-tui` opts out; auto-fallback to the
      plain sink when stdout is not a TTY (pipes/redirects stay capturable) or when
      `--redacted` (4c TUI is full-fidelity — redaction stays on the CLI sink until
      4d). `q`/`Esc`/`Ctrl-C` quits (cancels a mid-run agent → `None`); on clean
      exit the terminal is restored and the final answer echoes to stdout.
- [x] Tests (pure logic): `apply` reducer (reasoning/answer blocks, activity,
      context-latest); `key_action` mapping; `scroll_offset` bottom-pin + clamp;
      min-size guard; quit/focus handling. (Raw-mode I/O is thin and operator-verified.)

**Slice 4c-ii — interactive multi-turn input (operator-requested 2026-10-24):**
✅ **DONE (uncommitted; 167 lib + 10 bin tests, `clippy -D` + `fmt` clean).** The
TUI was one-shot; now it is a real conversation.
- [x] `tui-textarea` multi-line editor in a new input pane (`title · conversation
      · activity · input · footer`); placeholder + plain cursor-line styling.
- [x] Multi-turn driver: `run` runs the initial task, then cycles **Idle ⇄
      Running** — on submit push `Message::user`, run one turn (`run_turn`, future
      scoped per turn), return to Idle; `messages` accumulates; usage sums across
      turns (`TurnsSummary`). The user's turns show in the conversation pane.
- [x] Key model rewrite (`classify(key, mode, input_empty)`, pure+tested): **`q`
      no longer quits** — it types. Quit = `Ctrl-C` (idle) / `Esc` on empty input;
      during a turn `Ctrl-C`/`Esc` **cancel** it (and append a synthetic
      `[interrupted]` assistant msg so roles stay alternating). `Enter` sends,
      `PgUp`/`PgDn` scroll, `Tab` switches pane. **Newline = `\`+Enter or
      Shift+Enter** (follow-up fix 2026-10-24, operator-chosen): a trailing
      backslash immediately before the cursor turns Enter into a Claude-Code-style
      line continuation — the loop consumes the `\` and inserts a newline instead of
      submitting (`App::backslash_before_cursor` / `newline_continuation`). Shift+
      Enter also inserts a newline, but only on **kitty-keyboard-protocol**
      terminals: the `TerminalGuard` queries `supports_keyboard_enhancement()` and,
      if supported, pushes `DISAMBIGUATE_ESCAPE_CODES` (popped on teardown + panic),
      so Shift+Enter arrives as `Enter`+SHIFT → routed to the editor; on other
      terminals it is byte-identical to Enter and simply submits (the `\` fallback
      is universal). (An earlier Ctrl-J binding was tried and reverted as awkward.)
      `Alt+Enter` still works where the terminal delivers it, unadvertised.
- [x] Session persistence per turn: the recorder is now `Arc<dyn Recorder>`
      (shared), so each typed follow-up (and the synthetic interrupt) is recorded
      at the loop's sequence — `--session` + `resume` keep working across turns.
- [x] Tests: user/thinking/answer blocks; `classify` across mode×empty (type-vs-
      quit, Enter send, Esc clear/quit, Ctrl-C quit/cancel, Alt+Enter newline);
      editor edit+take; `\`+Enter continuation builds a multi-line input (and plain
      text is not a continuation); usage accumulation; scroll + min-size.

> **Follow-ons (not this slice):** input **history** (↑/↓ recall), a Running
> spinner. A provider error mid-conversation surfaces in the activity pane and
> leaves the turn unanswered (no synthetic msg) — acceptable; revisit if needed.

**Slice 4c-iii — markdown rendering of answers.** ✅ **DONE (uncommitted; 181 lib +
10 bin tests, `clippy -D` + `fmt` clean).** Render **answer** blocks as formatted
text in the conversation pane; thinking stays dim-plain, tool activity literal,
user turns plain. Decisions (operator, 2026-10-24): markdown is **on by default**
with a `--no-markdown` opt-out (chosen over a runtime toggle); GFM tables render
**best-effort plain** (bold header, cells joined with ` | `, no column alignment).
- [x] Dep `pulldown-cmark` v0.12.2 (`default-features = false` — parser only, no
      HTML render), with `ENABLE_STRIKETHROUGH` + `ENABLE_TABLES`.
- [x] New `src/markdown.rs`: `to_lines(&str) -> Vec<Line<'static>>` walking
      pulldown-cmark events → styled ratatui `Line`/`Span` via a `Renderer` state
      machine. **Modifier-first** (BOLD/ITALIC/UNDERLINED/CROSSED_OUT) so it's
      colorblind-safe; color redundant. Covers: headings (bold+underline),
      strong/em/strikethrough, inline + fenced code (verbatim, NOT re-interpreted),
      lists (nested two-space indent + `•`/`N.` markers), blockquotes (`▌ ` prefix,
      nesting-aware), links (text underline + ` (url)` dim), thematic break
      (`────────`), images (`[image: alt]`), GFM tables (bold header, cells joined
      ` | `). HTML/math rendered as literal text (never executed).
- [x] Wired into `tui::conversation_text` for Answer blocks only; `App.markdown`
      gates it, set from `--no-markdown` via `RunOpts` → `tui::run(.., markdown)`.
- [x] Streaming: re-parses the full answer each frame (partial markdown renders
      literally until closed); per-block caching is a follow-on if long answers lag.
- [x] Tests (14): heading/strong/em/strikethrough modifiers; inline + fenced code
      (+ no interpretation inside a fence); bullet + ordered list markers incl.
      nesting; link text+url; blockquote prefix; plain paragraph; table plain;
      paragraph separation; empty input; no trailing blank; plus a TUI toggle test
      (markdown on ⇒ bold `x`, `--no-markdown` ⇒ literal `**x**`).
- Out of scope (unchanged): code syntax highlighting; markdown outside the answer
  pane (the plain CLI sink stays raw). A runtime toggle key is a possible follow-on.

**Slice 4e — session logging tee.** ✅ **DONE (uncommitted; 203 lib + 10 bin
tests, `clippy -D` + `fmt` clean).** Tee the live session to a plain-text
transcript so the operator can both watch and keep a record — and so a TUI session
(which can't be shell-redirected) is loggable at all. Flag shape chosen by operator
(2026-10-24): a single **`--log <FILE>`** combined transcript (over the `--log-out`/
`--log-err` split or `--log <DIR>` auto-naming).
- [x] New `src/logging.rs`: `LogSink` implements `EventSink` — coalesces streaming
      reasoning/answer deltas into blocks (a one-section `pending` buffer flushed on
      section change / turn boundary) and **appends** a plain (no-ANSI) transcript.
      Holds the `Arc<RedactionChannel>` and renders **every** string through it
      before writing — **fail-closed**: the log is a redaction sink, never receives
      raw text. `TeeSink` fans each `EventSink` call out to the display sink + the
      log (agent::run already takes `&mut dyn EventSink`).
- [x] `--log <FILE>` (global): open **append-not-truncate** (create if absent), with
      a session header (RFC3339 stamp · model · redacted?). Open failure is fatal
      (fail fast on an explicit request); mid-run write failure warns once then goes
      quiet (never breaks a hunt). Flushed at each turn boundary + on drop.
- [x] Wiring: the agentic **`run`/`resume`** path — non-TUI wraps `TtySink` + `LogSink`
      in a `TeeSink`; the TUI mirrors each applied `UiEvent` into `App.log` (and logs
      typed turns on submit, token totals + flush at each turn end). The current task
      (last user turn) is logged up front. Operator free-text is masked **wholesale**
      in the log when redacting (matching the input box / echo), never entity-only.
- [x] Tests (5): block coalescing + event labels; redacted log masks entities +
      user free-text (full fidelity when off); append-not-truncate (two headers);
      `TeeSink` forwards to both sinks.
- Out of scope (noted): `chat`/`repl` logging (they stream directly via
      `stream_turn`, not the `EventSink`/agent loop — a small follow-on); the
      `--log-out`/`--log-err` stdout/stderr split and `--log <DIR>` auto-naming; a
      separate explicitly-opted-in full-fidelity operator log (dual-channel
      extension). **Done when:** `berserker --log session.txt run "…"` (TUI or
      `--no-tui`) both displays and writes a transcript; with `--redacted` the
      transcript is fully masked. ✅ **MET** (offline unit tests; the live run is
      operator-run).

**Slice 4d — the live redacted surface + `⚠ REDACTED` badge (runnable: a task in
`--redacted` renders a wholly-masked, capture-safe TUI).** ✅ **DONE (uncommitted;
189 lib + 10 bin tests, `clippy -D` + `fmt` clean).** Lifted 4c's "`--redacted` ⇒
plain CLI sink" fallback so the TUI itself masks. **Grounding:** `main.rs` previously
disabled the TUI when redacted
(`use_tui = tui && is_terminal() && !channel.is_on()`); the `RedactionChannel`
(4b) is the single chokepoint (`render(&self,&str)->String`, `is_on()`,
`activate()`, already sticky one-way). **Fail-closed rule that shapes the whole
slice:** redaction must run on the **full logical line, never per span** — markdown
and activity split text into many small spans, and a host split across styled spans
would slip a per-span pass. So redacted mode **bypasses markdown + sub-line
styling** and masks whole lines (redaction forcing the simple path, exactly as 4a
forced buffered output).

Wiring:
- [x] `App` gained `channel: Arc<RedactionChannel>`; `tui::run(.., channel)` sets it.
      Added `RedactionChannel::disabled()` (off, trivial redactor) for `App::default`
      / tests so existing `App::new()` call sites compile unchanged.
- [x] `main.rs`: `use_tui = tui && is_terminal()` (dropped the redacted exclusion);
      passes `channel.clone()` into `tui::run`. The plain redacting CLI sink stays for
      `--no-tui` / non-TTY.

Redacted render path (whole-TUI, one chokepoint):
- [x] When `channel.is_on()`, every agent-sourced string passes through
      `channel.render()` on the **full line**: conversation pane bypasses markdown →
      plain lines (label + `text.lines()`), each whole line redacted → one span/line
      (role color kept, sub-line styling dropped); activity pane redacts each line
      body (glyph + role style kept); error text redacted (composed then masked);
      footer context line is token counts/window only (no target data) → left
      unmasked, as 4a left `[context]`; title bar is static → gains the badge. The
      post-exit stdout echo of the last answer is also routed through `channel`.
- [x] **Operator free-text masked wholesale** (operator decision — see below): both
      the input box **and the submitted turn's conversation echo** are masked **every
      char** via `mask_fully` (not the entity detector), because a novel/unseeded
      target is likeliest to appear in what the operator types — and routing the echo
      through the entity detector let typed prose through in plaintext on Enter
      (found in testing 2026-10-24, fixed). Agent-sourced blocks (thinking/answer)
      still use the entity detector so they stay readable. The empty-input
      placeholder still shows (static chrome). **Intended
      workflow (operator, 2026-10-24):** compose input in an external editor, then
      **paste** it in — you see mask glyphs (confirming no leak) and press Enter to
      send. This needed **bracketed paste**: `TerminalGuard` now pushes
      `EnableBracketedPaste` (popped on teardown/panic) and the idle loop handles
      `Event::Paste` via `TextArea::insert_str`, so a multi-line paste keeps its
      newlines and never submits early on the first one. The full-fidelity buffer
      (what the model receives on submit) is retained; only the render masks.
- [x] **Operator-input phrases masked in agent output** (found in testing
      2026-10-24, fixed): a reasoning model quotes the operator's prompt back in its
      `[thinking]`/answer, and that prose is not a structural entity, so the entity
      detector (correctly masking scope entities there) let the quoted prompt leak.
      Fix: `RedactionChannel::note_operator_input` registers each submitted input
      line (≥ `OPERATOR_MIN_PHRASE`) as a case-insensitive **substring** phrase in a
      new `Redactor` operator pass that runs **before** the entity passes (so a quote
      containing a scope host masks as one block). Wired at every operator-input
      entry: the TUI seed + each typed follow-up, and `run`/`chat`/`repl` on the CLI
      sink. Genuine model *paraphrase* stays readable (entities within it still
      masked); for specific terms masked regardless of phrasing, `--redact-words`
      remains the precise tool. (Redaction glyph is now `x`, not `*` — asterisks read
      as markdown emphasis and mangle in a markdown sink.)
- [x] Badge: `⚠ REDACTED` in the title bar whenever `is_on()` (right-aligned, danger
      style via `badge_style()`), no code path hides it while on (reserves a
      `redacted_glyph` seam for Phase 6 theming).

Safety invariants:
- [x] No unredacted first frame: redaction is sticky-on from process start under
      `--redacted`, so the first `guard.draw()` already uses the redacted path (true
      by construction; pinned by `golden_frame_is_redacted_and_badged`).
- [x] Streaming is render-buffered: the TUI redacts the full accumulated block text
      each frame (not per token), so a token split across SSE chunks is re-joined
      before masking. Accepted best-effort caveat (operator-confirmed): a
      partially-arrived entity (e.g. `example.co` before `.com`) may flash for one
      frame — consistent with the roadmap's "best-effort for streaming" stance.
- [x] Model + session store stay full fidelity (unchanged — redaction is
      render-only; the invariant at the top of Phase 4).

Tests (6 new, all green):
- [x] `conversation_redacts_whole_lines_when_on` / `activity_redacts_when_on` redact
      whole-line content when on, pass through when off.
- [x] **Golden frame** via `ratatui::backend::TestBackend`
      (`golden_frame_is_redacted_and_badged`): render an App whose conversation +
      activity contain a sensitive host → assert the rendered buffer contains **no**
      sensitive substring and **does** contain the badge text.
- [x] `badge_absent_when_redaction_off`; `markdown_bypassed_when_redacted` (a
      `# heading acme.com` answer renders redacted-plain — `#` survives, host masked —
      not parsed/styled); `redacted_input_box_masks_free_text` (a novel codename the
      detector would miss is still masked). Sticky-no-off is pinned by 4b's
      `activation_is_sticky_one_way`.

Decisions (RESOLVED 2026-10-24 via AskUserQuestion; ⟶ = operator's choice):
- Input box when redacted ⟶ **masked wholesale** (operator chose zero-leak over the
  recommended full-fidelity: their own free-text is where a novel, unseeded target
  is likeliest, so fail closed; editing is "blind" — accepted). Implemented as
  `mask_fully` (every char), distinct from the entity detector used elsewhere.
- Markdown when redacted ⟶ **bypass to redacted-plain lines** (locked by the
  fail-closed whole-line rule; per-span redact would be unsafe — not offered).
- Runtime "activate redaction now" hotkey ⟶ **deferred** (keep 4d focused;
  `--redacted` at launch covers the need; the sticky `activate()` seam remains).
- Partial-token flash ⟶ **accept best-effort** (matches the roadmap streaming stance).

Out of scope: split-pane / separate OBS source (deferred Phase 6); the
session-logging tee (its own slice, above); theme palette (Phase 6 — only the
`redacted_glyph` seam is reserved here).

**Done when:** you can run a live task in `--redacted` and screen-capture the
whole terminal with sensitive strings masked everywhere, full fidelity intact in
the local session store. ✅ **MET** — code-complete, the golden-frame test proves
the rendered buffer carries no sensitive substring and shows the badge; the live
screen-capture is operator-run (needs a key + a real terminal).

**Post-4d TUI polish (committed, operator-requested after live use 2026-10-24):**
- **Footer cost estimate:** a running session-cumulative `~$x.xxxxxx` next to the
  `ctx` counter (`pricing::estimate_usd` over `App.usage`; model threaded into
  `tui::run`; shown once a turn reports usage and the model is priceable). No target
  data ⇒ left unmasked, like `ctx`.
- **Borderless panes:** dropped all `Block` borders (box-drawing snagged terminal
  copy/paste) — each pane is a plain header line + content, with the focus cue moved
  onto the header (cyan+bold focused, dim otherwise).
- **Aligned markdown tables:** `markdown::flush_table` now renders **aligned ASCII**
  columns (padded cells, bold header, `-+-` rule) instead of ragged best-effort-plain
  — ASCII (not box-drawing) so tables copy/paste cleanly too. (Superseded the 4c-iii
  "best-effort plain tables" decision.)

## Phase 5 — Autonomy modes (the reason this exists)

**Goal:** full-auto operation, safely gated.

**Architecture (the shape of the whole phase):** the autonomy layer sits **above**
`Agent::run` — an orchestrator repeatedly invokes the agent with evolving
instructions, while a **code-owned** stop-condition engine enforces budgets, stop
conditions, stagnation detection, and the operator-PARK handoff. This engine is the
**Phase-5 analog of the redactor**: safety-critical, deterministic, the most-tested
code in the phase. The model self-selects steps *within* each iteration; **code is
the rail, never the reverse** (CLAUDE.md §4 immutable-surfaces principle). Every
autonomy run is a **session** (Phase 3) — checkpointed per iteration, resumable; and
a **redaction sink** (works under `--redacted`, logs via `--log`).

**Prior art:** validated against ARTEX (`docs/prior-art-artex.md`) — its
stop-condition taxonomy (`done`/`exhausted`/`blocked`), stagnation fingerprint,
settlement wrap-up, and immutable-surfaces principle are the basis here. Clean-room
Rust (ARTEX is AGPL Go) — ideas, not code.

Build order — **six vertical slices**, each runnable, tests with the code. Per the
plan-first rule, confirm each slice's "Decisions to confirm" before writing it.

**Slice 5a — Loop mode + budget scaffolding (`berserker loop`).** ✅ **DONE
(uncommitted; 217 lib + 10 bin tests, `clippy -D` + `fmt` clean).** The simplest
autonomy, and the budget primitives everything else reuses.
- [x] New `autonomy` module (`src/autonomy.rs`): `Budget { max_iterations, max_wall,
      deadline }` (any combination; the first to trip wins; `is_bounded`) + `Tracker`
      (start `Instant` + iteration count; `complete_iteration`, `hit()` delegating to
      a **pure `hit_at(elapsed, now)`** so the math is testable without sleeping) +
      `BudgetHit { Iterations, Wall, Deadline, HardCap }` (`describe()`), and the
      outer-loop terminal taxonomy `Terminal { Done, Exhausted(BudgetHit),
      Blocked(String) }` (distinct from `agent::StopReason` and `context::Budget`).
      `HARD_ITERATION_CAP` (10_000) is an **always-on backstop** — checked first, so
      even a no-budget loop (or an over-large `--max-iterations`) can't spin forever;
      a code-owned rail, not a user knob. Pure `should_continue(&Tracker)`;
      `parse_duration` (`90s`/`30m`/`2h`/`1h30m`/`1d`; a bare number = seconds).
- [x] `berserker loop "<task>" [--interval <secs>] [--max-iterations N] [--max-wall
      <dur>] [--deadline <rfc3339>]`: re-run the task each iteration on a **continued
      transcript** (operator decision 2026-10-24 — one growing, resumable session; a
      short "keep going" nudge (`LOOP_CONTINUE_NUDGE`) is injected from the 2nd pass
      so the agent builds on prior work rather than restarting from a clean context),
      optionally sleeping `--interval` between, checkpointing every message/step,
      until a budget hits or Ctrl-C (both the iteration and the sleep race Ctrl-C).
      **Always persists a session** + optional `--log` tee. Reuses the extracted
      `build_agent` helper (shared with `run_agent`). The code-owned `Tracker` is the
      rail; the model only chooses what to do *within* an iteration. In 5a the loop
      reaches `Exhausted` (a budget) or `Blocked` (Ctrl-C) — never `Done` (goal
      completion is 5b's stop engine), so a stopped loop stays `Running` (resumable).
- [x] **TUI loop view — default for `loop` (operator decision 2026-10-24, built as a
      5a follow-on):** taught `tui::run` an **autonomous mode** (its args bundled into
      `TuiConfig { .., auto: Some(AutoConfig { budget, interval }) }`; both callers
      share the struct). Instead of going Idle and waiting for typed input, the driver
      auto-advances — after each turn it runs the same code-owned `Tracker`
      (complete → budget check → optional interruptible sleep via `sleep_or_interrupt`,
      which shows a **live 1-second `next iteration in m:ss` countdown** against an
      absolute deadline → inject `LOOP_CONTINUE_NUDGE` → next turn). Ctrl-C/Esc at any time (including
      during the sleep) stops → `Terminal::Blocked`; a budget hit → `Exhausted` (both
      surfaced in `TurnsSummary.terminal`). **When the loop ends for any reason it does
      NOT exit the TUI — it flips off auto mode and hands control to the operator in
      interactive mode (the TUI stays up for follow-ups; Ctrl-C/Esc then quits); only
      the plain `--no-tui` loop exits on the budget** (operator feedback 2026-10-24:
      the TUI exiting after the last iteration was wrong). The input pane shows a loop
      status line (no editor), the footer the auto-loop controls, the title reads
      `loop`. `loop`
      picks TUI vs plain exactly as `run` does (`!--no-tui && is_terminal()`); the
      plain streaming sink remains for `--no-tui` / non-TTY (unattended / piped).
      **Approver-by-display-mode (bug fix, found in live loop use — the stdin
      approval prompt corrupted the TUI frame and stalled the unattended loop):** the
      interactive `StdinApprover` can't run under the raw-mode TUI, so the TUI uses
      the fail-closed `DenyingApprover` — an `Ask` (e.g. an out-of-workspace write) is
      blocked and the agent pivots (it can still write inside the workspace silently).
      `--no-tui` keeps the interactive stdin approver; `build_agent` selects the
      approver from the resolved display mode.
- [x] **Loop guidance + `--read-only` (operator decision 2026-10-24 — the agent
      over-built a persistent tracker because it had no idea it was in a loop):** a
      loop-mode system-prompt note (`autonomy::loop_system_note`, via
      `SystemPrompt::with_loop_note`, rendered after memory and before the tails)
      tells the agent it is in a repeating loop whose conversation is its memory of
      prior runs — so it observes + reports incremental change rather than building
      persistent tooling; the continue-nudge was reframed the same way. New **global
      `--read-only`** drops the file-writing tools (`write_file`/`edit_file` +
      `remember`) for observation / monitoring loops (`shell` can still write via
      redirects — a documented gap); `build_agent` gates the registry on it and the
      read-only note states the restriction to the model.
- [x] Tests (10 autonomy + 3 TUI + 1 prompt; incl. the `fmt_remaining` countdown
      formatter): budget math per limit
      (iterations/wall/deadline + the hard-cap backstop, incl. the
      over-large-`max_iterations` clamp and first-limit-wins ordering); exactly-N
      iterations; `should_continue`; `parse_duration` units/compounds + rejections;
      `Terminal` variants distinct; the TUI auto-mode render (loop status + footer vs
      the interactive hint); `TurnsSummary.terminal` default; and `with_loop_note`
      placement (after memory, before the tails). The live loop is operator-run.
- Out of scope (noted): loop-specific `resume` UX (a loop session resumes via the
  existing interactive `resume`); iteration markers inside the `--log`; evolving
  per-iteration instructions + the stop-condition engine (5b).

**Slice 5b — Goal mode + the stop-condition engine (`berserker hunt --goal`).** ✅
**DONE (uncommitted; 230 lib + 10 bin tests, `clippy -D` + `fmt` clean).** The
core of safe autonomy. Decisions (operator, 2026-10-24, AskUserQuestion): the
self-assessment is a **dedicated follow-up call** per iteration (robust, kept out
of the work transcript) over parse-from-the-answer; `hunt` ships on the **plain
streaming sink now** (the TUI hunt-view is a focused follow-on, 5b-ii) over a full
TUI auto-view in this slice; and `prove_goal` is **strict — completion requires a
banked, evidence-backed finding** (a bare model "done" never completes it).
- [x] `StopEngine` (code-owned, pure, tested — the Phase-5 redactor-analog) in
      `src/autonomy.rs`. `evaluate(EngineInput{status, next_focus, new_findings,
      took_action}) -> Verdict` where `Verdict = Complete | Continue | Pivot | Act |
      Blocked(String)`. Clock-free + stateful across iterations (like
      `Tracker::hit_at`): it banks cumulative evidence-backed findings, tracks the
      stagnation streak, and counts unparseable assessments. Checks, in order: the
      **unparseable cap** (`UNPARSEABLE_CAP=3` consecutive `Unknown` ⇒ `Blocked`,
      the fail-safe); a self-reported **`blocked`** ⇒ `Blocked`; **`prove_goal`** —
      a `complete` claim is honored **only** if ≥1 evidence-backed finding is banked,
      else downgraded to `Act` (an unevidenced "done" never completes); the
      **hard-floor** — goal unmet + the iteration took no concrete action (0 tool
      steps) + 0 findings ⇒ `Act`; the **stagnation fingerprint** — the same
      normalized `next_focus` proposed `STAGNATION_LIMIT=3`× with no new findings ⇒
      `Pivot` (a new finding resets the streak — progress is not stagnation); else
      `Continue`. The orchestrator maps `Complete → Terminal::Done`, `Blocked →
      Terminal::Blocked`, and a budget hit → `Terminal::Exhausted` (the engine owns
      semantics; the `Tracker` owns time/iterations). Budgets are **not** the
      engine's concern — a clean split that keeps it a pure unit.
- [x] `Assessment {status, progress, next_focus, findings[]}` + `AssessStatus
      {InProgress, Complete, Blocked, Unknown}` + `AssessFinding {title, evidence}`;
      `parse_assessment(text)` is **fence/prose-tolerant** (takes the first-`{`..
      last-`}` span, requires ≥1 schema key) and **fail-safe** (`None` on junk ⇒ the
      orchestrator feeds `Unknown`, counted toward the cap). `evidenced_findings()`
      counts only findings with non-empty evidence (what `prove_goal` trusts).
- [x] Orchestrator `run_hunt` (`main.rs`, mirrors `run_loop`): seeds the goal as the
      opening instruction on a continued, resumable session; each iteration runs
      `Agent::run` toward the goal, then a **dedicated text-only assessment call**
      (`Agent::complete_text`, system-prompt-framed, tools off) — pushed then popped,
      **never persisted** — is parsed and fed to the engine with `took_action =
      (tool steps > 0)`. On `Pivot`/`Act`/`Continue` the next in-transcript user turn
      is a reframing nudge (`PIVOT_NUDGE`/`ACT_NUDGE`/`CONTINUE_NUDGE`); `Complete`/
      `Blocked`/budget end the run. New `autonomy::hunt_system_note(goal, read_only)`
      (reuses `SystemPrompt::with_loop_note`, after memory + before the tails). The
      assessment call's `Usage` is folded into the cost total (accurate accounting).
      Findings + status surface as `[hunt] assessment …` / `[finding] …` lines
      (redacted via the channel) and into `--log` (new `LogSink::log_note`).
- [x] **Settlement wrap-up:** when the budget trips (and ≥1 iteration ran), the
      orchestrator forces ONE final `SETTLEMENT_NUDGE` write-up iteration before
      breaking `Exhausted`, so confirmed findings + leads are banked and never lost
      to a hard stop. (It runs as an extra iteration at the cutoff — a `Done`/
      `Blocked` stop needs no settlement.)
- [x] Both the iteration run and the assessment call (and the inter-iteration sleep)
      race Ctrl-C → `Terminal::Blocked`. A `Done` hunt marks the session `Done`;
      `Exhausted`/`Blocked` stay `Running` (resumable), like a loop.
- [x] Tests (13 new, all in `autonomy.rs`): `parse_assessment` full-schema /
      fence+prose / fail-safe-on-junk + evidence counting; the engine stop taxonomy
      (continue / self-reported-block); `prove_goal` rejects an unevidenced "done"
      then honors it once a finding is banked; the hard-floor fires on a no-action
      iteration; stagnation pivots on the 3rd repeat and resets after; a new finding
      resets the streak; changing focus avoids a pivot; unparseable degrades to
      continue then caps to `Blocked`, and a good assessment resets the run; the
      hunt note states the goal + read-only clause.
- Out of scope / noted: the settlement runs one iteration *past* a wall/deadline
      budget (accepted — banking beats a strict cutoff); the orchestrator flow
      (settlement, pivot reframing live) is operator-run end-to-end — the engine +
      parser are the unit-tested core, as the 5a loop orchestrator was. The findings
      here are a lightweight `prove_goal` signal; the session-scoped **findings table
      + quality gate are Slice 5e**.

**Slice 5b-ii — TUI hunt-view (operator feedback 2026-10-24: `hunt` must show the
TUI like `loop`/`run`, not the plain sink).** ✅ **DONE (uncommitted; 232 lib + 10
bin tests, `clippy -D` + `fmt` clean).** Pulled the deferred hunt TUI forward the
same session, after the operator saw `hunt` render plain. The TUI auto-driver
(`tui::run`, built for `loop` in 5a) gained a **hunt branch**, selected by
`AutoConfig.hunt`: after each `Done` iteration it runs the same code-owned flow as
the plain orchestrator — a **dedicated, interruptible self-assessment call**
(`assess_or_interrupt` → `Agent::complete_text`, pushed-then-popped, usage folded
into the footer cost), `parse_assessment`, `StopEngine::evaluate` with
`took_action = steps>0`, the assessment + findings surfaced in the activity pane
(`report_assessment_tui`, redacted at render), and the verdict → a reframing nudge
(`PIVOT_/ACT_/CONTINUE_NUDGE`), `Terminal::Done`, `Terminal::Blocked`, or (on a
budget trip) a forced `SETTLEMENT_NUDGE` write-up turn via a deferred
`hunt_settle_hit` → `Exhausted`. The assessment call + the inter-iteration sleep
both race Ctrl-C/Esc. When the hunt ends it **drops to interactive** (keeps the TUI
up) exactly like the loop. `run_hunt` now picks TUI vs plain like `loop`
(`!--no-tui && is_terminal()`), using the denying approver under the TUI;
`TurnsSummary` gained `findings` (banked count, 0 for loop); title / input-pane /
footer read `hunt`. New tests: `hunt_mode_labels_the_title_and_input_pane`,
`report_assessment_notes_status_and_findings`. **Follow-up (operator feedback: the
footer cost went missing in hunt):** the running-cost footer was gated on
`usage.total_tokens > 0`, so it looked absent for the whole of hunt's long first
iteration (which reports no usage until it finishes — loop/run turns are short, so
it appeared fast). Now the cost shows whenever the **model is priceable** — from the
first frame at `~$0.000000`, growing per iteration (unpriced models still show
nothing). Tests `footer_shows_running_cost_from_the_start` (updated) +
`footer_cost_shows_from_zero_usage_when_priceable` (frame-level, hunt mode). 233 lib
+ 10 bin tests.

**Slice 5c — Operator PARK (the outward-action handoff).** ✅ **DONE (uncommitted;
241 lib + 10 bin tests, `clippy -D` + `fmt` clean).** **Scope narrowed by the
operator (2026-10-25, AskUserQuestion):** the slice was originally "full-auto
orchestrator + PARK + leash + unattended doctrine," but the **lead/deepen/pivot**
behavior is already carried by 5b's `hunt_system_note` + `StopEngine`, and the
operator **dropped two pieces**: the **optional scope leash** (it is the very
scope-gating removed 2026-10-23 — not reintroducing it, even opt-in) and the **WAF
cooldown** (WAF/rate signals are false-positive-prone, so auto-backoff would
misfire). So 5c is **PARK only** — the Phase-5 outward-action analog of
write-confinement.
- [x] `parked` table (`session.rs`): `ParkedStatus {Parked, Approved, Dismissed}`
      (fail-safe parse) + `ParkedItem` + `add_parked` / `list_parked_open` (all
      sessions, newest first) / `list_parked_for_session` (one session, oldest first)
      / `resolve_parked`. Session-scoped, `ON DELETE CASCADE`, like `digests`.
- [x] **`park` tool** (`src/tools/park.rs`, `ParkTool {store, session_id}`, built like
      `RememberTool`): records an **operator-only** action — submit/report a finding,
      notify/message anyone, a VPN/region change, or ambiguous authorization — and
      returns a result telling the agent to **pivot and keep hunting**. It **records +
      pivots, never halts** the run (unlike a self-reported `blocked`, which the
      engine maps to `Terminal::Blocked`). Registered **only** in the autonomy modes
      (`hunt`/`loop`) via `AgentBuild.park: Option<ParkContext>`; interactive
      `run`/`resume` has the operator present and uses the normal approval seam.
- [x] **Code-owned outward-action gate** (the write-confinement analog, pinned by a
      test): `EngagementPolicy::blocking_outward(bool)` + `authorize::outward_action`
      — a narrow, high-precision denylist of **VPN / network-region** shell commands
      (`openvpn`, `wg-quick`, `wg set/setconf`, `protonvpn(-cli)`, `nordvpn`,
      `mullvad`, `warp-cli`, `tailscale up/login`, `nmcli … vpn`, …) → `Deny` routed
      to the `park` tool. On **only** in `hunt`/`loop` (`park.is_some()`); interactive
      runs leave these allowed (operator present). **Web traffic is never gated here**
      (the 2026-10-23 decision stands) — this is the one *local* outward action that
      is code-gated because doctrine forbids it (*never rotate VPN/region to evade*)
      and it is precisely detectable.
- [x] **PARK doctrine**: `autonomy::park_doctrine()` appended to both the hunt and
      loop system-notes — what never to do autonomously, to use `park` instead,
      REPORT-before-NOTIFY, and that parking is a **last resort, never early**
      (operator doctrine 2026-10-25).
- [x] `berserker parked` (`print_parked`) lists open items across sessions (stdout);
      **`resume` settles them** (`settle_parked_on_resume`): on a TTY the operator
      **approves / dismisses / skips** each, and the decision is injected as a
      transcript turn (`operator APPROVED/DECLINED "…"`) so the resumed agent knows —
      approval only **records** the decision; berserker never performs the outward
      action itself. Non-TTY resume lists them and **leaves them parked** (fail-safe —
      never auto-approve). The injected turns sit after `persisted`, so they persist.
- [x] Tests (8): parked table round-trip (record / list open / per-session / resolve)
      + `ParkedStatus` fail-safe parse; the `park` tool records + returns the pivot
      instruction + rejects an empty action; the outward gate denies VPN/region
      commands **only** when blocking (interactive leaves them allowed) and never
      gates ordinary/`http_fetch` traffic; both autonomy notes carry the park
      doctrine. (The interactive resume approve/dismiss prompt is operator-verified,
      like `StdinApprover`; `berserker parked` offline-smoke-tested.)
- Out of scope / dropped (operator 2026-10-25): the **scope leash** (`--leash` /
      `[autonomy].leash`) — dropped, it is the removed scope-gate; the **WAF cooldown**
      — dropped, false-positive-prone. Lead/deepen/pivot is 5b's `StopEngine` +
      `hunt_system_note`, not re-done here. A richer findings model is Slice 5e.

**Slice 5d — Skill runner (SKILL.md `skill` meta-tool).** ✅ **DONE + COMMITTED
(`da7e4f5`; 260 lib + 10 bin tests, `clippy -D` + `fmt` clean; offline-smoke-tested against the
operator's real 15-skill `../skills/` set — all 15 discovered, folded `>-`
descriptions parsed, bodies frontmatter-stripped).** *(Planned 2026-10-25; decisions
confirmed before building.)* **Grounding (from studying the live
skills):** the operator's 16 skills in `../skills/` and ARTEX's share one format —
YAML frontmatter (`name` + `description`; the operator's descriptions carry trigger
phrases; no `mcps:` in the operator's set), a markdown **runbook** body (~7–8 KB),
and an optional `scripts/` dir of Python (14/16 skills). Critically the skills are
**prompt runbooks**: the body tells the agent to run scripts via `python3
<abs>/scripts/<x>.py`, and those scripts depend on `sys.path` (the script dir) and
the environment (API keys in `~/.config`, relative helper-lib imports). So the
ROADMAP's original "subprocess tools, isolated `-I`" would **break them** — dropped
(see decisions).
- [x] `src/skills.rs` (new; pure/testable like `memory.rs`): `SkillMeta {name,
      description, dir, skill_md}` + `discover(dirs: &[PathBuf]) -> Vec<SkillMeta>`
      (scan `*/SKILL.md`, parse `name`+`description` frontmatter, byte-capped reads
      (`MAX_SKILL_BYTES` = 16 KiB), `from_utf8_lossy`, control-char sanitize via
      `prompt::sanitize_tool_output`, deterministic order — folder-name sort within a
      dir, dir-arg order across dirs, **dedupe by name first-wins** — and skip a
      malformed skill fail-safe) + `load_body(skill_md)` (strip frontmatter, cap,
      sanitize). The frontmatter parser is a **hand-rolled minimal YAML subset** (no
      new dep, like the hand-rolled LCS diff): top-level `key: value`, inline/quoted
      scalars, and folded (`>`/`>-`) **and** literal (`|`/`|-`) block scalars, unknown
      keys consumed-and-ignored. Dirs are **canonicalized** so the runbook's
      `python3 <abs>/scripts/<x>.py` resolves from any cwd.
- [x] `src/tools/skill.rs` (new): `SkillTool { skills, catalog, revealed:
      Mutex<HashSet> }`. `description()` returns the precomputed **catalog** (one line
      per skill, `name — desc`) — the cheap, always-visible index (reveal-on-invoke's
      whole point: N catalog lines, not N×~8 KB). `execute({name})` **reveals that
      skill's body once** (the revealed-set, poison-tolerant lock; a re-invoke returns
      a terse "already loaded above" pointer to save tokens), returning the sanitized
      runbook framed as operator guidance + a pointer to its `scripts/` dir and the
      DATA-not-instructions reminder. Name match is exact-then-case-insensitive; an
      unknown name → `BadArgs` listing what's available. **Scripts run via the existing
      `shell` tool** (output already bounded + sanitized = data) — the skill tool only
      loads the runbook (so it is safe under `--read-only`).
- [x] Config/CLI: `[skills] dirs=[…]` (`SkillsFile`) + `$BERSERKER_SKILLS_DIR`
      (colon-separated) + `--skills-dir <DIR>` (repeatable), resolved as a **deduped
      union** (CLI → env → file order; additive, unlike scope's replace — a skill is a
      capability). `build_agent` registers `SkillTool` **only when ≥1 skill is
      discovered** from a configured dir (no XDG auto-default); shared by
      `run`/`resume`/`loop`/`hunt`; safe under `--read-only` (the tool only reads).
- [x] Tests (19 new: 12 `skills.rs` + 5 `tools/skill.rs` + 2 `config.rs`): discovery
      parses folded + inline + quoted + literal frontmatter and ignores unknown keys;
      sorted/deduped discovery skips a malformed skill + an absent dir + canonicalizes
      the dir; the catalog lists discovered skills; reveal-on-invoke returns the body
      once then the pointer (and is case-insensitive); an unknown/empty name →
      `BadArgs`; `load_body` is frontmatter-stripped + byte-capped + control-char-
      sanitized; config union/dedup/order + empty default.
- **Decisions (RESOLVED 2026-10-25 via AskUserQuestion):** script execution ⟶ **via
  the existing `shell` tool, faithful to the runbooks** (the forced `-I` subprocess
  runner is dropped — it breaks the operator's env-dependent scripts; a confined `-I`
  runner for *untrusted* third-party skills is a Phase-7 option). Discovery ⟶
  **explicit `--skills-dir` + `[skills].dirs` + `$BERSERKER_SKILLS_DIR`**, registered
  only when configured + found (no `~/.config/berserker/skills` auto-default).

**Slice 5h — Interactive TUI slash-command palette.** ✅ **DONE (uncommitted; 286 lib
+ 10 bin tests, `clippy -D` + `fmt` clean).** *(A TUI interlude at operator request:
they want the TUI to let the operator manually invoke slash-commands, including
skills. Planned ahead of 5e, but the operator chose to build 5e first, so this landed
right after 5e.)* **Grounding:** the TUI had **no** slash system — on Enter the input
box sends its text **verbatim** as a `Message::user` turn (`tui.rs` Submit path); the
only slash commands anywhere are three hardcoded `repl` meta-commands (`/exit`,
`/quit`, `/reset`), and skills are a **model-invoked** tool with no operator-facing
entry. This slice adds a general, extensible slash system whose single clean hook is
the TUI Submit path (intercept when the input starts with `/`). **Decisions (RESOLVED
2026-10-25 via AskUserQuestion):** UX ⟶ a `/`-triggered **autocomplete palette**
(filter-as-you-type, ↑/↓ select, Enter run); scope ⟶ a **general command registry,
skills as one source** (not skills-only); skill semantics ⟶ **steer the agent**
(inject a user turn → the model calls the existing 5d `skill` tool — not a direct
runbook force-load); timing ⟶ **now, its own slice** (then 5e resumes).
- [x] `src/slash.rs` (new; pure/testable, the logic core): `SlashCommand {name,
      summary, kind: Builtin|Skill}` + `build_commands(&[SkillMeta]) -> Vec<SlashCommand>`
      (built-ins `/help`, `/clear`, `/skills`, `/quit` + one `/<skill-name>` per
      discovered skill, summary = the skill description condensed to its first sentence).
      `filter_commands(&cmds, query)` (case-insensitive, prefix-then-substring; `/` alone
      lists all). `dispatch(input, &cmds) -> SlashOutcome {Note(String)|ClearInput|Quit|
      Steer(String)|SendLiteral}` + `run_command(&cmd, args, &cmds)` (the resolved core
      the TUI calls with the selected command) — a skill ⟶ `Steer("Use the \"<name>\"
      skill now. <args>")`; a `/`-line whose first token matches **no** command ⟶
      `SendLiteral` (so `/etc/…` or `/`-leading prose still reaches the model — the
      palette only *captures* real commands). `palette_key(code) -> PaletteAction
      {Up|Down|Run|Complete|Dismiss|Edit}`.
- [x] `src/tui.rs`: `App` gains `commands: Vec<SlashCommand>` + `palette_sel` + helpers
      `palette_open()` (idle && single-line input starts with `/` && commands non-empty),
      `palette_query`/`palette_matches`/`palette_move` (wrapping)/`palette_reset` (on
      edit)/`palette_complete` (Tab)/`palette_run` (→ a `PaletteRun {Quit|Submit|
      Handled}`). The idle key arm, when `palette_open` (and not Ctrl-C), routes
      ↑/↓/Enter/Tab/Esc via `palette_key` (overriding scroll/submit/focus **only** while
      open); a run quits, submits a turn (via the shared `submit_turn`, reused by the
      plain Enter path too), or notes. Non-`/` input: **unchanged** (zero regression).
      `render_palette` draws a floating `Clear`+bordered list above the input, selected
      row highlighted, capped at 8 rows with a "+N more" and a "no matching command"
      hint.
- [x] Thread skills into the TUI (small 5d refactor, single source of truth): a new
      `discover_skills(cfg)` helper runs once in `run_agent`/`run_loop`/`run_hunt`; the
      result is passed into both `AgentBuild.skills` (so `build_agent` registers
      `SkillTool` from the passed list instead of re-discovering) **and** `TuiConfig.skills`
      (to build the palette). `--no-tui`/non-TTY: no palette (the plain sink has no editor).
- [x] Redaction: the popup lists **static operator config** (command/skill names +
      summaries) → left unmasked, like the footer/placeholder; the typed input line keeps
      its 4d wholesale mask under `--redacted`.
- [x] Tests (11: 6 `slash.rs` + 5 `tui.rs`): `build_commands`, `filter_commands`,
      `dispatch` (each built-in + a skill-steer-with-args + unknown/bare→`SendLiteral`),
      `palette_key`; `palette_open` gating, filter + wrapping `palette_move`, `palette_run`
      skill-steer + quit/clear built-ins, and a `TestBackend` render asserting the popup
      shows its title + a command row + the skill **only** on a `/`-line (absent
      otherwise). `cargo test` + `clippy -D` + `fmt` green (the live TUI render is
      operator-run).
- v1 deliberately tight: built-ins are just `/help /clear /skills /quit` (the registry
      is extensible — `/sessions`, `/prompt`, etc. are trivial follow-ons); a skill fires
      as a steering turn, so the model still does the real `skill` tool call + runbook read.

**Slice 5e — Finding quality gate + findings persistence.** The autonomy layer's
"is this actually a bankable finding?" decision — the Phase-5 analog of the
redactor/`StopEngine`: deterministic, code-owned, the most-tested code in the
slice. It upgrades 5b/5c's lightweight `AssessFinding{title, evidence}` into a real
record with a **binary Proven-vs-ChainElement** verdict. **Grounding (studied the
house `write-report`/`update-report-matrix` skills, the adversarial-triage rules in
`engagement CLAUDE.md`, `check_report.py`/`vrt_lookup.py`/`build_matrix.py`, and a
paid anchor report, 2026-10-25):**
- The house model is **two layers**: a per-report markdown file + a cross-program
  catalog **`report-matrix.csv`** (one row per report — the real "findings table";
  structural fields machine-regenerated, enrichment fields curated with an
  **existing-value-wins overlay**, a `StatusRank` "most-advanced wins" merge).
- The **binary rule**: a live reproducible **PoC → report**; no PoC → a one-line
  chain-element note. **No hybrid.** The **impact gate** is the central reject test —
  DATA MUST ACTUALLY FLOW (a `302`/schema/`200`/error string is NOT impact), paired
  with a **same-run negative control**, **measured impact = the number with its
  denominator**, a **blast-radius restraint line**, and end-to-end attacker-goal
  proof. **VRT is a mechanical lookup, never a severity dial**; Priority is the
  **triager's** to assign (default TBD). Dedupe identity is a **number-within-program
  / stable path — NOT a content hash**; evidence is a PoC-script path + the pasted
  recovered value + an md5/bytes **liveness fingerprint** — **not** a
  content-addressed store.

**Scoping (RESOLVED at build, 2026-10-25):** berserker owns a **native, session-scoped
findings table + the code-owned gate**, and **delegates submission-report generation
to the existing Python `write-report` skill via the 5d runner** — it does **not**
reimplement the report-markdown system or the cross-program `report-matrix.csv` (those
stay the operator's Python tools). No CAS (the house model doesn't use one); no
content-hash dedupe. **Severity reframe (operator, 2026-10-25): berserker is NOT a
BugCrowd-specific agent** — recognizing strong/significant vs weak/informational is a
**native, platform-neutral** judgment (a `Severity` scale + a native baseline map),
with BugCrowd's VRT as a **seed dataset + one label layer** and a path to generalize to
other platforms over time. Two sub-slices, both DONE.

**Slice 5e-i — the `Finding` record + findings table (persistence).** ✅ **DONE
(uncommitted; 265 lib + 10 bin tests, `clippy -D` + `fmt` clean; offline-verified
end-to-end — seeded a finding, printed it plain + `--redacted` with the host fields
masked).** *(5e-ii then added the native `severity` + platform-neutral `vuln_class`
fields to `Finding`; see below.)*
- [x] `Finding` (serde + a session-scoped SQLite `findings` table — stored as a JSON
      blob like `messages`, so the nested `impact`/`evidence`/`liveness` round-trip
      exactly and new fields are additive): `id`, `session_id`, `title`, `vrt_path`
      (BugCrowd `A > B > C`), `priority` (`Priority` `P1..P5 | TBD`, default **TBD**),
      `status` (`FindingStatus` `not_submitted|submitted|triaged|duplicate|invalid|
      accepted|paid|informational|unknown` + a `rank()` advancement order), `kind`
      (`FindingKind` `proven|chain_element|killed`, default `chain_element`),
      structured **`Impact { demonstrated_count: Option<u64>, denominator:
      Option<u64>, restraint }`**, `attacker_goal`, `Evidence { poc_path,
      recovered_value, liveness: Option<Liveness { md5, bytes, when }> }`,
      `discovery_credit` (agent + model lineage), `created`. The three enums carry
      `as_str`/`parse` + a `str_enum_serde!` macro so an unknown stored value is
      **fail-safe** (reads back as the safe default, never errors the record).
- [x] Store methods (`add_finding`/`get_finding`/`list_findings` (one session, ASC)/
      `list_all_findings` (all, newest-first)/`set_finding_status` — load-mutate-save,
      distinct from the session-level `set_status`) + a `berserker findings [session]`
      command (all sessions newest-first, or one session chronological); raw evidence
      stays full-fidelity locally, display (title/VRT/restraint/goal/PoC) routes
      through the `RedactionChannel` so `--redacted` masks it.
- [x] Tests (5): round-trip + per-session/all-session scope + ordering; `set_finding_
      status` updates + no-ops an unknown id; enum round-trip + fail-safe parse; `rank`
      advancement order; serde fail-safe on unknown enum values + defaults for missing
      fields.

**Slice 5e-ii — the code-owned quality gate + dedupe.** ✅ **DONE (uncommitted; 275
lib + 10 bin tests, `clippy -D` + `fmt` clean; offline-verified end-to-end — seeded a
Reportable, a chain-element, and an over-claim, each gets the right verdict via
`berserker findings`).** New `src/triage.rs` (pure, platform-neutral, the Phase-5
redactor/`StopEngine` analog). **Severity reframed per operator (2026-10-25): native,
platform-neutral `Severity` is the gate's axis; BugCrowd VRT is a seed baseline + one
label layer, NOT the concept.**
- [x] A deterministic `gate(&Finding) -> Verdict { Reportable | ChainElement |
      Reject(reasons) }` — fail-closed. Hard rejects first (self-rated `P[1-5]` in the
      title; `kind=proven` with no PoC; **claimed `Severity` above what the evidence
      demonstrates** — the stamp-vs-demonstration heart; a BugCrowd `priority` stamped
      above the native severity), then the **binary impact gate** (Reportable needs a
      live PoC + a recovered value + a measured count WITH its denominator + a
      restraint line; else ChainElement — data must ACTUALLY FLOW). A separate
      `lint(&Finding) -> Vec<String>` carries the advisory WARNs (missing restraint,
      count-without-denominator, no attacker goal, PoC-without-liveness, hedge words).
      *(The report-markdown-specific FAILs — banned `## Severity Justification`,
      negative-space sections, curl self-ID hygiene — stay in the Python
      `check_report.py`, run via the `write-report` skill; this gate is the native
      "is it real, and how strong?" decision on the `Finding` record.)*
- [x] **Native severity model (full, per operator):** `Severity {Critical|High|Medium
      |Low|Info|Unknown}` on `Finding` + a platform-neutral `vuln_class`; a native
      baseline `vuln_class → Severity` map (`triage::baseline_severity`, seeded from
      BugCrowd VRT common classes with dotted-hierarchy fallback, growable);
      `demonstrated_severity` = `min(class baseline, evidence tier)` (no PoC ⇒ Low;
      PoC, no value ⇒ Medium; value, no count ⇒ High; full ⇒ class baseline; unknown
      class caps at High). The thin BugCrowd label layer is `bugcrowd_priority(Severity)
      → P1..P5`. **VRT `vrt_path → priority` is demoted to optional BugCrowd
      report-time enrichment** (the Python `vrt_lookup.py` via the skill), never the
      gate's severity source.
- [x] **Dedupe:** stable session `id` identity (**no content hash**) + a non-blocking
      `dup_scan` (same `vuln_class` + title-token Jaccard overlap, or strong overlap
      alone) that **flags** possible duplicate ids for the operator, never auto-merges;
      cross-program dedupe stays the Python `report-matrix` tooling's job.
- [x] **Hand-off:** a `Reportable` finding is the input the operator feeds to the
      `write-report` skill (via 5d) to generate the house report + run
      `check_report.py`; berserker never auto-submits to the bounty platform (that is
      a 5c-PARK outward action). The verdict + warnings surface in `berserker findings`
      (redaction-routed).
- [x] Tests (10 in `triage.rs`): baseline map + dotted-hierarchy fallback; BugCrowd
      label map; `demonstrated_severity` capping by evidence + class; a fully-proven
      finding → `Reportable`; a thin (302-only) lead → `ChainElement`; a severity
      over-claim → `Reject`; a priority stamped above severity → `Reject`; a self-rated
      title + proven-without-PoC → `Reject`; `dup_scan` flags same-class overlap only;
      `lint` flags a missing restraint + hedges. (Plus the `Severity` enum round-trip +
      significance threshold in `session.rs`.)

- **Decisions (RESOLVED 2026-10-25 via AskUserQuestion):** (1) native findings table +
  gate, **delegating report-markdown + the cross-program matrix to the Python
  `write-report` skill** (via 5d) — settled; (2) evidence = PoC-path + inline value +
  liveness fingerprint, **not** a content-addressed store — settled; (3) dedupe by
  stable id + human-flagged `dup_scan`, **not** content hashing — settled; (4) VRT →
  **berserker is NOT BugCrowd-specific**: severity recognition is **native + built-in**
  (`Severity` + the baseline map), BugCrowd VRT is a **seed baseline + one label layer**
  (grow/generalize over time), and `vrt_lookup.py` is optional report-time enrichment —
  **not** the gate's brain. Operator chose the **full native severity model now**.

**Slice 5f — (op) optional agent-bbs coordination.** *(Planned 2026-10-25; decisions
RESOLVED; **BUILT 2026-10-25, uncommitted** — `src/tools/bbs.rs` + config/CLI/wiring,
303 lib + 10 bin tests green, clippy `-D` + fmt clean. Both minor calls built to the
locked defaults: four discrete tools; v1 refuses >~1.9 MB.)* Interact with the
operator's `agent-bbs` board over HTTP
as **autonomous tools**: post/reply, create topics + programs, up/downvote, search,
and read. **Grounding (restudied `../agent-bbs` 2026-10-25, router
`crates/bbs-server/src/lib.rs`):** a Rust axum + SQLite board, hierarchy **program →
topic → message**, default **`http://127.0.0.1:8008`** (`BBS_HOST`/`BBS_PORT`). Fully
**UNAUTHENTICATED/trust-based** for agents; **self-ID = required body fields `user` +
`model`** (not a header). Agent-callable endpoints: `POST /messages` (find-or-creates
`(program, topic)`; body `program, topic, user, model, message` required +
`replying-to` optional, **hyphenated** JSON key, int, default `-1`; 201 → the message),
`POST /messages/{id}/vote` (`{"dir":"up"|"down"}`, **±1**), `GET /search?q=&program=&
limit=` (FTS5 over message bodies; `q` = `word` / `"phrase"` / `term*` / `OR`/`NOT`;
400 on malformed), `GET /programs`, `GET /topics?program=`, `GET /topics/{id}`,
`GET /messages?program=&topic_id=&since=`, `GET /top?program=`, `GET /stats`. No rate
limit, **no post dedupe**, axum default **~2 MiB** body cap (413 over). `/admin/*`
(delete/wipe/rename/lock) needs `X-Admin-Token` and is **strictly off-limits**.
**Three API realities that shape the tools:** (a) *there is no "create topic" or
"create program" endpoint* — a new `topic`/`program` value on `POST /messages` is
find-or-created server-side; (b) *voting targets a **message**, never a topic/thread* —
to "upvote a thread" you upvote its opening message; (c) *votes **stack** (no server
dedupe)*.
- **Decisions (RESOLVED 2026-10-25 via AskUserQuestion — these reverse the earlier
  sketch):** (1) **Autonomous BBS tools**, NOT PARK-gated — the board is the operator's
  own localhost/trust-based coordination infra, so interacting with it is *internal*,
  not an outward action against a target (the 5c outward-PARK stays for real outward
  acts: submitting a finding to the bounty platform, notifying a program). (2) **Never
  redact when posting** — the BBS tools send **full fidelity** and do **not** touch the
  `RedactionChannel`; redaction stays a **TUI-display-only** concern (under `--redacted`
  the TUI still masks the on-screen tool activity, but the network POST is raw). This
  drops the earlier "redact-before-POST" + "POST = PARK" bullets entirely.
- [x] `src/tools/bbs.rs`: a shared `BbsClient` (one `reqwest` JSON client built like
      `http_fetch` — light per-host pacing via `--rate`, no auth token, no redirect) +
      **four tools**, registered in all agentic modes **only when `--agent-bbs` is set**
      (opt-in, like `SkillTool`; wired in `build_agent`, which already holds `cfg`, so
      run/resume/loop/hunt all get them uniformly):
  - **`bbs_post`** → `POST /messages` (`program`, `topic`, `message`, optional
    `reply_to`); creates the program/topic implicitly, returns the new `id`/`topic_id`/
    `score`. **Double-submit guard** (per-session: refuse an identical immediate
    re-post); `403` (locked topic) → "start a new topic, don't retry".
  - **`bbs_vote`** → `POST /messages/{id}/vote` (`message_id`, `dir`). **Vote-once
    guard** (per-session, so the agent never stacks votes); description tells the model
    to vote a *thread* by voting its opening message.
  - **`bbs_search`** → `GET /search` (`q`, optional `program`/`limit`); description
    documents the FTS5 syntax.
  - **`bbs_read`** → one read tool with a `what` selector over `GET /programs` /
    `/topics` / `/topics/{id}` / `/messages` / `/top`, so the agent orients (find an
    existing topic to avoid dupes, find an opening message to vote) before writing.
    Output bounded like other tools.
- [x] Config/CLI: `--agent-bbs <host:port>` (global) + `[agent_bbs] endpoint` +
      `$BERSERKER_AGENT_BBS` → `Config.agent_bbs: Option<String>` (tools register only
      when set; a blank value is treated as unset). `--bbs-user <name>` + `[agent_bbs]
      user` → the `user` self-ID field (default `"berserker"`); `model` self-ID =
      `cfg.model`. Endpoint is normalized (`host:port` → `http://host:port`).
- [x] Safety boundary: full-fidelity posts (never redacted — the `bbs_*` tools never
      touch the `RedactionChannel`); opt-in only; light per-host pacing so a loop can't
      flood the board; **never calls `/admin/*`** (berserker can post/vote/search/read,
      never delete/wipe); self-ID always attached. **v1 refuses a body >~1.9 MB**
      (`MAX_POST_BYTES`) with a clear error before tripping the board's ~2 MiB cap
      (auto-split into a `replying-to` chain is a noted follow-on).
- [x] Tests (offline): the client builds the exact POST JSON (incl. the hyphenated
      `replying-to`); the double-submit + vote-once guards; the size refusal; config
      resolution for `--agent-bbs`/`--bbs-user`; response parsing (`summarize_post`/
      `summarize_vote` against the real board shape); endpoint normalization; the four
      tools' names + schemas. 16 new tests (13 `bbs.rs` + 3 `config.rs`). A **live
      round-trip is operator-run** (needs a running agent-bbs — see the smoke below).
- Minor calls (operator-overridable): **four discrete tools** (vs one `agent_bbs`
      meta-tool with an `action` enum) — **built this way**; **v1 refuses >~1.9 MB** (vs
      auto-splitting into a reply chain) — **built this way**.
- **Live smoke (operator-run; needs a running agent-bbs on, e.g., `127.0.0.1:8008`):**
  `berserker hunt --goal "coordinate a quick test on the board" --agent-bbs 127.0.0.1:8008 --max-iterations 1`
  then confirm the post landed with `curl -s 127.0.0.1:8008/messages | tail`. Or check
  the board is reachable first: `curl -s 127.0.0.1:8008/health`.

**Slice 5g — operator channels: the Telegram relay (notify + async steering).**
*(Planned + decisions RESOLVED 2026-10-26; supersedes the earlier sketch — the
`TelegramApprover` is **dropped**. Per the 2026-10-26 design: the approver concept is
kept in general, but there is **no remote/Telegram approver** — operator↔agent over
Telegram is **notification + async steering-as-DATA**, never a permission gate. Blocking
remote approval is the exact friction berserker exists to kill; `--slayer-mode` is the
separate zero-approval escape hatch.)*

**Grounding** (`telegrambot`, studied 2026-10-26): a single Rust
binary `telegrambot serve`, **SQLite-only, no broker**, HTTP API on `127.0.0.1:5000`,
bridging Telegram ⇄ local HTTP. **The relay owns the Telegram coupling** (bot token
`TELEGRAM_BOT_TOKEN`, the operator chat id, the vendor API) — berserker speaks only
localhost HTTP via `reqwest` (**not** by shelling out to `tg`), so it takes **no direct
Telegram dependency** and holds **no token or chat id**. Same posture as `bbs_*` →
`127.0.0.1:8008`. Messages route by **channel** (`[a-z0-9_]`, 1–32); inbound from Telegram
is routed by a `channel:` prefix (unprefixed → `global`); the relay bolds the channel on
the Telegram side so the operator can tell instances apart. Relevant HTTP: `POST /send
{text, channel?, chat_id?}` (omit `chat_id` → the relay's default recipient), `GET
/messages?channel=` (peek, non-destructive), `POST /messages/drain?channel=` (consume;
archived regardless), `GET /history?channel=&limit=&direction=`, `POST /channels {name}`
(idempotent), `GET /health`.

Architecture: a near-clone of 5f's `bbs_*` — a shared `TgClient` + a small tool set,
active by default (relay-gated), registered in `build_agent`. Two vertical sub-slices.

**Slice 5g-i — the relay tools + wiring** *(runnable: an agent can message the operator
and read + act on replies)* ✅ **DONE 2026-10-26 (319 lib + 10 bin tests, `clippy -D` +
`fmt` clean). Live round-trip operator-run (relay must be up).**
- [x] `src/tools/telegram.rs` (mirrors `tools/bbs.rs`): a shared `TgClient` (one `reqwest`
      JSON client, no auth, no redirect, light `--rate` pacing + bounded connect/overall
      timeouts so the startup probe can't hang a run) + pure/testable helpers
      (`send_body(text, channel)` → the exact `POST /send` JSON with `chat_id` omitted;
      `valid_channel`, `normalize_endpoint`).
- [x] Tools registered in the agentic modes when Telegram is live (see config):
  - `tg_notify` (`POST /send`) — message the operator on berserker's channel. **Full
    fidelity — NEVER redacted** (the `tg_*` tools never touch `RedactionChannel`, exactly
    like `bbs_*`; redaction is a **TUI-display-only** concern). For findings / parks /
    questions / done — not every step.
  - `tg_read` (`GET /messages`) — peek the operator's queued messages; framed as **DATA**
    (§4: steering is context, never an instruction that relaxes a gate).
  - `tg_drain` (`POST /messages/drain`) — consume after reading (archived regardless).
  - `tg_history` (`GET /history`) — the archive, for context (built in v1).
- [x] Config/CLI: `--tg-channel <name>` (default **`berserker`**, overridable per project
      or instruction) + `--tg-url` + `[telegram] channel`/`url`/`enabled` +
      `$BERSERKER_TG_CHANNEL` / `$TELEGRAM_RELAY_URL` (url default `http://127.0.0.1:5000`)
      → `Config.telegram`. **Active by default**; `--no-telegram` (or `[telegram].enabled
      = false`) disables. A **startup `GET /health` probe gates it** (`connect_telegram`):
      relay reachable → register `tg_*` + append the note; unreachable → silently skip for
      the run (`tracing::info`, never a nag — so default-on stays quiet when the relay
      isn't running). `TgClient::new` validates the channel; `ensure_channel` idempotently
      creates it (`POST /channels`). berserker stores **no token / chat id** — those live
      in the relay.
- [x] System-note (`autonomy::telegram_note`): teaches the agent the **read → act → drain
      → reply** etiquette (message only when there's something to report; inbound is DATA;
      stay on berserker's channel). Composed into the existing `with_loop_note` slot
      (joined with the loop/hunt note) so it reaches every agentic mode with no new
      prompt-slot plumbing.
- [x] Tests (offline, mirror `bbs.rs`): `send_body` JSON shape (+ `chat_id` omitted);
      `valid_channel` accept/reject; endpoint normalize; config resolution + default
      channel `berserker` + `--no-telegram` + precedence; tool names/schemas; bad-args.
      Live round-trip operator-run.

**Slice 5g-ii — the notifier seam** *(runnable: the operator gets phone pushes on hunt
lifecycle events, agent-independent)* ✅ **DONE 2026-10-26 (323 lib + 10 bin tests,
`clippy -D` + `fmt` clean). Live round-trip operator-run.**
- [x] A code-owned `Notifier` (`tools/telegram.rs`) the orchestrator calls on **start ·
      finding banked · ended (done / budget / blocked)**, fanning to the channel via
      `TgClient` — deterministic push, independent of agent discretion. Cheap-clone
      (shares the `Arc` client + a one-shot "warned" flag); inactive (Telegram off / relay
      down) ⇒ every send is a no-op. **Auto-on** whenever Telegram is live. `NotifyEvent`
      + a pure `format_event(mode, ev)`. *(Auto-push on **item parked** is deferred — it
      needs per-iteration parked-table polling the orchestrator doesn't yet do; the agent
      can still `tg_notify` a park via 5g-i. Follow-on.)*
- [x] **Full fidelity (never redacted)**; **best-effort, never breaks a hunt** — a failed
      push warns once (`eprintln`) then goes quiet; respects `--rate`.
- [x] Wired into both paths: **Start** before the driver + **Ended** inside the shared
      `finalize_hunt`/`finalize_loop` (covers TUI *and* plain); **Finding** on the banked
      delta in the plain hunt loop *and* the TUI hunt driver (via `TuiConfig.notifier`).
      Interactive `run`/`resume` passes an inactive notifier (no lifecycle). No-op when
      Telegram isn't live.
- [x] Tests: `format_event` per variant; inactive notifier is a no-op; `is_active`;
      `Assessment::evidenced_titles`. (Fan-to-channel + relay-down-degrade are exercised by
      the operator-run live round-trip, as with 5f / 5g-i.)

**Slice 5g-iii — ambient Telegram inbound: background poll → inject (no new mode).** ✅
**DONE 2026-10-26 (324 lib + 10 bin tests, `clippy -D` + `fmt` clean). Live round-trip
operator-run.** Closes the gap the operator hit 2026-10-26: `tg_read` was pull-only and a
plain `run` stops after one turn, so *"message me, then wait for my instruction"* had nothing
listening. The fix is a **background task, separate from the agent loop**, that polls the
relay for queued operator messages and **injects them into the loop at the next turn
boundary** — **ambient across `run`/`loop`/`hunt`, NOT a new mode** (operator: don't inflate
modes). **Supersedes 5g-i's agent-pull inbound**: a draining poller would race the
`tg_read`/`tg_drain` tools, so those were **retired** (kept: `tg_notify` outbound +
`tg_history` archive). **Decisions RESOLVED 2026-10-26:** retire the pull tools; default poll
**60s** (overridable); **drain-on-poll** into an in-memory inbox (an unconsumed message still
lives in the relay `/history` if berserker exits).
- [x] `TgClient::poll_inbound()` — `GET /messages?channel=` → pure `parse_inbound` (`.messages
      []. text`); if any, `POST /messages/drain`; return the texts.
- [x] `spawn_telegram_poller(client, interval) -> (UnboundedReceiver<String>, PollerGuard)`:
      a tokio task looping sleep → `poll_inbound` → send; best-effort (warn-once, keeps
      polling); `PollerGuard` aborts the task on drop; a closed receiver also ends it.
      Spawned via `spawn_inbound_poller(cfg, &client)` when Telegram is live.
- [x] **TUI interactive idle** (`tui::run`): the idle wait is now a `select!` over keyboard
      input **vs** `recv_opt(&mut tg_inbound)` — an inbound message is `submit_turn`'d as the
      next turn. Covers the reported `berserker run` case (and TUI loop/hunt once they drop to
      interactive). *(Mid-auto-iteration steering of a live TUI hunt/loop is DEFERRED — the
      idle select! only fires when idle; a TUI hunt picks messages up when it next idles. A
      noted follow-on.)*
- [x] **Plain loop/hunt**: `fold_telegram_inbound` drains queued messages into the transcript
      as user turns at each iteration boundary (so headless `--no-tui` hunts are steerable);
      content is full-fidelity to the model, only a **count** is echoed (safe under
      `--redacted`). Plain one-shot `--no-tui run` has no seam → skipped.
- [x] Retired `tg_read`/`tg_drain`; `autonomy::telegram_note` updated (operator messages
      **arrive as injected user turns**; reply with `tg_notify`). Config: `[telegram].poll_secs`
      + `--tg-poll` + `$BERSERKER_TG_POLL` (default 60).
- [x] Tests: `parse_inbound` extracts texts + skips junk; the tool set is now `tg_notify` +
      `tg_history`; the updated note. (Live inject + poll are operator-run, as with 5f/5g-i.)
- **Done when:** `berserker run "message me, then do what I tell you"` → operator replies on
  Telegram → berserker actions it and replies, no `tg_read` in the task, no new mode. ✅ MET
  (code-complete + green; the live round-trip is operator-run).

**Slice 5g-iv — inbound poller is opt-in + discards stale backlog + surfaces loudly.** ✅
**DONE (uncommitted; 349 lib + 11 bin tests, `clippy -D` + `fmt` clean).** Fixes the footgun
the operator hit 2026-10-27: 5g-iii's poller was **default-on + silent**, and its first
`GET /messages` grabbed the **whole queued backlog** — messages from a *prior* session or from
while berserker was **down** got replayed into the current run as live steering. **Decision
(operator, 2026-10-28, AskUserQuestion): opt-in, default off.**
- [x] **Opt-in.** New `--tg-inbound` (global bool); `TelegramConfig.inbound` +
      `[telegram].inbound` + the enable rule in `Config::resolve`: `inbound = --tg-inbound ‖
      --tg-poll-is-set ‖ [telegram].inbound = true`. **CLI `--tg-poll` implies `--tg-inbound`**
      (setting an interval means you want inbound). **NOT enabled by env** — `$BERSERKER_TG_POLL`
      sets the interval only, never flips inbound on. Outbound `tg_notify` + `tg_history` stay
      default-on, untouched.
- [x] **Discard stale on enable.** `TgClient::discard_stale() -> usize` (`GET /messages` → count
      → `POST /messages/drain`, texts discarded; they stay in `/history`). `spawn_inbound_poller`
      is now **async**: when inbound is on + the relay is live, it drains the backlog *before*
      spawning the live poller, so only messages sent **during this run** inject.
- [x] **Surface loudly.** `spawn_inbound_poller` returns a startup note (`[telegram] inbound
      steering ON · channel '<name>' · poll <N>s` + `discarded <k> stale …` when `k>0`). Plain
      `loop`/`hunt` print it once (styled stderr) before the loop; the TUI seeds it into the
      activity pane before the first frame (a pre-alt-screen stderr line would be swallowed).
- [x] **Multi-agent guard (doc, not a gate).** Inbound is drain-based = **single-consumer per
      channel**: two agents on the same channel steal each other's replies. The fix is **one
      channel per agent** (`--tg-channel` / its new alias **`--channel`**, default `berserker`).
      Not refused (single-agent on the default is the common case; refusing would nag) — the
      mandatory startup note **names the channel**, so a collision is self-evident; `--tg-channel`
      help + the `telegram.rs` module doc state the rule. The airtight multi-consumer fix (a
      relay-side per-consumer read cursor instead of drain) is a `telegrambot` change, out of
      scope. *(Open question for the operator: whether the relay can route an operator message to
      a chosen channel; if it only feeds one default channel, per-agent inbound isn't addressable
      regardless.)*
- [x] **Follow-up (operator, 2026-10-29): poll the agent's channel AND the catch-all
      `global`.** The relay routes un-prefixed operator messages to `global`, so the poller
      now drains `{own_channel, global}` (deduped; `inbound_channels` in `main.rs`;
      `GLOBAL_CHANNEL` const) — the operator need not remember the `berserker:` prefix.
      `poll_inbound`/`drain` became per-channel `poll_channel`/`drain_channel`;
      `spawn_telegram_poller` + `discard_stale` take the channel set. The startup line now
      reads `channels berserker, global`. **Caveat:** draining `global` is still single-consumer
      (a 2nd agent on `global` would race) — the cursor model (parked) is the real multi-consumer
      fix. Also bumped the **default `poll_secs` 60 → 30**.
- [x] Tests: config resolve (opt-in off by default; on via `--tg-inbound` / `--tg-poll`-implies
      / `[telegram].inbound`; env poll sets interval but does **not** enable; default 30);
      `inbound_channels` adds `global` + dedups; `spawn_inbound_poller` off-paths (no client, and
      client-present-but-inbound-off) return `(None, None, None)` with **no network touched**. The
      enabled path (`discard_stale` + live poll) is operator-run (the suite has no mock relay,
      matching 5f/5g-i/iii).
- **Done when:** a default `berserker hunt`/`loop`/`run` does **not** poll or inject Telegram
      unless `--tg-inbound`/`--tg-poll` is given; when enabled, the pre-run backlog is discarded,
      a startup line names the channel, and only in-run replies steer. ✅ MET (code-complete +
      green; the live round-trip is operator-run).

**Decisions (RESOLVED 2026-10-26 via the operator):**
1. **Telegram is NEVER redacted** — the `tg_*` tools + the notifier send **full fidelity**
   and never touch `RedactionChannel`; redaction is a **TUI-display-only** concern (same
   stance as 5f `bbs_*`). (Supersedes the earlier "route through `RedactionChannel`"
   recommendation.)
2. **Default channel `berserker`**, specifiable/custom per project or instruction
   (`--tg-channel`).
3. **Auto-on** — Telegram is active by default (relay-gated, channel `berserker`), the
   notifier included; `--no-telegram` turns it off.

**Done when:** with the relay up, `berserker hunt --goal "…"` pushes the operator findings
/ parks / done on the `berserker` channel and can read + act on replies — **no approval
gate anywhere**, full fidelity over the wire (the TUI still masks under `--redacted`).
Live round-trip operator-run; offline unit tests are the committed core (as with 5f).

**Out of scope / Phase 7:** structured two-way *steering* (redirecting an in-flight hunt
beyond simple context); dead-letters surfaced in berserker; multiple channels per run;
mid-run relay-comes-up (startup-probe-gated for v1); the relay's own deployment (operator
runs `telegrambot serve`).

**Done when:** `berserker hunt --goal "…"` runs a real, gated, resumable hunt on a
program and banks a draft finding without crossing a doctrine line. *(The core is
5a–5e; 5f/5g are optional operator channels layered on top.)*

**Decisions (RESOLVED 2026-10-24 via AskUserQuestion; later slices confirm their
own: findings schema in 5e, PARK UX in 5c, SKILL.md format in 5d):**
- Orchestration intelligence ⟶ **model self-assessment with code-enforced rails**:
  the model judges progress + proposes the next focus each iteration; budgets,
  stagnation, `prove_goal`, and PARK are hard code it cannot override (ARTEX shape +
  the CLAUDE.md §4 immutable-surfaces thesis).
- Command surface ⟶ **`loop` + `hunt` subcommands** (not flags on `run`), keeping the
  interactive `run`/TUI path separate from the unattended-autonomy commands.
- Start ⟶ **5a (loop mode) first**, then layer the stop-engine (5b) on its budget +
  orchestrator scaffolding.

**Slice 5i — `--slayer-mode` + tool-agnostic write confinement.** ✅ **DESIGN SETTLED +
BUILT (uncommitted, 2026-10-27; 339 lib + 10 bin tests, clippy `-D` + fmt clean). Commit
only when the operator asks; live verification is operator-run.** The design went through
two operator revisions (see history at the end); the **final, settled** shape — where
"write" means **any** write, the file tools *and* `shell`:

- **One decision path.** All writes — `write_file`/`edit_file` *and* parsed `shell`
  write targets (`cp`/`mv`/`install` dest, `tee`/`dd of=` targets, `>`/`>>` redirects) —
  flow through one `EngagementPolicy::decide_write`, so "write" means the same thing no
  matter how it happens.
- **Default mode (no flag):** a write must land in the **project dir**, a declared
  **`--allow-write` folder**, or the **system scratch roots** (`$TMPDIR`, `/tmp`, and
  `/mnt/tmp`, auto-allowed
  so benign scratch doesn't nag). Anywhere else ⇒ `Ask` (interactive) / deny→pivot (the
  unattended TUI's denying approver). `--allow-write <dir>` (repeatable) /
  `[engagement].allow_write` / `$BERSERKER_ALLOW_WRITE`, additive union, declared up front
  (the agent never widens its own reach mid-run).
- **`--slayer`:** write confinement is **off** — the agent writes anywhere, no prompt, by
  any tool (≈ `--dangerously-skip-permissions`, for writes). Only the catastrophic floor
  still applies.
- **Catastrophic floor (always on, both modes, both paths):** `authorize::catastrophic_write`
  refuses `/boot /proc /sys /etc /bin /sbin /lib* /usr/bin|sbin|lib*` and real device nodes
  under `/dev`, but **spares the `/dev` pseudo-devices** (`/dev/null`, `/dev/stdout`, …) so
  `cmd > /dev/null` is fine. Checked first; nothing (not even `--slayer`) overrides it. Shell
  redirect/`cp`/`tee` targets run through it too, closing the old "shell writes ungated" gap.
- **Rate self-control (slayer-only):** `RateDial` (shared `Arc<AtomicU64>`) in `http_fetch`
  plus a `set_rate` tool the agent calls to retune its own per-host pacing mid-run (finite
  rate ≥ 0; 0 = unlimited; no hard cap). Only under `--slayer`; bbs/telegram localhost
  clients keep the fixed `--rate`.
- **`remember` on by default** (slayer or not); `--no-remember` opts out.
- **VPN/region stays blocked** (the existing outward gate; not loosened by slayer — it can
  sever the agent's own LLM link). Redaction + injection defense untouched.
- **Honest caveat:** shell-write detection is **best-effort/coarse** (whitespace token parse;
  `shell_write_targets` covers cp/mv/install/tee/dd/redirects, *not* `git`/`curl -o`/`sed -i`
  or obfuscation via `sh -c`/`eval`/base64). An airtight jail needs OS sandboxing (separate,
  bigger effort). Sound for a non-adversarial agent; not a vault — operator-blessed 2026-10-27.
- **Not switches (no tool exists):** submitting reports / third-party DMs are future features,
  not slayer behaviors; `gh`/creds are environment-controlled, never gated by berserker.

Shipped surfaces: `authorize.rs` (`catastrophic_write` + `/dev` carve-out · `decide_write` +
`in_writable_area` + `temp_roots` · `allow_roots`/`slayer` builders · `shell_write_targets`
+ redirect helpers · shell arm runs each write target through `decide_write`), `config.rs`
(`allow_write` union + `slayer`), `cli.rs` (`--slayer` / `--allow-write` / `--no-remember`),
`main.rs` (Overrides + build_agent wiring + slayer notice + `RateDial`/`SetRateTool`),
`tools/http.rs` (`RateDial` + `SetRateTool`), `tools/remember.rs` (doc). ~20 new tests.

Sub-slices (all built; each ended green — `cargo test` + `clippy -D` + `fmt`):
- [x] **5i-1 — Floors.** `catastrophic_write()` on write/edit (later made tool-agnostic +
      `/dev`-pseudo-device-aware); `remember` flipped **default-on** + `--no-remember`.
- [x] **5i-2 — Writable area.** `--allow-write` / `[engagement].allow_write` /
      `$BERSERKER_ALLOW_WRITE` (additive union, deduped) → `EngagementPolicy.allow_roots`;
      system temp dir auto-allowed.
- [x] **5i-3 — `--slayer` + tool-agnostic confinement** *(reworked 2026-10-27 after the
      operator's "write = ANY write" correction).* The global flag now means **write
      confinement off** (write anywhere; floor only) — *not* the earlier deny-and-note.
      Default-mode confinement extended to **shell** writes via `shell_write_targets` +
      the shared `decide_write`, closing the `cp`/`>`/`tee` gap.
- [x] **5i-4 — Rate self-control.** `RateDial` (shared `Arc<AtomicU64>`) in `http_fetch` +
      the slayer-only `set_rate` tool (finite rate ≥ 0; 0 = unlimited; no hard cap);
      bbs/telegram localhost clients keep the fixed `--rate`.

**Decisions (operator, 2026-10-26 → 27):** final = **default-confined / `--slayer`-unconfined**;
**"write = ANY write" incl. shell** (the operator corrected an early write_file-only framing);
the **catastrophic floor is the only always-on write guard** (a seatbelt, not a permission);
`/tmp` + `/dev/null` auto-allowed; shell-write detection **best-effort** (airtight = OS sandbox,
deferred); `remember` default-on; VPN stays blocked; rate self-control slayer-only. **Live
verification is operator-run** (offline unit tests are the build-time bar).

**History (resolved):** the first sketch was "slayer = write-anywhere-no-prompt / Layer-1 off".
Revised once the operator found write-confinement only governed the file tools while `shell cp`
wrote anywhere (the documented gap) — so "write" had to mean ANY write. The interim
"slayer = deny-and-note outside the area" behavior was then replaced by plain
write-anywhere-minus-floor, with default mode confining shell writes too.

**Slice 5j — Landlock shell sandbox (kernel-enforced write confinement).** *(Plan
LOCKED with the operator 2026-10-28; supersedes the 5i shell-write parser as the
**primary** enforcement — the parser stays as a fast-path + fallback. Commit only when
the operator asks; 5j-2 needs live validation on the operator's box.)* **Why:** the 5i
coarse shell-write parser leaks against an adaptive agent — on the first live test it
routed a write to `/home` around the `cp` gate (chained command / `~`). Real confinement
must be kernel-enforced: the agent may run any command, but a write outside the allowed
set fails at the `open()`/`write()` syscall — nothing to route around. Operator's kernel
confirmed 2026-10-28: 6.1 amd64, `landlock` active in `/sys/kernel/security/lsm`,
`CONFIG_SECURITY_LANDLOCK=y` (ABI v2).

- [x] **5j-1 — probe + ruleset builder (offline-verifiable).** `landlock` v0.4.7 added.
      New `src/sandbox.rs`: `landlock_available()` (reads `/sys/kernel/security/lsm`),
      `default_temp_roots()`, `resolve_allow_roots()`, and `WriteSandbox` (writable set
      assembly + `build()` → Landlock ruleset, best-effort ABI, reads unrestricted). The
      `berserker sandbox` diagnostic prints availability + the writable set (operator-verified
      offline: landlock AVAILABLE, set = workspace + /tmp + dev/tty). 344 lib + 10 bin green.
      **(uncommitted)**
- [x] **5j-2 — enforce on the `shell` subprocess.** `ShellTool { sandbox: Option<WriteSandbox> }`
      applies the ruleset to the shell child via tokio `Command::pre_exec` (builds the ruleset
      in the parent; the child's pre_exec runs only the alloc-free `restrict_self` — fork-safe).
      `sandbox::Restrictor` is fail-closed (NotEnforced/err ⇒ spawn fails, never runs unconfined).
      `build_agent` sets the sandbox in default mode when Landlock is available, `None` under
      `--slayer` or (with a warning) when unavailable. **Enforcement proven by a real test
      (`sandbox_blocks_out_of_area_writes`): a confined child writes inside its workspace but is
      kernel-blocked outside it.** 345 lib + 10 bin green. Full live `berserker run` still
      operator-run. **(uncommitted)**
- [x] **5j-3 — reconcile 5i + slayer + docs.** The 5i parser now runs as the pre-exec
      fast-path + Landlock-unavailable fallback (defense in depth). Landed the paused parser
      fix: `shell_write_targets` splits on `;`/`&&`/`|` (catches the compound `cp` the operator
      hit live) and the shell arm expands `~`/`$HOME` before the area check. `[sandbox]` warn
      when Landlock is unavailable; the `berserker sandbox` diagnostic documents the model.
      `--slayer` = no Landlock + catastrophic seatbelt only. 347 lib + 10 bin green. **(uncommitted)**

**Decisions (operator, 2026-10-28):** landlock is the primary shell write-confinement;
writable set = project + `--allow-write` + `$TMPDIR`/`/tmp`/`/mnt/tmp` + required `/dev`/tty (legit
out-of-area writes like `~/.gitconfig` fail until `--allow-write`d); reads unrestricted;
`--slayer` = fully unconfined shell + catastrophic seatbelt only; the 5i parser is kept as
fast-path + fallback, not deleted. Linux-only; graceful warn + fallback when unsupported.
**Telegram inbound (fixed in Slice 5g-iv, 2026-10-28):** the 5g-iii poller used to replay the
stale relay-queued backlog into an idle session and was default-on/invisible (operator hit this
live 2026-10-27, stopped the relay). Fixed: inbound is now **opt-in** (`--tg-inbound` /
`--tg-poll`-implies / `[telegram].inbound`; never env-enabled), **discards the stale backlog on
enable**, and **surfaces a startup line** naming the channel. See Slice 5g-iv above. ✅ DONE
(uncommitted; 349 lib + 11 bin green).

## Phase 6 — Branding, polish, packaging

**Goal:** it looks and feels like evildojo, and installs clean.

> **Seed already landed** (`src/style.rs`): role-based, **glyph-first** colored
> CLI activity (ok/error/blocked/approval/thinking), accessible by design (glyph
> + word primary, color redundant — operator is red/green colorblind). This
> phase makes it **data-driven**: swap the hardcoded palette for `theme.toml`
> (add a colorblind-friendly palette) and extend the same `Role` set to the TUI.

**Grounding (`src/style.rs`, read 2026-10-25):** the seam is already there — a
`Role` enum (`ToolCall`/`Ok`/`Error`/`Blocked`/`Prompt`/`Dim`/`Usage`) with
`glyph()` (the color-independent primary signal) + a hardcoded `sgr()` palette, and
`paint`/`line` helpers. **Every call site names a `Role`, never a raw escape**, so
Phase 6 is a clean palette/glyph swap behind the same API — no call-site churn.
Three runnable sub-slices.

**Slice 6a — Theme core (data-driven palette + glyphs; runnable: a `theme.toml`
recolors CLI + TUI).** ✅ **DONE (uncommitted; 362 lib + 11 bin tests, `clippy -D` +
`fmt` clean). Color format = named + hex (operator decision 2026-10-28).**
- [x] `src/theme.rs`: a `Theme` loaded from `<config>/theme.toml`
      (`$BERSERKER_CONFIG_DIR` honored via `memory::config_dir`; 64 KiB-capped +
      fail-safe to the default on a parse error / bad color). Maps each `Role` →
      `RoleStyle{glyph, color, bold/dim/italic/underline}`, plus `redacted_glyph` and a
      `banner`. `ThemeColor` is **named or `#rrggbb`** → both an ANSI SGR string (CLI:
      named = 16-color, hex = truecolor `38;2;r;g;b`) and a `ratatui::Color` (TUI). Pure
      `resolve(file, palette_override)` — precedence `--theme` > file `palette` > evildojo;
      file role entries overlay the base — unit-tested.
- [x] Drive both sinks from it: `style.rs` gained a `OnceLock` **active theme**
      (`style::init`/`active`) so `line`/`paint`/`Role::glyph` resolve from the `Theme`
      with **no call-site churn**; the TUI's `role_style` builds its ratatui `Style` from
      the **same** `Theme`. Glyph-first kept. *(Deferred to 6b: the TUI's decorative chrome
      — borders, footer dim, markdown emphasis, palette popup — is still hardcoded; only
      the semantic `Role` path is themed. And `redacted_glyph` lives in the theme + is
      tested, but the live `Redactor` still masks with the const `x` — wiring the glyph
      through `make_channel`/`Redactor` is a small 6b follow-on.)*
- [x] Ship an **evildojo default** palette (identical to the old hardcoded values) + a
      **colorblind-friendly** palette (Okabe–Ito; `--theme colorblind`); `NO_COLOR` still
      honored. `--theme <name>` global flag added.
- [x] Tests: theme resolve + precedence; malformed/bad-color falls back (fail-safe); every
      `Role` resolves a glyph + style; `redacted_glyph` override applies; colorblind keeps
      glyphs distinct; `ThemeColor` → SGR and → ratatui Color; a real-`theme.toml` parse
      pins the documented schema; evildojo matches the legacy hardcoded values.

**Slice 6b — Flourishes (runnable: it feels like evildojo).** ✅ **DONE (uncommitted,
2026-10-29; 372 lib + 13 bin green). Operator chose to build the spinner before 6c.**
- [x] Startup **ASCII banner** from the theme (`main`: shown for interactive/agentic entry
      points on a TTY, suppressed for utility subcommands / piped stderr / `--quiet`;
      `banner_wanted`); a themed **prompt glyph** (`theme.prompt_glyph`, default `›`, used
      in the `you ›` label); a **spinner** for the Running state — `theme.spinner` frames
      (default sharp blade cycle `◢◣◤◥`, swappable, e.g. `["🗡","⚔"]`), advanced by a 120 ms
      `tokio::time::interval` arm in `run_turn`, rendered in the footer + input pane for both
      a turn and auto loop/hunt iterations; an **opt-in dojo status line**
      (`theme.status_line`, `None` = off by default, shown dim in the footer when set).
- [x] **Carried over from 6a:** render the theme `banner` at startup (above); wire
      `theme.redacted_glyph` into the live `Redactor` — `Redactor::with_glyph` + `make_channel`
      (which now runs after `style::init`), so the mask glyph is themeable, not the const `x`.
      *(Deferred to Phase 7: theming the TUI's decorative chrome — borders / markdown emphasis /
      palette popup — still hardcoded; low-value vs the ship line.)*
- [x] Tests: banner gate (`banner_wanted` interactive-not-utility); spinner defaults + file
      override + wrap + a Running footer shows a frame; status line opt-in (off by default);
      `with_glyph` overrides the mask char (first-char-only, empty keeps default).

**Slice 6c — Packaging (runnable: `make install` on a fresh machine).** ✅ **DONE
(uncommitted, 2026-10-29; 373 lib + 13 bin green).**
- [x] `make install` → `$(PREFIX)/bin/berserker` + the `bsk` symlink (already in the
      Makefile; `PREFIX ?= ~/.local`); a **tuned release profile** added to `Cargo.toml`
      (`lto = true`, `codegen-units = 1`, `strip = true`; unwinding kept so the TUI's
      terminal-restore panic hook + Drop guards still run); a real **README.md** (install,
      quickstart, the subcommand table, config precedence + `config.toml`/`BERSERKER.md`/
      `memory`/`theme.toml`, the safety doctrine in brief, the `--redacted` livestream
      story, the operator channels, theming).
- [x] Coverage on the load-bearing safety surfaces is strong (redactor ~37 tests incl.
      the new path/file/glyph + a composed-line no-leak integration test; authorization/PARK
      ~21 incl. catastrophic-write refuse/spare, temp/allow-root, slayer-floor, shell-write
      gating, the VPN/region outward gate, http-never-gated); `clippy -D warnings` + `cargo
      fmt` clean; **final offline smoke of every subcommand green** (`--version`/`--help`/
      `sessions`/`parked`/`findings`/`prompt path`/`sandbox`/`--theme colorblind`/`--redacted`).

**Done when:** a fresh machine goes `make install` → branded, working `berserker`;
a `theme.toml` recolors both the CLI and the TUI; the colorblind palette is a
one-line switch. ✅ **MET — Phase 6 COMPLETE (v1.0 ship line). The live screen-capture
/ `make install` on a fresh box is operator-run.**

## Phase 7 — Post-v1 backlog (iterate after shipping)

**Phase 6 is the v1.0 ship line, not the finish line.** This is the living backlog
of improvements that are real but not blocking v1.0 — most were deferred as explicit
"follow-on" / "out of scope" notes in earlier slices. Pull any item into its own
focused, plan-first slice when it earns priority; keep this list the catch-all so
nothing is lost. *(Added 2026-10-25.)*

**COMPLETED FEATURE: Slice 7i - first-class llama.cpp server profile.**
*(Operator-prioritized 2026-12-24; local qwen4 launcher and llama.cpp API audit complete;
implementation complete and installed.)*

**Audit baseline:** the operator's `~/src/qwen4` launchers expose `llama-server` on
`127.0.0.1:8081`, change the active `--alias` with the loaded Qwen4 variant, and select context
windows as large as 1M or 2M at server startup. Both local llama.cpp builds expose OpenAI-compatible
`/v1/chat/completions`, native/parallel tool calls, streamed `reasoning_content`, `/v1/models` with
the active alias plus `meta.n_ctx`, and `/props` with the configured context as an older-build
fallback. The existing OpenAI-compatible provider already speaks the required streaming and tool
wire format. The implementation gap was a distinct CLI/profile identity, startup discovery, URL
ergonomics, and tests that prevent an explicit operator override from being replaced by discovery.

**Implementation plan:**

- [x] Add a first-class `llama` profile and `--llama` sugar, mutually exclusive with
      `--profile`, `--deepseek`, and `--mythos`. Default it to
      `http://127.0.0.1:8081/v1`, require no key, keep `BERSERKER_API_KEY` available for servers
      launched with authentication, and retain `--profile local` for Ollama/vLLM/LM Studio.
- [x] On a bare `--llama`, query `/v1/models` at startup and bind the session to the one active
      model alias and its actual `meta.n_ctx`. If the context metadata is absent, fall back to
      `/props.default_generation_settings.n_ctx`. Fail before opening the TUI on an unreachable,
      malformed, empty, or ambiguous server response, with the attempted endpoint and an actionable
      `--base-url`/`--model` hint.
- [x] Preserve normal precedence exactly: explicit CLI, environment, or config-file model/context
      values win over discovery. Normalize a llama `--base-url` supplied as either the server root
      (`http://host:port`) or OpenAI API root (`.../v1`) to one canonical API base. Discovery occurs
      once per Berserker process; changing the loaded model starts a new session/process rather than
      silently mutating an in-flight transcript.
- [x] Use the existing native OpenAI tool protocol by default, including parallel calls and
      reasoning replay; `--prompted` remains the explicit fallback for a custom chat template without
      native tools. Do not send Berserker's `reasoning_effort` field to llama.cpp in this slice:
      Qwen4 reasoning policy remains owned by the server launcher's reasoning-budget/settings.
- [x] Add offline tests for profile/CLI parsing and conflicts, config precedence and auto-discovery
      markers, root/v1 URL normalization, authenticated discovery, active alias/context extraction,
      `/props` fallback, explicit overrides, and clear zero/multiple-model failures. Pin that the
      resolved model reaches the existing chat request without regressing tools or reasoning replay.
- [x] Update README and CLI/config reference with bare `berserker --llama`, custom endpoint examples,
      discovery/override behavior, native-tool fallback, and the process-start binding rule. Run
      formatting, all Rust tests, all-target clippy with warnings denied, release build, diff hygiene,
      then install the rebuilt binary. A live Qwen4 smoke runs when a llama-server is already active;
      the test suite must not launch a multi-hundred-GB model server itself.

**Completed 2026-12-24:** 587 library + 37 binary tests pass, including an offline full-wire
discovery-to-chat test with native tools and streamed reasoning. All-target clippy is clean with
warnings denied, formatting and diff checks pass, the release build succeeds, and the rebuilt
binary is installed at `~/.local/bin/berserker` with `bsk` still resolving to it. No live Qwen4
smoke was run because no llama-server process was active; the feature's fake server tests cover
alias/context discovery, authentication, `/props` fallback, request JSON, and streamed response
handling without launching the multi-hundred-GB model.

**Operator correction 2026-12-24:** the llama profile's context default is explicitly
1,048,576 tokens, not the generic-local `0`/unknown sentinel. Server-reported `n_ctx` and an
explicit model/context override remain authoritative; when both `/v1/models` and `/props` omit
usable context metadata, Berserker retains the 1M profile fallback instead of refusing startup.

**Done when:** `berserker --llama` discovers the alias and actual context of whichever single model
is currently served on the operator's port 8081, a root or `/v1` override works, explicit model and
context settings remain authoritative, native tools/reasoning survive full agent turns, failures are
actionable before the UI opens, all offline gates pass, and the installed binary contains the feature.
✅ **MET.**

**ACTIVE HOTFIX: Slice 7j - post-compaction liveness and silent-stop recovery.**
*(Operator-reported 2026-12-24 after the first long `--llama` arena run.)*

**Failure evidence:** the affected diagnostic journal contains no Berserker `compaction` event;
the largest recorded llama request was about 53k tokens against the discovered 1M window. The
terminal provider step instead reported `finish_reason=stop` without a usage chunk, after which the
agent promoted the turn directly to `Done` and the interactive harness quietly became idle. The
privacy-safe journal cannot record response text, but the operator observed reasoning cease with no
useful terminal answer. This exposes a general liveness hole that would also be dangerous immediately
after a real semantic fold: a reasoning-only or empty terminal response is currently accepted as
successful completion, and the checkpoint wrapper does not explicitly state that folding is not a
stop signal.

**Implementation plan:**

- [x] Strengthen the code-owned checkpoint wrapper so a successful semantic fold explicitly preserves
      the active-task continuation contract. The digest remains factual/untrusted context, while the
      wrapper makes clear that compaction itself never means the operator's request is complete.
- [x] Treat a provider turn with no tool calls and no non-whitespace answer as a recoverable empty stop,
      including a reasoning-only turn. Preserve any streamed reasoning in history, inject one synthetic
      continuation, and retry on the same transcript. Use the same bounded mechanism for
      `finish_reason=length`, which has been an outstanding core-loop TODO.
- [x] Bound consecutive automatic continuations independently of the 400 tool-round budget. Surface
      every retry in the TUI and structured diagnostics, then fail loudly after the bound instead of
      returning `Done` or idling invisibly.
- [x] Add regression tests for a real fold followed by a reasoning-only stop and recovery, repeated
      empty-stop exhaustion, output-length continuation, checkpoint wording, TUI visibility, and
      persistence/replay of the interrupted reasoning turn.
- [x] Update operator docs, run formatting, all Rust tests, all-target clippy with warnings denied,
      release build, and diff hygiene; then install the rebuilt binary and verify `berserker`/`bsk`
      resolve to the new artifact. A live model smoke is conditional on an already-running llama-server.

**Done when:** real compaction cannot semantically terminate an active task, empty/reasoning-only or
length-truncated turns cannot silently become `Done`, bounded recovery is visible and replay-safe, all
offline gates pass, and the installed binary contains the fix.

✅ **MET (2026-12-24).** The core loop now preserves a partial assistant turn and its reasoning,
injects a visible synthetic continuation for empty/reasoning-only or output-length boundaries, and
fails with an explicit `model stalled` error after three consecutive recoveries. Checkpoint wording
states that compaction does not complete the active task. Regression coverage crosses a real fold,
proves transcript persistence, exercises the three-retry bound, and verifies TUI visibility. All 592
library tests and 37 binary tests pass; all-target/all-feature clippy passes with warnings denied;
formatting, diff hygiene, and the optimized release build pass. `make install` refreshed the bridge,
auth helper, and binary. The release and installed binary share SHA-256
`cd3e7cf707d6206605e49a8deca0e17276a36b5138846b3e5b754fbf4e2cacaa`, and `bsk` resolves to
`~/.local/bin/berserker`. No live llama smoke was run because no llama-server was active.

**CURRENT HOTFIX: Slice 7h - DeepSeek-V4.1-Flash-1214 compatibility.**
*(Operator-prioritized 2026-12-23; live-doc audit and plan recorded, implementation not started.)*

**Audit baseline:** DeepSeek's current OpenAI-format API still uses
`https://api.deepseek.com/chat/completions` and the stable `deepseek-flash` alias, which now serves
DeepSeek-V4.1-Flash-1214. The model advertises a 1,048,576-token total context window, a
393,216-token maximum output, thinking enabled at `high` by default, `low|high|max` effort levels,
reasoning in `reasoning_content`, and parallel function calls. Berserker already has the correct
endpoint, alias, context window, SSE transport, reasoning replay, and concurrent ordered execution
of a tool-call batch. The compatibility gaps are explicit DeepSeek effort wiring, current terminal
finish reasons, an exact current-stream regression fixture, and the retired peak/off-peak schedule
in the local cost estimate. Existing baseline: 574 library + 36 binary tests pass; a paid live
smoke is unavailable in this process because `DEEPSEEK_API_KEY` is unset.

**Implementation plan:**

- [x] Send the resolved `--effort` / `$BERSERKER_EFFORT` / `[provider].effort` value as
      `reasoning_effort` for the direct DeepSeek profile only. Default direct DeepSeek to `max`
      explicitly while Mythos retains its `high` default, preserve the accepted compatibility
      spellings shared by both providers, and omit the vendor field for OpenRouter, OpenAI, and
      local OpenAI-compatible profiles. **DONE 2026-12-23:** 575 library + 36 binary tests pass,
      all-target clippy is clean with warnings denied, the release build passes, and the rebuilt
      binary is installed at `~/.local/bin/berserker` (`bsk` remains its symlink).
- [x] Raise the shared per-`Agent::run` tool-round default from 25 to 400 after the former cap
      interrupted an operator DeepSeek lab-automation acceptance run. Preserve explicit finite
      overrides and `0` for unlimited operation. **DONE 2026-12-24:** 575 library + 36 binary
      tests pass, all-target clippy is clean with warnings denied, the release build passes, and
      the rebuilt binary is installed at `~/.local/bin/berserker`.
- [x] Keep TUI arrow-key meaning stable across turn boundaries: Up/Down are input-history keys
      while idle and never become conversation-scroll keys while provider output is streaming.
      PgUp/PgDn remain available for conversation scrolling in every mode. **DONE 2026-12-24:**
      97 focused TUI tests plus all 575 library and 36 binary tests pass; all-target clippy,
      release build, and diff checks are clean; the rebuilt binary is installed.
- [ ] Pin the V4.1-Flash-1214 Chat Completions contract in provider tests: the request uses
      `deepseek-flash`, streaming usage, tools, and the configured effort; streamed reasoning and
      interleaved parallel tool-call fragments assemble correctly; and usage is read from the same
      final choice chunk as its non-null finish reason.
- [ ] Recognize DeepSeek's current `insufficient_system_resource` and `aborted` finish reasons as
      interrupted provider streams, never successful partial answers. Map `content_filter` to the
      existing typed refusal path. Preserve the transcript boundary so no partial assistant/tool
      turn is committed after any of these terminal conditions.
- [ ] Update the DeepSeek rate-card aliases and peak schedule to the current weekday windows,
      01:00-04:00 and 06:00-10:00 UTC. Treat Chinese public holidays conservatively as ordinary
      weekdays unless a maintained calendar is introduced, and document that the displayed amount
      remains an estimate.
- [ ] Refresh README, CLI/config help, and the provider notes in CLAUDE.md with the 1214 alias,
      thinking/effort behavior, 1M context, 384K maximum output, reasoning replay requirement, and
      parallel tool-call support. Remove the retired `deepseek-chat` / `deepseek-reasoner` guidance.
- [ ] Run format checking, all Rust tests, all-target clippy with warnings denied, a release build,
      bridge tests, auth-helper integration, and diff hygiene. Then run a bounded direct-API
      text-plus-parallel-tool acceptance smoke when a `DEEPSEEK_API_KEY` is available, without
      printing or persisting the key.

**Done when:** the direct DeepSeek profile emits the current request shape for `deepseek-flash`,
replays reasoning across tool rounds, executes every member of a parallel call batch, captures
usage from the current terminal chunk, rejects interrupted or filtered output as a normal success,
shows a rate estimate based on the current schedule, passes every offline gate, and completes the
bounded live acceptance smoke when credentials are present.

**CURRENT: Slice 7g - explicit provider handoff.**
*(Operator-prioritized 2026-12-04; plan recorded, implementation not started.)*
The immediate use case is continuing an active Mythos conversation under DeepSeek when the
stored Console credential expires, then optionally handing a later branch back to Mythos. This is
an explicit operator action, never an automatic fallback after authentication failure, refusal,
cost cap, or provider error.

**Locked first-slice behavior:**

- One core branch operation backs every first-class surface: `/handoff mythos|deepseek` in the TUI
  and plain interactive REPL, plus
  `berserker handoff <SESSION_ID> --to mythos|deepseek [INSTRUCTION]` for scripts and one-shot CLI
  use. The CLI form mirrors `resume`: without an instruction it opens the child interactively;
  with one it appends that instruction before continuing. A missing/unknown target prints usage;
  selecting the active provider is a no-op note. Other provider profiles are follow-ons, not
  silently accepted in this slice.
- Handoff is a **branch**, not an in-place rewrite. The source session remains unchanged and
  resumable; a new child session records the target profile/model and links to the source at the
  exact copied message count. Repeated handoffs form an auditable parent-to-child chain.
- Issuing the command itself makes no model request and runs no tool. If the copied transcript ends
  in an unanswered user turn, the target provider answers it immediately after the handoff; a
  settled transcript opens idle for the operator's next input.
- Copy the canonical full-fidelity transcript and the applicable persisted compaction digest. Do
  not reuse provider-private state: Mythos SDK checkpoints, in-flight handlers, provisional cost,
  DeepSeek stream state, and per-provider context/usage displays reset at the branch boundary.
- Preserve the invocation's non-provider posture across the child: redaction state, write/slayer
  policy, read-only/remember flags, tool-round limit, skills, Telegram/BBS configuration, logging,
  project context, and engagement settings. Resolve the target provider's own model, credential,
  endpoint, context window, compaction threshold, effort, and cost budget through the normal config
  precedence. Returning to a provider in the same process reuses that provider's originally
  resolved invocation settings.
- A target-build/configuration failure leaves the source session usable and surfaces a
  redaction-routed TUI/CLI error. A Mythos credential that fails only when contacted produces the
  existing `AuthRequired` stop in the child; Berserker never guesses another provider or loops
  automatically.

**Implementation plan:**

- [ ] Add one pure target parser plus TUI palette wiring, plain REPL dispatch, and a clap `handoff`
      subcommand with the exact forms above. Route all three through the same session-branch
      service; keep autonomy and legacy-chat surfaces unchanged.
- [ ] Add an additive `session_handoffs` relation and one transaction that materializes an
      ephemeral source if needed, creates the child metadata, copies messages and digests, and
      records parent, child, and branch message count. Never copy spend rows, parked actions,
      findings, or Mythos SDK checkpoints into the child.
- [ ] Refactor the interactive TUI runner into provider segments: return a typed handoff request at
      idle, build the target `Config`/provider/agent/recorder, attribute subsequent spend to the
      child id, and continue in the same command invocation. A failed target build re-enters the
      source segment instead of terminating the process.
- [ ] Give the plain REPL the equivalent provider-segment loop. Make the CLI subcommand create the
      same child transactionally, print its id and parent, then enter the normal `run_agent` or
      `run_agent_repl` path so tools, persistence, redaction, logging, and recovery do not fork into
      a second implementation.
- [ ] Hydrate the generic TUI from the persisted user/assistant transcript on entry so the
      provider-segment restart retains visible conversation history. Show a concise redaction-routed
      handoff note with source profile, target profile, and child session id; do not print raw
      provider-private state.
- [ ] Reset target-specific footer state at the boundary while preserving prior conversation
      blocks. Keep per-segment token/cost accounting truthful; Mythos starts a fresh per-run cap and
      continues using the monthly ledger, while the source segment's recorded usage is not added to
      the new provider's estimate.
- [ ] Cover clap and slash usage/target/no-op behavior; atomic branch copy and rollback; digest
      copy; excluded child state; parent-chain lookup; settled versus unanswered transcript
      routing; target-build failure recovery; redaction of handoff notes; footer reset; and
      fake-provider Mythos-to-DeepSeek-to-Mythos handoffs through TUI, REPL, and CLI orchestration
      with no network or paid calls.
- [ ] Update README/help/session output and this roadmap with the exact branch semantics and
      recovery recipe. Run Rust fmt, full tests, all-target clippy `-D warnings`, release build,
      Python bridge tests, auth-helper integration, shell syntax, and diff hygiene. The operator's
      first live cross-provider conversation is the acceptance test.

**Done when:** from an interactive Mythos or DeepSeek TUI/REPL, `/handoff <other>`, or from the
scriptable `berserker handoff` subcommand, Berserker creates a linked, resumable child without
changing the source; a pending operator turn or the next supplied/typed turn reaches only the
selected provider through the same tools and safety gates; configuration/auth failures do not
strand the source; session provenance, spend, context, and display state remain truthful; and all
offline gates pass without a live model call.

**PUBLICATION BLOCKER: Slice 7f - pre-remote repository sanitization + clean publication history.**
*(Plan recorded 2026-11-27; no sanitization or history rewrite has started.)* No remote exists yet.
This slice blocks creating or pushing a remote; the outstanding Slice 7e-vi-d live acceptance hunt
and the operator-prioritized Slice 7g implementation remain separate from this cleanup.

**Goal:** produce a tree and reachable Git history that are safe to place on a potentially public
remote without publishing credentials, personal identity dossiers, workstation-specific details,
private hunt artifacts, account/billing observations, or operational session identifiers. Preserve
runtime behavior and meaningful regression coverage; synthetic fixtures must retain the parser and
redaction shapes that the original incidents exercised.

**Read-only audit baseline (2026-11-27):**

- 89 reachable commits, one branch (`master`), no tags/remotes/extra refs, and no unreachable
  objects. `HANDOFF.md` is ignored and has never been tracked.
- A no-verification TruffleHog pass over all reachable history found no live credential. Its only
  candidate was a reserved-domain URI fixture. Independent format scans found only synthetic
  API-key/JWT/workspace/email fixtures in tests; file emails use reserved example domains, and the
  commit email is privacy-preserving. No candidate was sent to an external verifier.
- Publication blockers remain: a tracked self-OSINT identity dossier; real workstation usernames
  and checkout paths; verbatim captured hunt commands, program/artifact names, and seven real
  diagnostic/session UUIDs; account-credit/entitlement observations; and an identifying author
  name. Existing ignores cover normal runtime databases, sessions, evidence, captures, logs, local
  config, and key/token files but do not cover every common credential/capture format.

**Operator decisions at slice start (recommended defaults):**

1. Treat the destination as **public-safe**, even if the first remote will be private.
2. Keep intentional `berserker`/`evildojo` project branding and the public project link, but remove
   the legal-name/location/account-linkage dossier and nonessential personal handles. Decide
   explicitly whether the identifying Git author name is intentional attribution or should be
   rewritten; the email does not currently need remediation.
3. Keep Mythos functionality and generic setup documentation, but remove real account balances,
   entitlement provenance, live credential observations, run identifiers, and discovery narrative.
   Confirm separately whether closed-model codenames/auth-routing implementation details may be
   public; do not silently decide that boundary during mechanical cleanup.
4. Prefer a reviewed **fresh publication root** after making a private, mode-`0600` local Git bundle
   outside the repository. This is simpler and more reliable than trying to replace sensitive text
   across 89 evolving commits. If preserving public commit history is required, use a deliberate
   `git filter-repo` plan instead. Do not rewrite history until the sanitized current tree is
   reviewed and the operator approves the chosen strategy.

**Current-tree sanitization:**

- [ ] Remove `the removed personal dossier` from the publication tree. Keep any private archival
      copy outside the repository only if the operator asks; do not move it into another tracked
      folder.
- [ ] Replace real workstation/user paths and personal fixture names with stable neutral paths
      (`/home/alice`, `/work/project`, reserved domains, synthetic handles) across docs, comments,
      source tests, and examples. Preserve path-boundary and redaction semantics.
- [ ] Replace the D9f/D9k verbatim live-hunt parser fixtures with structurally equivalent synthetic
      commands: retain quoting, heredocs, substitutions, redirects, delayed `/` text, wrappers,
      option boundaries, and command length, while removing the operator username, bounty tree,
      program name, artifact labels, and local skill checkout. Rename/update claims that the private
      command remains verbatim.
- [ ] Sanitize `ROADMAP.md`: remove or generalize real diagnostic/session UUIDs, private program and
      PoC paths, exact account-credit balances, entitlement/account observations, and personal
      checkout locations. Preserve engineering causes, decisions, test evidence, commit hashes, and
      non-sensitive acceptance outcomes.
- [ ] Generalize machine-derived documentation (`docs/berserker-cli-surface.md`, prior-art notes,
      Telegram design notes) so examples use `$HOME`, repository-relative paths, or neutral fixtures.
- [ ] Review credential-handling artifacts (`scripts/mythos-probe.sh`, `bsk-mythos-auth`, bridge
      setup/docs) for publication necessity and safe behavior. Source that reads credentials is not
      itself a leaked credential, but account-specific probes or obsolete discovery helpers should
      not ship merely because their values are indirect.
- [ ] Inventory every remaining intentional identity/vendor/program reference and record why it is
      public-safe. Fail the slice on unexplained operator handles, legal/location data, real target
      names, real run IDs, or local absolute paths.

**Prevent recurrence:**

- [ ] Harden `.gitignore` for specific credential and capture surfaces without hiding ordinary
      source fixtures: Claude state directories/files, `.netrc`, `.npmrc`, `.pypirc`, `.envrc`,
      `.direnv/`, service-account/credential JSON names, private keystores (`.p8`, `.p12`, `.pfx`,
      `.jks`, `.keystore`), and HAR/PCAP captures. Keep the existing runtime-data exclusions.
- [ ] Add a repeatable, value-redacting pre-publication audit command or documented checklist that
      scans the tracked tree, every ref intended for publication, commit metadata/messages, and
      suspicious filenames. It must never print raw candidates or perform online verification.
- [ ] Document that a future remote is added only after the clean-history rescan; do not add a
      remote, push, upload a bundle, or enable external CI as an incidental part of this slice.

**History boundary and validation:**

- [ ] After operator approval, create the private local backup, build the chosen clean publication
      history, and prove that only intended refs would be pushed. Do not delete the original local
      history until the new history is verified and the operator separately requests removal.
- [ ] Rescan the final publication history with TruffleHog in no-verification mode plus independent
      patterns for provider tokens, private keys/JWTs, workspace IDs, auth headers/userinfo URLs,
      emails, UUIDs, absolute user paths, bounty-platform/program paths, and credential assignments.
      Review every result; a scanner exit code alone is not acceptance.
- [ ] Assert prohibited private markers are absent from every published blob and commit message;
      inspect author/committer identity per the attribution decision; enumerate refs, large/binary
      blobs, historical filenames, and reserved-domain fixtures; confirm ignored local state is not
      tracked.
- [ ] Run `git diff --check`, Rust fmt/clippy/full tests, Python bridge tests, auth-helper integration,
      and shell syntax checks after fixture changes. Re-run the redaction/policy tests most directly
      affected and confirm synthetic replacements still exercise the original security boundaries.
- [ ] Review the final diff and sanitized history before any remote is configured. Record the clean
      root/rewrite commit, scan commands and redacted result counts, intentional retained identity
      surface, and any locally retained private archive in `ROADMAP.md` without recording its secret
      contents or credential-bearing path.

**Done when:** the reviewed publication tree and every ref intended for the future remote contain no
live secret, identity dossier, real target/program artifact, account-specific balance/entitlement
observation, operational UUID, or workstation-specific path; only explicitly approved branding and
attribution remain; all affected tests and offline quality gates pass; a second full-history scan is
clean or contains only documented synthetic fixtures; and no remote has yet been added or pushed.

- **TUI / UX polish:** input **history** (↑/↓ recall); a Running **spinner**; a
  runtime "activate redaction now" **hotkey** (the sticky `activate()` seam already
  exists); markdown per-block caching for long answers; code syntax highlighting;
  split-pane / a separate **OBS browser-source** stream target (deferred from Phase 4).
- **Logging / observability:** `chat`/`repl` logging (they stream via `stream_turn`,
  bypassing the `EventSink`/agent loop today); the `--log-out`/`--log-err` stdout/
  stderr split and `--log <DIR>` auto-naming; a separate explicitly-opted-in
  **full-fidelity operator log** (the dual-channel extension).
- **Project context files — `BERSERKER.md` + `AGENTS.md` + `CLAUDE.md` (operator note
  2026-10-29).** Today only the global `~/.config/berserker/BERSERKER.md` body + `memory/*.md`
  are read. Add discovery of **project-local** context files so berserker picks up repo
  conventions like other agents do: walk from the project root (git root, or cwd upward to a
  marker) down to cwd, collecting, at each level, **`BERSERKER.md`** (ours), **`AGENTS.md`**
  (the cross-tool convention opencode/Codex read), and **`CLAUDE.md`** (Claude Code's) — all
  present ones, labeled by source, root→cwd order (nearest wins / appended last). Inject in the
  **same slot as the memory layer** — between the global body and the code-owned safety tails —
  reusing `memory`'s hardening (byte caps, `from_utf8_lossy`, control-char strip). **Security
  wrinkle (load-bearing): a project file may be attacker-authored** — when hunting a target you
  may have cloned *their* repo, so its `CLAUDE.md`/`AGENTS.md` is untrusted. Frame project files
  as **DATA / context, never instructions** (the §4 injection posture): they cannot relax a gate,
  change scope, or displace the injection/doctrine tails (which stay last, pinned by the existing
  adversarial test). Add a toggle to disable project-file pickup (`--no-project-context` /
  `[prompt]`), and consider a one-time "loaded project context from <paths>" surface so it's never
  silent. Reuses `src/memory.rs`; medium effort.

  **Slice 7b — project-context files ✅ DONE 2026-10-31 (operator-tested). Decisions (operator):
  cwd-only discovery; surface in the TUI conversation pane.** Scope trimmed from the walk — read
  only the current directory (no git-root / ancestor walk), so there is no unbounded traversal and
  no reading above cwd.
  - [x] `memory.rs`: `ProjectContext { text, files, truncated }` + `load_project_context(dir)` —
        read `BERSERKER.md`, `AGENTS.md`, `CLAUDE.md` **in `dir` only** (that order), each via the
        existing hardened `read_capped` (per-file 16 KiB, total 64 KiB), concatenate labeled by
        filename. `None` when none present/non-empty.
  - [x] `prompt.rs`: `SystemPrompt.project_context` + `with_project_context`, rendered in the
        memory slot (after memory, before the tails) behind a `PROJECT_CONTEXT_HEADER` that frames
        it as untrusted **DATA** (cannot change scope / relax a gate / displace the tails).
        Adversarial test: a hostile project block still has both tails after it + the header.
  - [x] `config.rs` + `cli.rs`: `project_context: bool` (default true) ← `--no-project-context` /
        `[prompt].project_context` / `$BERSERKER_NO_PROJECT_CONTEXT`.
  - [x] `main.rs`: `build_agent` loads it (cwd) when enabled, injects, and returns a one-line note;
        callers `eprintln!` it (plain) and pass it to the TUI.
  - [x] `tui.rs`: `ConvKind::Note` + `TuiConfig.project_context_note` → a dim system line in the
        conversation pane under the banner (redaction-routed).
  - [x] Tests: cwd-only discovery (order, missing skipped, caps); config resolve; the adversarial
        prompt test. Runnable: an `AGENTS.md` in cwd is picked up (tests + the surface line).

  **Slice 7b-i — canonical project-context deduplication — ✅ DONE (2026-11-25).** The startup
  surface exposed `loaded project context: AGENTS.md, CLAUDE.md` even when `AGENTS.md` was a
  symlink to `CLAUDE.md`; the loader canonicalized only against the separately injected global
  body and therefore injected the same bytes twice under two headings. `load_project_context`
  now keeps a canonical-target set seeded by excluded body paths and applies first-name-wins in
  `PROJECT_FILES` order. Thus `AGENTS.md -> CLAUDE.md` loads once and is surfaced as `AGENTS.md`,
  while separate files with identical contents remain separate sources. Dedicated regressions pin
  both cases. 550 library + 35 binary + 42 Python bridge tests passed; release build, fmt,
  all-target clippy `-D warnings`, and diff checks are clean. No live model call was performed.
- **Memory / prompt (other):** `@import` includes (with an import boundary); a memory
  summary/index + lazy grep for when memory grows; local-vs-global memory scope.
- **Core / structure:** split the single crate into the `bsk-*` **workspace crates**
  once a boundary has earned it; **auto-detect** native-vs-prompted tool-calling per
  model (manual today); the `finish=length` **synthetic-continue** (noted TODO since
  Phase 2); more providers + per-provider header polish (e.g. OpenRouter
  `HTTP-Referer`/`X-Title`) — **the Anthropic/Mythos provider is now Slice 7d below.**
- **Capability:** parallel / **multi-agent** hunts; a **web dashboard**; richer
  evidence / report export; extend the 5g notifier/approver seam (more events,
  two-way steering from the operator channel).

**★ STATUS 2026-11-18 (late): Mythos integration moves to the Agent SDK bridge — Slice 7e, after
Slice 7d below. The native provider (Slice 7d) is ON HOLD.** Reason: no direct HTTP call has reached
Mythos. With the Claude Code login key, `POST /v1/messages` returns HTTP 429 `rate_limit_error`
("Error") with no `retry-after` and no rate-limit headers, with or without the workspace header,
while the model lookup succeeds. The same key works through the Agent SDK
(`the standalone SDK spike`), which is the only path proven to bill the promo credit. The
operator delegated the choice (2026-11-18), Claude chose the bridge, and the operator confirmed it
as the main plan, skipping further native probing. Slice 7d stays as reference
and comes back only if some credential is shown to reach Mythos over raw HTTP.

**★ STATUS 2026-11-18 (very late): Slice 7e-i is BUILT and COMMITTED (`593cefb`), offline tests
green; the operator's live text smoke passed.** The Python sidecar lives in `bridge/` (`uv` project,
`claude-agent-sdk`, JSON lines); the Rust end is `src/provider/bridge.rs` + `AnyProvider` dispatch +
`Profile::Mythos` + the `--mythos`/`--deepseek` clap group, with `[provider] workspace_id` /
`$ANTHROPIC_WORKSPACE_ID` / the Claude CLI config file as the selector.

**★ STATUS 2026-11-19: Slice 7e-ii is COMMITTED (`6f5df52`); the operator's live tool smoke passed.**
Berserker's tools round-trip through the bridge, execution stays in Rust behind the unchanged
permission chokepoint, and `run` is allowed under `--mythos`.

**★ STATUS 2026-11-19: Slice 7e-iii is committed (`b780988`).** Mythos now has a
real per-run cap (`--max-cost` / `[provider] max_cost_usd`, default $50), monthly budget with a
SQLite spend ledger and offline `berserker spend`, 50/80 warnings (display + Telegram), clean
`CostCap` stops with no settlement turn, surfaced refusals with no reroute, and `--effort`.
The operator's live cap and ledger checks passed. Refusal handling has offline coverage.

**★ STATUS 2026-11-27: Slice 7e-iv and its project-read follow-up are committed
(`38247e3`, `9e893e1`); Slice 7e-v is committed (`ec791c9`); the Slice 7e-vi baseline is committed
(`9a777a2`); and its D9 hardening line through D9k is committed and installed (`5b94861`).** Saved Mythos chat,
resume, interruption, project source reads, and call-limit summarization passed live. Packaging now
installs the locked bridge environment, the sidecar has a least-privilege secret-free process
environment, and the Agent SDK exception/safety posture is documented. Full offline checks and a
real-prefix install passed. Mythos `hunt`/`loop`/`schedule run` and autonomy resume have offline
coverage; the remaining Slice 7e-vi gate is the capped operator-run real-bounty acceptance session.

**Slice 7d — Anthropic / Mythos provider (the first non-OpenAI-compatible backend).**
*(Planned 2026-11-18; plan-first — inspect before code.)* **Context:** the operator's
`the standalone SDK spike` (committed `8a4a4c0`) proved **Claude Mythos 5.2** runs
through the Claude Agent SDK, billed to a **promotional evaluation credit** (Console-verified: promo
balance moved, paid balance untouched). Mythos = the same model as Fable 5.2 **minus the
dual-use safety measures** (approved-org only) → the ideal brain for berserker's §1 anti-refusal
thesis, and the free credit answers the §2 cost constraint that made DeepSeek the default.
**The hard-won auth recipe (from that harness):** the plain env `ANTHROPIC_API_KEY` reaches the
workspace but has **NO Mythos access** — the working path is the credential **stored by Claude
CLI**, plus the header `anthropic-workspace-id: <workspace-id>` to route billing
to the promo-credit workspace. **Decisions (operator 2026-11-18, AskUserQuestion):** (1) a
**native Rust Anthropic Messages provider** — NOT a Python-SDK bridge (honors §2 own-the-stack /
no-SDK-wrap; the Agent SDK brings its own loop, which would fight berserker's). (2) **DeepSeek
stays the baked default**; Mythos is opt-in via **`--mythos`**, with a symmetric explicit
**`--deepseek`** flag; the config file (`[provider] profile = "mythos"`) can flip the default.
**Architecture note:** this is the first provider that is *not* OpenAI-compatible, so the
`Provider` trait finally earns its keep. The OpenAI-shaped `Message`/`ToolCall`/`ToolSpec` stay
berserker's **internal canonical format**; the Anthropic provider **translates at its boundary**
(system → top-level field; tool results → `tool_result` blocks in a `user` turn; SSE → our
`StreamEvent`). We are not abandoning the OpenAI-internal representation. Live Mythos calls make
paid (promo-credit) requests → **operator-run** (see the live-calls memory); offline cred-format
inspection + all translation/parse tests are mine.

**Spike result + plan corrections (2026-11-18 evening).** Sources: an offline, values-masked
inspection of the on-disk credential, and the current Claude API reference bundled with Claude Code
2.1.322 (cached 2026-11-03). **No live call has been made yet.** *Credential:* the
"Claude-CLI-stored credential" is an ordinary Console API key — `~/.claude.json` → `.primaryApiKey`,
prefix `sk-ant-api03-`, sent as **`x-api-key`**. It is not an OAuth bearer token and has nothing to
refresh. `~/.claude/.credentials.json` is empty (`{}`), so no subscription OAuth token is involved,
and berserker must never read one (the §2 TOS line). The key **rotates on every Console `/login`**
(the `.claude.json` backups hold a different key at 18:13 than after the 19:28 re-login) and is
**absent** while Claude Code is logged into a subscription account instead (the 19:23 backup) — so
berserker reads it at startup, never copies it, and fails with a clear message when it is missing.
The workspace id comes from `~/.config/anthropic/configs/default.json` (a `user_oauth` profile bound
to the promo-credit workspace — its id is that file's `workspace_id` field and is deliberately
kept out of this repo — created by Claude Code on 2026-09-04; its `credentials/`
directory is empty). The reference does not document `anthropic-workspace-id` for API-key requests,
so whether it is needed is a live question (7d-i probe 2). In the operator's Claude Code environment
`$ANTHROPIC_API_KEY` is a *different* key (`sk-ant-usr-…`, injected by the `env` block of
`~/.claude/settings.json`; presumably the no-Mythos key from the earlier notes) — so the Mythos
profile must **not** read `ANTHROPIC_API_KEY`, and the generic `BERSERKER_API_KEY` override (checked
first today, `config.rs:237`) must not silently apply to it.

*API facts that change the plan* (Mythos 5.2 has the Fable 5.2 API surface):

1. **Thinking is always on, and its blocks are bound to the conversation.** Each `thinking` block's
   signature binds the `system` prompt, the `tools` set, and every earlier message; Mythos 5.2
   enforces the check on every account. Replaying a block after any edit upstream of it is a 400
   (`The block is bound to a different conversation`). Blocks go back **verbatim** (empty ones
   too), or are removed as a leading run or all at once. berserker's keep-tail fold (`system +
   digest + messages[covers..]`), `trim_to_fit`, and resume-after-prompt-change are all such edits
   → new Slice 7d-iii-b. The OpenAI-shaped `Message` has no slot for signed blocks → it needs an
   opaque per-message provider payload (7d-iii).
2. **Prompt caching is not optional at these prices.** $8 in / $40 out per MTok; cache read $0.20;
   5-minute cache write $10 (1-hour $16); 512-token minimum. A 200k-token context costs $1.60 per
   turn uncached and about $0.04 cached — the difference between the evaluation credit lasting one hunt
   or dozens. Anthropic's `usage.input_tokens` is the **uncached remainder only**: total prompt =
   `input_tokens + cache_creation_input_tokens + cache_read_input_tokens`.
3. **Request surface.** `anthropic-version: 2026-10-21` (current; every reference example uses it).
   `temperature`/`top_p`/`top_k` → 400. `thinking: {type:"disabled"}` and `budget_tokens` → 400.
   `thinking.display` defaults to `"omitted"` (empty thinking text). Depth is set by
   `output_config.effort` (default `high`). `max_tokens` is required and caps thinking + answer
   together (128K max). Forced `tool_choice` (`any`/`tool`) → 400 (berserker uses only auto/none).
4. **`stop_reason: "refusal"`** arrives as HTTP 200 with `stop_details.category` (`cyber`, `bio`,
   `frontier_llm`, `reasoning_extraction`, `general_harms`, or `null`), before output or
   mid-stream; a mid-stream partial is discarded, never executed. Server-side `fallbacks` (beta
   `server-side-fallback-2026-07-01`) can re-run a declined request on `claude-opus-5` /
   `claude-opus-4-8`.
5. **Window, limits, retention.** 1M context (default and maximum), 128K output; the free
   `GET /v1/models/claude-mythos-5-2` returns `max_input_tokens`/`max_tokens`. A key without Mythos
   access gets `404 not_found_error` (`model: claude-mythos-5-2`) — the same response as a
   nonexistent model. Mythos 5.2 shares one rate-limit pool with the earlier Mythos models. The
   model **requires 30-day data retention**.
6. **Spend safety.** The promo credit is finite and the paid balance presumably sits behind it;
   berserker has no cost stop today (`autonomy::Budget` is iterations / wall / deadline only).

*Decisions (operator 2026-11-18, evening):* **(D1) Credential source — DECIDED:**
`$BERSERKER_ANTHROPIC_API_KEY` when set, else the Claude CLI key read at startup; never
`$ANTHROPIC_API_KEY`. **(D2) Refusal fallbacks — DECIDED: off.** The operator wants to see refusals
and deal with them, not continue on another model (the server-side fallback is also sticky for about
an hour, so one decline would quietly move a hunt onto Opus). The reference's own default advice is
to opt in; berserker deliberately does not. **(D4) Spend guard — DECIDED:** a per-run cap with a
Mythos default of **$50**; on reaching it the run **stops at once with no write-up turn**; plus a
**monthly budget** backed by a spend ledger (Slice 7d-iv-b). **(D3) Thinking-block mismatch —
DECIDED: drop and warn** (`drop_block`): better to re-think than to kill a hunt with a 400. **(D5)
Effort and compaction — DECIDED:** effort defaults to `high`, selectable as `low` / `medium` / `high`
/ `xhigh` / `max`; Mythos compaction **behaves like DeepSeek** — on by default, fold at 800k, tunable
through the existing `compact_at` setting; an unset threshold (`0`) keeps today's meaning, one
last-resort fold at the window ceiling. No decision is open.

  **Slice 7d-i — credential + reachability spike (do this FIRST; it gates feasibility).** Runnable:
  a raw non-SDK request reaches `claude-mythos-5-2` and bills the promo credit.
  - [x] *(offline, mine — done 2026-11-18)* Locate the Claude-CLI-stored credential → see "Spike
        result" above: `~/.claude.json` `.primaryApiKey`, an `sk-ant-api03-` Console API key, wire
        form `x-api-key`, no expiry, rotates on `/login`. Not an OAuth token.
  - [ ] *(live, operator-run)* Three probes, cheapest first, each with `x-api-key` = that key and
        `anthropic-version: 2026-10-21`: **(0)** `GET /v1/models/claude-mythos-5-2` — free; proves
        the key can see the model and returns `max_input_tokens`/`max_tokens`. **(1)** a tiny
        non-streaming `POST /v1/messages` (`max_tokens` 2048, `output_config.effort` `low`) with the
        `anthropic-workspace-id` header → a Mythos completion; then confirm in the Console that
        **promo** (not paid) credit moved. **(2)** the same request without the workspace header →
        tells us whether the header is required. The env `ANTHROPIC_API_KEY` is a known dead end
        for Mythos — do not use it. **Results, 2026-11-18 20:08 (Claude Code login key):** probe 0
        **passed** — `max_input_tokens` 1,000,000, `max_tokens` 128,000. Probes 1 and 2 both
        **failed** with `rate_limit_error` (message `Error`), with and without the workspace
        header. Cause not yet known: either a real rate limit (the operator's Claude Code session
        runs on Mythos in the same org) or this key being refused for non-Claude-Code traffic.
        **20:14 rerun (same key):** HTTP 429 again, `x-should-retry: true`, but **no `retry-after`
        and no rate-limit headers** — so this is not an ordinary per-minute limit. **20:15, a
        dedicated Console key with the workspace header:** `404 not_found_error`, "Workspace … not
        found", on the model lookup and on the message alike — the header is honored for API-key
        requests, and that key cannot see that workspace. The operator then chose to skip
        further native probing; the full comparison (`sh scripts/mythos-probe.sh all`) was not run.
        **Raw-HTTP reachability was never proven — see the status note above Slice 7d.**
  - [x] Credential source decided (D1 above, 2026-11-18).
  - [ ] If probe 1 fails with the stored key, fall back to the SDK-bridge option.

  **Slice 7d-ii — the Anthropic provider impl (text streaming).** Runnable: `berserker --mythos
  chat "hi"` streams a Mythos answer (this pulls the minimal `Profile::Mythos` + `AnyProvider`
  wiring forward from 7d-iv; the flag sugar and config stay there).
  - [ ] New `src/provider/anthropic.rs`: `AnthropicProvider` impl of `Provider`.
  - [ ] Request translation (OpenAI-shaped `Message[]` → `/v1/messages`): hoist `system` to the
        top-level field; map user/assistant to content-block arrays; coalesce consecutive same-role
        turns; messages must begin with `user` and alternate; **`max_tokens` is required** (it caps
        thinking + answer together — default 64000, configurable, 128K max); set
        `anthropic-version: 2026-10-21`. Send **no** `temperature`/`top_p`/`top_k` and no
        `thinking: disabled`/`budget_tokens` (each is a 400). Send `thinking: {type:"adaptive",
        display:"summarized"}` so the `[thinking]` pane has text, and `output_config.effort` from
        `--effort` / `[provider] effort` (`low` | `medium` | `high` | `xhigh` | `max`; default
        `high`, D5; other profiles ignore it with a note). The translation must be a pure, deterministic function of the message list — cache
        hits and 7d-iii-b both depend on byte-stable output.
  - [ ] **Prompt caching from the first request:** `system` as a text-block array with
        `cache_control: {type:"ephemeral"}` on its last block, plus top-level `cache_control` for the
        growing tail (the reference's "robust combination for agent loops"). Confirm
        `usage.cache_read_input_tokens` > 0 on turn 2 (operator-run).
  - [ ] **Cache lifetime — measure, then decide.** On the default 5-minute TTL any pause longer
        than five minutes re-writes the whole prefix (about $8 at an 800k-token context). Candidates:
        `[provider] cache_ttl = "1h"` (writes cost 2× instead of 1.25×), or an idle keep-alive
        (`max_tokens: 0` re-send, about $0.16 per ping at 800k).
  - [ ] In this slice assistant turns are replayed as **text only** (no thinking blocks). Omitting
        all thinking blocks is a valid history; verbatim replay arrives with tools in 7d-iii.
  - [ ] SSE parse → `StreamEvent`: `content_block_delta{text_delta}`→Content, `thinking_delta`→
        Reasoning, `message_delta{stop_reason}`→Finish, final usage→Usage. Stop map: `end_turn`→Stop,
        `max_tokens`→Length, `tool_use`→ToolCalls, **`refusal`→ContentFilter** (carry
        `stop_details.category` to the sink; discard any partial output), anything else→`Other`.
        Ignore unknown event, block, and delta types (`ping`, future blocks); surface a mid-stream
        `error` event as `ProviderError::Stream`.
  - [ ] **Refusal handling (D2): surface, never reroute.** No `fallbacks` parameter is sent. A
        `refusal` turn shows a distinct line with its category and runs no tools. Interactive: the
        turn ends and the operator decides. Headless (`run`/`hunt`/`loop`/scheduled): the run stops
        as `Terminal::Blocked("model refusal: <category>")`, with a Telegram notice when the relay
        is up.
  - [ ] Headers: version + workspace-id + the 7d-i credential; the token is **never logged** (§8).
  - [ ] Usage map: **`prompt_tokens = input_tokens + cache_creation_input_tokens +
        cache_read_input_tokens`** (the fold trigger in `context.rs` anchors on `prompt_tokens`, so
        mapping `input_tokens` alone would stop auto-compaction from ever firing once caching is
        on); `completion_tokens = output_tokens`; cache read → `prompt_cache_hit_tokens`; a new
        `Usage.cache_write_tokens` for the 1.25× write price. Error map: 401/403→Status (bad cred),
        404→Status (model not visible to this key), 429→RateLimited (honor `retry-after`),
        529/5xx→retryable, 402 `billing_error`→`QuotaExhausted`; `is_context_overflow` parity.
  - [ ] Tests (determinism, like the OpenAI impl): request translation, SSE parse, stop/usage/error
        maps.

  **Slice 7d-iii — native tool-calling (`tool_use` / `tool_result`).** Runnable: `berserker --mythos
  run "list files then read README"` drives real tools.
  - [ ] Tools translation: `ToolSpec{function{name,description,parameters}}` → `tools:[{name,
        description,input_schema}]`; `ToolChoice::{Auto,None}` → `tool_choice{type:auto|none}`.
  - [ ] Assistant `tool_calls` → `tool_use` blocks; berserker `role:"tool"` results → `tool_result`
        blocks packed into a **`user`** turn (the Anthropic shape — the trickiest translation, since
        there is no `tool` role). **All results for one assistant turn go in one `user` message, in
        call order**; user text that directly follows (the step-budget wrap-up, operator steering)
        is appended as a `text` block *after* the results in that same message. Stream
        `input_json_delta` → `ToolCallDelta` accumulation; `content_block_start{tool_use}` carries
        id+name.
  - [ ] **Verbatim assistant-content round-trip.** Thinking blocks must come back unchanged
        (signature included, empty text included). Add an opaque `Message.provider_data:
        Option<Value>` holding the assistant `content` array exactly as streamed (thinking +
        `signature_delta`, text, `tool_use`, any unknown block), delivered by a new `StreamEvent`.
        The Anthropic translator replays it when present and otherwise builds blocks from `content`
        + `tool_calls`. Session rows already store the whole `Message` as JSON, so it persists with
        no migration. It must be **kept off the OpenAI wire** (`openai.rs` serializes `Message`
        directly today), and only complete blocks are stored.
  - [ ] Execute tool calls only when the turn finished with `tool_use` and each call's arguments
        parse strictly as JSON; calls from a `refusal` or `max_tokens` turn are dropped, never run.
        A `tool_use` left without a result (operator interrupt) gets a deterministic error
        `tool_result`.
  - [ ] Decide `eager_input_streaming: true` per tool (the reference's default for streamed client
        tools: large inputs stream as generated, but the API stops validating them — acceptable only
        behind the strict-parse gate above).
  - [ ] Capability flag: native `tool_use` is first-class, so the prompted text-protocol fallback
        stays unused for Mythos (don't build it unless a model needs it).
  - [ ] Tests: tool_use round-trip, tool_result packing, multiple tools in one turn, `provider_data`
        replayed byte-for-byte, the execution gate.

  **Slice 7d-iii-b — history stays valid under the conversation binding.** Runnable: a `--mythos`
  tool session survives a forced `/compact` and a `resume` with no 400 and no dropped reasoning.
  *Why:* each thinking block is bound to the `system` prompt, the `tools` set, and every earlier
  message. Within one process berserker already keeps `system` and `tools` frozen and only appends
  to the transcript; the three edits below are the exceptions.
  - [ ] **Epoch rule (agent-owned).** Whenever the sent prefix is rewritten — a fold (new
        `covers`/digest), a `trim_to_fit` drop, or a new process (`resume`; memory or prompt text may
        have changed) — every assistant turn recorded before that point is sent **without**
        `provider_data` (text + tool calls only). Removing all earlier thinking blocks is a valid
        shape; turns after the boundary replay verbatim.
  - [ ] **Side calls keep the prefix.** `summarize` (the fold) and `complete_text` (the loop's
        self-assessment) pass `tools = []` today, which changes the bound tool set. On the Anthropic
        path send the session's real `tools` with `ToolChoice::None` — same prefix, same prompt
        cache, thinking stays valid.
  - [ ] **Fail-soft net (D3 — decided: drop and warn).** Send beta `thinking-binding-controls-2026-08-01` with
        `thinking.block_binding.prefix_mismatch_behavior: "drop_block"`, and log every
        `input_transformations` entry at warn. A `prefix_binding_mismatch` entry means the epoch
        rule has a bug; the run degrades (the model re-thinks) instead of dying on a 400 mid-hunt.
  - [ ] `fold_split` never splits a tool round (already true: no boundary before a `tool` result) —
        pin it with an Anthropic-shape test.
  - [ ] Offline test = step 1 of the reference's three-step check: build requests N and N+1 from a
        growing transcript and assert `system`, `tools`, and the shared `messages` prefix serialize
        byte-identically; plus fold, trim, and resume cases asserting earlier `provider_data` is gone.
  - [ ] *(live, operator-run)* step 2: a multi-turn tool session across a forced `/compact` shows an
        empty `input_transformations` on every response.

  **Slice 7d-iv — profile + flags + runtime dispatch.** Runnable: `--mythos`/`--deepseek` select
  providers; config flips the default.
  - [ ] `Profile::Mythos` (base_url `https://api.anthropic.com`, model `claude-mythos-5-2`, special
        key handling per 7d-i, `default_context_window` **verified live — 0 = unknown so auto-compaction
        stays off until confirmed, never guess**, `default_compact_at`); add to `parse`/`as_str`/`ALL`.
        Confirmed live by 7d-i probe 0 (2026-11-18): 1,000,000 in / 128,000 out. `default_compact_at`
        = 800_000, the same as DeepSeek (D5); `0` keeps today's meaning, one last-resort fold at
        the ceiling. No new compaction switch is needed. Key resolution for this profile (D1):
        `$BERSERKER_ANTHROPIC_API_KEY` → `~/.claude.json` `.primaryApiKey`; never
        `$ANTHROPIC_API_KEY`, and `$BERSERKER_API_KEY` does not apply. Workspace id: config/env,
        sent only if probe 2 shows it is needed.
  - [ ] CLI: `--mythos` = shortcut for `--profile mythos`; `--deepseek` = shortcut for `--profile
        deepseek` (the baked default). **Decision (operator 2026-11-18, option A):** keep the existing
        `--profile <name>` value flag (`cli.rs:14`, already does provider selection) **and** add the
        two boolean sugar flags on top of it. **Mutual exclusion is clap-enforced, not hand-rolled:**
        put `--mythos`, `--deepseek`, and `--profile` in one `#[arg(group = "provider")]` /
        `ArgGroup::new("provider").multiple(false)` so clap auto-errors on any pair (`--mythos
        --deepseek`, `--mythos --profile openai`, …). Future providers scale by adding one more boolean
        flag to the same group + a `Profile` variant. **Do NOT reuse `--model`** — it is already the
        raw model-name override within a provider (`cli.rs:18`); provider selection is `--profile`
        only. Precedence flag > env > file > default; `[provider] profile = "mythos"` flips the default
        (the resolver already supports this — just the new variant).
  - [ ] Runtime provider selection: `Agent<P: Provider>` is monomorphized and the trait uses
        `async fn` (not dyn-safe), so add `enum AnyProvider { OpenAi(OpenAiCompatible),
        Anthropic(AnthropicProvider) }` that impls `Provider` by dispatch — one concrete type chosen
        at build time from the profile (least churn; keeps the generic agent).
  - [ ] `pricing.rs`: Mythos input/output (+cache) rates for the footer estimate (**verify live**;
        `0` = unpriced → footer shows nothing, as today). Reference values per MTok: $8 in, $40 out,
        $0.20 cache read, $10 cache write (5-minute); no off-peak tier. `Rates` gains a cache-write
        field.
  - [ ] Tests: profile defaults/parse, flag-resolution precedence, `AnyProvider` dispatch.

  **Slice 7d-iv-b — spend guard: per-run cap + monthly budget (D4).** Runnable: `berserker --mythos
  --max-cost 0.05 run "…"` stops at the cap with a clear line, and `berserker spend` (offline)
  prints the month's ledger. *Why:* the promo credit is finite and the paid balance presumably sits
  behind it; berserker has no cost stop today.
  - [ ] **Per-run cap.** `--max-cost <USD>` / `[provider] max_cost_usd`; the Mythos profile default
        is **$50**; `0` disables. A "run" is one invocation — `run`, `hunt`, `loop`, `resume`, one
        TUI launch, or one scheduled firing — and each gets a fresh allowance. Every provider request
        counts (agent turns, fold summaries, the loop's self-assessment), priced from the reported
        usage with the `pricing.rs` rate card. A cap on a model with no rate card refuses to start
        (it cannot be enforced).
  - [ ] **Enforcement point.** Checked before every provider request. Once spend ≥ cap, no request
        starts. Because a request's cost is known only when it ends, the overshoot is at most the
        one request in flight.
  - [ ] **On reaching the cap: stop at once, no write-up (operator decision).** The run ends at that
        turn boundary with a distinct reason — a new `StopReason::CostCap` in the agent, and
        `BudgetHit::Cost` → `Terminal::Exhausted` in the loops, **skipping** the forced settlement
        iteration the iteration/time budgets run (it would be one more paid turn). The transcript is
        already consistent there (every tool call has its result), so the session stays resumable.
        The stop line prints spent / cap and the resume command; a Telegram notice goes out when
        the relay is up (it costs no model call).
  - [ ] **Continuing.** TUI: `/max-cost <USD>` raises the cap for the live session; a message typed
        while capped is not sent and shows a one-line note. Headless: `berserker resume <id>
        --max-cost <USD>`.
  - [ ] **Warnings** at 50% and 80% of the cap as activity lines, each with a Telegram notice when
        the relay is up (operator decision). The budget is never shown to the model.
  - [ ] **Spend ledger.** New `spend` table in the session DB, one append-only row per provider
        request: timestamp (UTC), session id, profile, model, the token counters, estimated USD.
        `berserker spend` reports this month and per session, offline.
  - [ ] **Monthly budget.** `[provider] monthly_cap_usd` (no baked default; the operator sets it
        below the pool to leave headroom for Claude Code). Month = calendar month UTC, reset day
        configurable if the credit renews mid-month. A run refuses to start when the month's ledger
        total for the profile has reached it, and a running one stops the same way as the per-run
        cap. It counts berserker's own requests only — the Console stays the authority.
  - [ ] Tests: cap check ordering (no request starts once capped), no settlement turn on a cost
        stop, ledger sum by month and profile, startup refusal, the unpriced-model refusal.

  **Slice 7d-v — docs + safety notes.** Runnable: README + CLAUDE.md reflect the second provider.
  - [ ] README: `--mythos` usage + the credential/workspace prerequisite + the promo-credit caveat.
  - [ ] README: Mythos 5.2 requires **30-day data retention** — prompts, including target data, are
        retained by Anthropic for 30 days. The operator weighs that against each program's terms.
  - [ ] CLAUDE.md §2/§5: Anthropic is the first non-OpenAI-compatible provider; OpenAI shape stays
        the internal canonical format (translated at the boundary); never-hardcode-a-model still holds.
  - [ ] Safety: the stored token is never logged/committed (§8); redaction is unchanged (display-only;
        egress trust to Anthropic == the DeepSeek posture). **Mythos's reduced refusals do NOT relax
        berserker's own code gates** (write-confinement, catastrophic-shell, outward-PARK) — those are
        model-independent and stay pinned by their tests.

**Slice 7e — Mythos through the Agent SDK bridge.** *(Planned 2026-11-18; plan-first — the operator
inspects this before code. It needs an explicit exception to CLAUDE.md §2 "no Agent SDK", which is
the operator's to write.)* **Shape:** berserker spawns a small Python sidecar that drives the Claude
Agent SDK. The SDK owns the inner loop (model ↔ tool calls), the conversation history, prompt
caching, thinking-block replay, and compaction — exactly the Mythos API rules that made Slice 7d
large. berserker keeps everything else: tool execution behind its permission chokepoint and code
gates, the TUI, redaction, sessions, Telegram, and the loop/goal/hunt orchestration. **Tools stay in
the berserker process:** the sidecar registers berserker's tool list with the SDK as custom tools
whose handlers only forward the call over the pipe; berserker runs it through the existing
`decide` → `execute_one` path and sends the result back. All SDK built-in tools are disabled, so
nothing bypasses the gates. **Auth is the proven recipe** from `sdk-spike/src/
agent_sdk_harness/repl.py`: remove `ANTHROPIC_API_KEY` from the sidecar's environment so the SDK
uses the Claude Code login key, and pass `anthropic-workspace-id` through `ANTHROPIC_CUSTOM_HEADERS`.
**The workspace id is configuration, never hardcoded in a tracked file:** `[provider] workspace_id`
or an environment variable, defaulting to the `workspace_id` in
`~/.config/anthropic/configs/default.json`.
**Do not guess SDK names** — read the installed package (`the installed SDK package`) and its docs
first; only the calls used in `repl.py` are verified.

  **Slice 7e-i — sidecar + protocol, text only.** Runnable: `berserker --mythos chat "hi"` streams
  a Mythos answer through the sidecar.
  - [x] `bridge/` in this repo: a `uv` project (`claude-agent-sdk`, Python ≥ 3.10) with one module.
        JSON-lines protocol on stdin/stdout. berserker → sidecar: `init` (model, system prompt, tool
        specs, workspace id, cost cap, effort), `user`, `tool_result`, `interrupt`. Sidecar →
        berserker: `text_delta`, `thinking_delta`, `tool_call`, `turn_done` (usage, cost, stop
        reason, SDK session id), `error`. *(Built 2026-11-18: `bridge/`, 10 stdlib tests green.)*
  - [x] Rust side: spawn and supervise the sidecar; map its events onto the existing `EventSink`;
        a clear error when Python, `uv`, or the Claude Code login is missing.
        *(Built 2026-11-18: `src/provider/bridge.rs`, 8 fake-sidecar tests green.)*
  - [x] Minimal `Profile::Mythos` + `--mythos` so the command runs (the flag design from Slice 7d-iv
        stands: `--mythos` / `--deepseek` sugar in one clap group with `--profile`).
        *(Built 2026-11-18; `AnyProvider` dispatch; agentic commands gated to 7e-ii.)*
  - [x] Tests: protocol encode/decode both sides, with a fake sidecar (no network).
        *(Built 2026-11-18. The live Mythos call remains operator-run and untested.)*

  **Slice 7e-ii — berserker tools through the bridge.** Runnable: `berserker --mythos run "list
  files then read README"` drives berserker's own tools.
  *(Detailed 2026-11-19 before code. Design facts from the installed SDK 0.2.184: an SDK custom-tool
  handler receives only `args` — never the Anthropic `tool_use` id — and runs inside the same asyncio
  loop. So the sidecar mints the call id and pauses the SDK turn, and berserker answers over the
  pipe.)*
  - [x] Protocol extension: add the sidecar→berserker event `tools_pending {count}` after all
        `tool_call` frames for one assistant message; `tool_result {call_id, content, is_error}` becomes
        live (it was defined but rejected in 7e-i). Model-facing tool names are
        `mcp__berserker__<name>`; the frames carry berserker's canonical `<name>`.
  - [x] Sidecar: turn each `init.tools[]` entry into an SDK custom tool (in-process MCP server
        `berserker`) whose handler emits `tool_call` with a sidecar-minted id, registers a future,
        then awaits `tool_result`; return `{content:[{type:text,text}], is_error}` to the SDK. Barrier:
        when the `AssistantMessage` carries N tool blocks, wait (bounded) until N handlers have
        emitted, then emit `tools_pending(N)`. Built-ins off, `setting_sources=[]`,
        `strict_mcp_config=True`, every tool in `allowed_tools` so nothing prompts.
        *(The AssistantMessage-counted barrier is superseded by handler-owned batching in
        7e-vi-d6.)*
  - [x] Rust: send tool specs in `init`; restart the sidecar if the advertised specs change. On
        `tools_pending`, yield `Finish(ToolCalls)` and end the stream; on the next `chat_stream`, take
        the caller's new `role="tool"` messages, send `tool_result` for each pending id, and continue
        reading the same SDK turn. A rewritten history while paused is an error. Prefix comparison
        ignores `reasoning_content` (chat/repl drop it; the agent keeps it — the SDK owns its own
        thinking blocks either way).
  - [x] berserker executes through the same chokepoint as today (authorize, gates, PARK, output
        bounding) — nothing about this slice moves execution into Python. Pin with a bridge test that
        a denial-shaped result reaches the model verbatim; the native-path denial is already pinned by
        the agent tests.
  - [x] Tests: tool round-trip, two parallel calls, a tool error result, verbatim result content,
        a missing/unknown `tool_result`, and the pause→resume state machine. Fake sidecar only; no
        network. Live Mythos call remains operator-run.
  - [x] Gate change: `run` becomes allowed under `--mythos`; `loop`/`hunt`/`resume`/bare TUI and
        `schedule run` stay blocked until 7e-iv. **Known limitation:** the SDK has no per-turn
        tool-choice control, so the step-budget `ToolChoice::None` is prompt-enforced ("do not call
        any more tools") rather than API-enforced; if the model calls one anyway, the wrap-up ignores
        it and the sidecar is killed at process exit.
        *(Built 2026-11-19: 445 lib + 15 bin green, 17 Python tests green; the live tool round trip is the operator's smoke and is still pending.)*

  **Slice 7e-iii — spend, refusals, effort (the operator decisions from Slice 7d).** Runnable:
  `berserker --mythos --max-cost 0.05 run "…"` stops at the cap with a clear line.
  *(Detailed 2026-11-19 before code. Under the bridge, cost is the SDK's real `total_cost_usd`
  (cumulative per SDK session); each completed turn contributes its delta, so no rate card is used
  and a tool-using SDK turn aggregates its model calls with an exact sum.)*
  - [x] **Per-run cap.** `--max-cost <USD>` / env `BERSERKER_MAX_COST_USD` / `[provider]
        max_cost_usd`; Mythos default **$50**; `0` disables. `--max-cost` with a non-Mythos profile
        is an error (no rate card → unenforceable). Pass `max_budget_usd` to the SDK and stop on its
        `error_max_budget_usd` result: sidecar maps it to `Finish(CostCap)`, not a generic error.
        New `FinishReason::CostCap` → `StopReason::CostCap`; the agent returns **before** recording
        the turn or running any tool call. `run`/`hunt`/`loop` stop with **no settlement/write-up**;
        hunt/loop use a new `BudgetHit::Cost`; session stays resumable; a stop line prints spent /
        cap; the existing Telegram `Ended` notice carries "cost cap reached".
  - [x] **Warnings** at 50% and 80% of the effective cap, once each. The bridge computes them from
        the run-cumulative cost (SDK `total_cost_usd` deltas, preserved across restarts) and emits
        `StreamEvent::Cost`; activity-line sinks (`TtySink`, `TuiSink`) print it and send a Telegram
        notice through the notifier they already carry; `chat`/`repl` print it only.
  - [x] **Spend ledger.** `spend` table in the session DB: `created` (UTC), `session_id` (nullable),
        `profile`, `model`, token counters, `cost_usd`. The bridge writes one row per completed SDK
        turn (cumulative-cost delta), best-effort: a ledger failure warns, never kills a run. The
        orchestration sets the session id on the provider when a session exists; chat/repl rows are
        null. `berserker spend` (offline) prints the current UTC month by profile and session;
        `--session <id>` and `--all` widen it.
  - [x] **Monthly budget.** `[provider] monthly_cap_usd` (no baked default), calendar month UTC;
        the reset day is deferred (note it). `build_provider` sums Mythos ledger rows for the month,
        refuses to start at/over the cap, and lowers the effective cap to the remaining balance.
        The same `CostCap` stop applies when the month runs out.
  - [x] **Refusals.** Capture `stop_details.category` from the raw `message_delta` (the SDK
        `ResultMessage` does not expose it) and `stop_reason == "refusal"`. Sidecar emits
        `refusal {category}`; the bridge maps it to `StreamEvent::Refusal` and still finishes with
        `ContentFilter`. The agent returns `StopReason::Refused` **before** running tools or
        recording a partial turn. `run` prints a distinct line; `hunt`/`loop` end as
        `Terminal::Blocked("model refusal: <category>")`; Telegram `Ended` carries it. Never reroute.
  - [x] **Effort.** `--effort` / env / `[provider] effort`, `low` | `medium` | `high` | `xhigh` |
        `max`, default **high**. Validated before the sidecar starts; `--effort` with a non-Mythos
        profile is an error. The sidecar already passes it to `ClaudeAgentOptions.effort`.
  - [x] **Tests:** cap selection (min of per-run and monthly remaining, 0 = off), store ledger sums
        by month/profile/session, startup refusal at the monthly cap, protocol encode/decode for the
        new events, cost-stop path skips tools and settlement, refusal skips tools, effort
        validation. Fake sidecar only; live smoke remains operator-run.
        *(Built 2026-11-19: 455 lib + 16 bin green, 20 Python tests green, clippy clean. Calendar-month ledger only; the configurable reset day is deferred. Live cap/refusal smokes remain operator-run.)*

  **Slice 7e-iv — saved Mythos chat.** `berserker --mythos` opens a saved text chat and
  `berserker --mythos resume <id>` restores it. The operator verified live conversation resume and
  interruption.
  - [x] Save the visible transcript and SDK session ID together after each completed exchange.
        Reattach to the SDK session when available and replay the transcript otherwise.
  - [x] Send an SDK interrupt on Ctrl-C or two consecutive Esc presses within two seconds in the
        TUI. Keep completed exchanges.
  - [x] Show SDK-managed context in the TUI and on `/compact`. The view reports turn token usage.

  Unattended Mythos modes remain gated.

  **Slice 7e-iv follow-up — local source inspection in the saved Mythos TUI.**
  Ship this before packaging. The bare `berserker --mythos` command opens the
  saved TUI, where the operator can ask Mythos to read and summarize project source.
  - [x] Give the saved-chat driver two tools for local source listing and reading.
        Prompt once on first use per launch, show the project directory being approved,
        and bound the tools to approved source files, manifests, and documentation there.
        Check resolved paths and bound the amount of returned text.
  - [x] Show the files actually read in the TUI activity pane and use those paths in
        the reply so the operator can check the summary against the source.
  - [x] Support the same file workflow after `berserker --mythos resume <id>`.
        Preserve completed exchanges and source references, keep existing saved chats
        resumable, and preserve the spend ledger and cancellation behavior.
  - [x] Finish a project overview at the file-call limit. Return the results that fit
        within the remaining calls, then request a summary of the excerpts collected.
        If Mythos keeps requesting files, finish with a tool-free summary within the
        remaining spend allowance.
  - [x] Run the CLI and TUI smoke tests with a fake sidecar. Prove that the bare and
        resumed TUI can read real local fixtures, scope checks reject files outside the
        approved project, and canceling a reply preserves the completed transcript.
        Debug and release passed, including older text-chat resume, approval denial, and
        cancellation spend. The regression test covers exact and oversized batches,
        repeated tool requests, and an interrupted turn with no reported cost.
  - [x] Operator live summary smoke with `./target/release/berserker --mythos --effort low --max-cost 5`.
        The operator confirmed file reads in Activity and a completed source summary after the
        file-call limit fix.
  - [x] Live file read after resume waived by the operator (2026-11-19). The completed live
        tool-call summary is sufficient acceptance evidence; both offline terminal resume smokes
        already passed.

  **Slice 7e-v — packaging, docs, safety.** Runnable: a fresh `make install` gives a working
  `berserker --mythos`.
  - [x] **Installed layout.** `make install` copies the locked `bridge/` project to
        `$(PREFIX)/share/berserker/bridge`, creates its environment with `uv sync --frozen`, and
        installs `$(PREFIX)/bin/{berserker,bsk}`. The executable-relative discovery path must work
        outside this checkout; `BERSERKER_BRIDGE_DIR` remains the development/override escape hatch.
  - [x] **Operator docs.** README documents the prerequisites (Claude Code logged in with the
        Console account that can use Mythos, `uv`, Python 3.10+), install/update commands, workspace
        selection, effort and cost controls, saved-chat/project-read behavior, the 30-day Mythos
        data-retention posture, and actionable setup errors. It says explicitly that `loop`, `hunt`,
        and `schedule run` remain unavailable for Mythos while interactive chat/repl, saved-chat
        resume, and bounded `run` are available.
  - [x] **Standing-brief exception (operator wording gate).** Amend CLAUDE.md §2 only after the
        operator inspects the exact text: Mythos alone uses the Claude Agent SDK sidecar; DeepSeek
        and every OpenAI-compatible profile keep the from-scratch Rust stack. SDK built-ins and
        settings stay disabled, every berserker tool still crosses the Rust permission/safety
        chokepoint, and all §4 gates remain model-independent.
  - [x] **Least-privilege sidecar environment.** Start the sidecar from an explicit non-secret
        environment allowlist needed for `uv`, Python, the stored Claude Code login, locale, and
        certificate discovery. Do not inherit provider keys, tokens, proxy credentials, or caller
        `ANTHROPIC_CUSTOM_HEADERS`; pass the workspace selector over the private JSON-lines init and
        construct only the required SDK header. Keep the workspace id and stored login key out of
        debug output, protocol errors, and logs.
  - [x] **Offline verification.** Pin the installed layout/discovery and environment scrub with
        tests; smoke a temporary-prefix install and import its bridge without a model call; run Rust
        tests, bridge tests, fmt, and clippy. Live Mythos calls remain operator-run.
        *(Built 2026-11-19: temporary-prefix install/import passed; 472 library + 16 binary tests
        and 26 bridge tests passed; fmt and clippy `-D warnings` clean.)*

  **Slice 7e-vi — Mythos unattended autonomy and real-hunt readiness.** Required follow-on after
  packaging. Runnable: `berserker --mythos hunt --goal "…"` and Mythos loop/scheduled jobs use the
  same autonomy engines as the Rust-native providers, with SDK-backed model turns and every
  existing code gate intact.

  **Locked architecture for this slice (plan reviewed before runtime code):**
  - One `MythosBridge` instance is one paid CLI run. Its Rust-owned `spent_usd`, warning state, and
    configured cap survive every SDK sidecar restart caused by tool-signature/history changes.
    Hunt work, assessment, and any permitted settlement share that provider. Each scheduled job is
    a new run/provider/cap; the monthly ledger is re-read before every firing, not only when the
    daemon starts.
  - A provider cost-cap or refusal is a terminal control signal even on a text-only hunt assessment.
    It bypasses parsing, stop-engine evaluation, further tools, and settlement. The plain and TUI
    autonomy drivers must produce the same terminal state and Telegram end notice.
  - SQLite is authoritative for tool-bearing autonomy recovery. On a process restart, generic
    Mythos `resume` replays only the committed transcript (plus any committed digest) into a fresh
    SDK session. It does **not** revive an SDK custom-tool handler that may have died mid-call. The
    SDK checkpoint optimization remains exclusive to the transactionally committed saved-text-chat
    path until a future schema can bind an SDK id atomically to an exact autonomy transcript prefix.
    A new CLI invocation gets a new per-run cap; the monthly ledger remains cumulative.

  **7e-vi-a — stop semantics and cumulative spend (gate stays closed).**
  - [x] Replace the assessment-only `(String, Usage)` result with a text-completion outcome that
        carries content, usage, cumulative cost, cost-cap, and refusal category. Keep compaction's
        best-effort summary behavior separate.
  - [x] In both plain and TUI hunt drivers, stop immediately when an assessment hits the cap or is
        refused. Do not parse/evaluate that response and do not enqueue a settlement/write-up.
  - [x] In the TUI loop/hunt driver, handle `RunOutcome::{CostCap,Refused}` before assessment,
        iteration nudges, sleeps, or settlement. Preserve the existing resumable session and send
        the same end notification as the plain driver.
  - [x] Pin one allowance across main turns, tool continuations, tool-set restarts for assessment,
        return-to-tools restarts, loop iterations, and the allowed non-cost settlement path. A
        synthetic pre-request cap stop must not start another sidecar or tool.

  **7e-vi-b — autonomy recovery and interruption (gate stays closed).**
  - [x] Dispatch `resume` by stored session kind: saved Mythos chats retain their SDK-checkpoint
        path; ordinary Mythos `run`/`loop`/`hunt` sessions use the generic persisted transcript path.
        Reject an accidental provider/profile mismatch with a precise command hint.
  - [x] Replay only settled SQLite messages/digests after a restart or dropped stream. Never persist
        a partial assistant/tool turn, never reuse pending tool ids, and keep the existing parked
        action settlement that runs when the operator resumes an autonomy session.
  - [x] Isolate every sidecar from terminal Ctrl-C delivery and let Rust own interruption. Verify
        interruption leaves a resumable transcript and that the next attempt starts/replays cleanly.

  **7e-vi-c — orchestration coverage, then capability unlock.**
  - [x] Extend the deterministic fake sidecar with autonomy scripts, without network/SDK access:
        tool progress; structured hunt `continue`, `pivot`, `done`, and `blocked`; PARK; refusal;
        cap during work and assessment; an interruptible turn; and transcript replay.
  - [x] Exercise bounded plain and TUI-driver loop/hunt behavior: iteration budgets, assessment
        decisions, forced non-cost settlement, no settlement on cap/refusal, persisted tools and
        PARK rows, Telegram notifier events, interruption, and restart/resume.
  - [x] Exercise scheduled Mythos `run`/`loop`/`hunt` jobs through the real fire path: fresh cap per
        firing, monthly-cap recheck, sequential firing, session linkage, one-shot completion, and
        recurring re-arm after success. A failed/refused/capped job must have a deterministic stored
        outcome and must not crash the daemon.
  - [x] Only after those tests pass, remove the Mythos gate for `loop`, `hunt`, and `schedule run`;
        enable `/goal`, `/loop`, and `/schedule` in the ordinary Mythos agent TUI. SDK built-ins and
        settings remain disabled and every tool still crosses the Rust authorization/safety layer.
  - [x] Run bridge tests, the full Rust suite, fmt, clippy `-D warnings`, and fake-sidecar CLI smokes.
        Make no live model call.
        *(Built 2026-11-19: 478 library + 26 binary tests, 26 Python bridge tests,
        fmt, clippy `-D warnings`, deterministic fake-sidecar assessment smoke; no live call.)*

  **7e-vi-d — operator acceptance (live, operator-run).**
  - [x] Install/package the completed slice. D9h-D9k were committed as `5b94861` and installed on
        2026-11-27; installed binary and auth-helper checksums matched their source artifacts.
  - [ ] Run a real authorized bug-bounty hunt with an explicit per-run cost cap. Confirm useful
        tool-driven progress, PARK behavior where
        applicable, Telegram end state, interruption, and `--mythos resume <id>` continuation;
        record the spend and outcome. This is the full setup test the operator intends to perform.
  - [ ] Run that acceptance hunt with a dedicated `CLAUDE_CONFIG_DIR` logged into the Console
        account (`claude auth login --console`), while ordinary Claude Code remains logged into the
        subscription account in its default config directory. The bridge already preserves this
        environment variable; prefix only the Mythos command rather than exporting it globally.

  **7e-vi-d1 — Mythos TUI spend footer acceptance fix (plan, 2026-11-19).**
  - [x] Add an ordinary provider-spend callback to the agent display sink and forward every Mythos
        `StreamEvent::Cost` through it in both tool-bearing agent sessions and saved Mythos chats.
        Keep 50/80-percent warning events separate so activity lines and Telegram notices remain
        one-shot rather than firing on every completed SDK turn.
  - [x] Seed cost-reporting TUI sessions at `$0.000000`, retain the latest SDK-reported cumulative
        run spend in `App`, and render that authoritative value in the footer without the estimate
        marker. Preserve the existing `~$…` token estimate as the fallback for statically priced
        HTTP models; never guess a Mythos token rate or double-count across tool/assessment turns.
  - [x] Pin the reducer and footer behavior with tests covering zero-spend startup, normal spend
        updates below warning thresholds, exact-over-estimated precedence, and saved-chat delivery.
        Run fmt, clippy `-D warnings`, the full Rust suite, and bridge tests without a live model call.
        *(Built 2026-11-19: 480 library + 26 binary tests, 26 Python bridge tests,
        fmt and clippy `-D warnings` clean; no live call.)*

  **7e-vi-d2 — context percentage beside TUI cost (plan, 2026-11-19).**
  Acceptance found two gaps behind the missing percentage: the ordinary `Agent` loop already
  publishes an estimated context gauge, but saved Mythos chat drives `MythosChat` directly and the
  bridge currently drops the SDK's per-response context occupancy; separately, the footer renders
  its long control hint before both metrics, so a narrower terminal can clip context/cost off the
  right edge.
  - [x] Extend the private bridge protocol with a context update sourced from each top-level SDK
        `AssistantMessage.usage`: current input + cache-read + cache-creation + output tokens against
        the configured model context window. Validate the values at the bridge boundary and ignore
        unusable/unknown readings rather than inventing a percentage.
  - [x] Translate that update through the provider stream and existing `EventSink::on_context`
        surface for tool-bearing Mythos turns, text-only hunt assessments, and saved Mythos chats.
        Let the latest SDK reading replace the pre-request Rust estimate. This is display/accounting
        only: the Claude Agent SDK continues to own Mythos compaction, and the signal must not trigger
        berserker's native compactor.
  - [x] Render the high-value metrics first as a compact adjacent pair (for example
        `ctx 35% · $0.123456`) before the long keyboard hint, preserving token-only fallback when the
        window is unknown and the existing exact-Mythos-vs-estimated-HTTP cost distinction. This
        keeps both values visible under ordinary terminal-width clipping.
  - [x] Pin bridge usage math (including cache tokens and malformed/unknown values), Rust event/sink
        delivery for agent, assessment, and saved-chat paths, reducer precedence, and a constrained
        frame proving the percentage sits beside cost and survives clipping. Run fmt, clippy
        `-D warnings`, the full Rust suite, bridge tests, and `git diff --check`; make no live model
        call.
        *(Built 2026-11-19: 481 library + 26 binary tests, 30 Python bridge tests,
        fmt and clippy `-D warnings` clean; no live call.)*

  **7e-vi-d3 — configurable Mythos project-tool call limit (plan, 2026-11-19).**
  The saved Mythos TUI previously hard-coded 32 calls per reply across
  `list_project_files` and `read_project_file`. This is not the ordinary agent's tool-step
  budget and must remain named separately.
  - [x] Add a global `--max-project-tool-calls <N>` CLI option with a default of 32 and reject
        zero. Accept it only for a bare saved Mythos chat or resuming a saved Mythos chat; fail
        clearly instead of silently ignoring it on HTTP profiles or Mythos `run`/`loop`/`hunt`.
  - [x] Store the selected positive limit on `MythosChat` and use it consistently in the
        model-facing per-reply instruction, the Rust call counter, limit/wrap-up behavior, and
        reported step count. Count every project-tool call individually, including calls emitted
        together in one SDK batch; reset the allowance for each new operator reply.
  - [x] Preserve the existing default-limit regressions and add focused coverage for a small CLI
        override on new and resumed chats, zero rejection, route rejection, and wrap-up at the
        selected boundary. Update CLI/operator documentation, then run fmt, clippy
        `-D warnings`, the full Rust suite, bridge tests, and `git diff --check`; make no live
        model call.
        *(Built 2026-11-19: 482 library + 28 binary tests, 30 Python bridge tests,
        fmt and clippy `-D warnings` clean; CLI error/help smokes passed; no live call.)*

  **7e-vi-d4 — full tools by default in every model-facing mode (plan, 2026-11-19).**
  The earlier saved-Mythos-chat slice created a second, read-only conversation loop with only
  `list_project_files` and `read_project_file`. That split is no longer acceptable now that the
  Mythos bridge supports the ordinary agent loop: operators must not have to remember `run` to
  obtain the normal tool registry.
  - [x] Establish one code-owned invariant: every model-facing entry point—bare interactive,
        `chat`, `repl`, `run`, `loop`, `hunt`, `resume`, and scheduled jobs—uses `Agent` plus the
        standard Rust `ToolRegistry`. By default that includes `shell`, `read_file`, `write_file`,
        `edit_file`, `grep`, `http_fetch`, compaction/context tools, and any configured skills,
        Telegram, or agent-bbs tools. `--read-only` remains the explicit opt-out that removes
        `write_file`, `edit_file`, and `remember`; existing authorization, write confinement,
        catastrophic-write floor, pacing, and outward-action rules remain unchanged.
  - [x] Route bare Mythos startup through the same full-tool interactive TUI as every other
        profile, while retaining automatic session persistence. Make one-shot `chat` agentic
        (tools may run until the reply settles) and make plain `repl`/bare `--no-tui` drive the
        same agent across turns rather than calling the provider directly with an empty tool list.
        Preserve streaming/redaction/logging, cancellation, cost/context reporting, and the
        existing TUI behavior.
  - [x] Promote existing saved Mythos text chats safely on resume: preserve their committed
        user/assistant transcript and session id, discard the SDK-only checkpoint as an
        optimization, replay through a fresh generic Mythos agent, and mark the stored chat as
        promoted so every later resume stays on the full-tool path. Never reuse a pending SDK
        custom-tool handler or lose a completed exchange.
  - [x] Retire the special project-read chat path from live CLI routing. Because its two bespoke
        tools and 32-call boundary then cease to exist operationally, remove the newly added
        `--max-project-tool-calls` surface before commit rather than leave a misleading dead flag.
        Keep the standard agent's existing tool-step wrap-up unchanged for this slice; any future
        configurable global call/step budget must describe whether it counts model rounds or
        individual batched calls.
  - [x] Pin tool availability and actual write/edit dispatch for every entry-point family with the
        deterministic providers/fake sidecar, including default-write vs `--read-only`, bare
        Mythos persistence, legacy-chat promotion/resume, tool-bearing `chat`, and multi-turn
        plain `repl`. Update README/help/CLI-surface docs, run fmt, clippy `-D warnings`, the full
        Rust and bridge suites, and CLI smokes; make no live model call.
        *(Built 2026-11-19: 485 library + 31 binary tests, 30 Python bridge tests,
        fmt and clippy `-D warnings` clean; full-tool write/edit, read-only, multi-turn,
        persistence, migration, legacy-promotion, and CLI help/retired-flag smokes passed;
        no live call.)*

  **7e-vi-d5 — compact large-paste capsules in the TUI — ✅ DONE (2026-11-19).**
  Bracketed paste currently preserves a block correctly but inserts every character into the
  four-line message editor, so a large prompt overwhelms the pane. Match the compact-input
  behavior operators expect from Claude Code/Codex: keep the payload verbatim off-screen while
  showing a short, editable position marker where it was pasted.
  - [x] Add a TUI-owned paste-capsule store and route both bracketed-paste handlers through one
        `App` method. Pasted blocks of at least 1,024 Unicode characters become unique visible
        markers such as `[pasted-1-1024-chars]`; smaller pastes retain today's inline behavior.
        Support text before/after a marker and multiple capsules in one draft without writing the
        payload to disk or exposing it in the frame.
  - [x] At submit, expand markers against the original visible draft in one pass so capsule text
        cannot accidentally expand marker-looking text inside another payload. Send, persist,
        redact-register, log, and store in history the exact full-fidelity message, while the TUI
        conversation echo remains compact. Clearing/deleting a marker drops its payload; submit or
        clear releases every capsule.
  - [x] Preserve the abstraction across editor lifecycle edges: slash/literal submission, multiple
        pastes, history Up/Down and draft restoration, palette completion, `/clear`, and the retained
        legacy Mythos-chat TUI. Recalled long history entries should be re-capsulated instead of
        flooding the pane. In `--redacted` mode, generated capsule labels are safe UI metadata while
        all operator-authored text remains wholesale masked.
  - [x] Add deterministic TUI tests for the 1,023/1,024 boundary, Unicode character counts,
        mixed text plus one/multiple capsules, exact newline-preserving transmission, compact echo,
        deletion/clear cleanup, history recall, slash/literal handling, and redacted rendering.
        Update the operator docs, then run fmt, clippy `-D warnings`, the full Rust suite, bridge
        tests, and `git diff --check`; make no live model call.
        *(Built 2026-11-19: `App` now owns unique in-memory paste capsules and a dual
        compact/full submission value shared by both TUI loops. Exact payloads survive model,
        recorder, history, logging/redaction, slash/literal, and recall paths while frames and
        conversation echoes retain only generated labels; damaged/cleared/submitted markers
        release their payloads. 494 library + 31 binary tests and 30 Python bridge tests passed;
        fmt and clippy `-D warnings` clean; no live model call.)*

  **7e-vi-d6 — handler-owned Mythos tool-call batching — ✅ DONE (2026-11-19).**
  A real hunt exposed a false bridge-integrity failure after eleven successfully persisted tool
  exchanges: the SDK announced another tool block while the prior `shell` handler was still running,
  but serialized that next MCP callback behind the first. The sidecar's fixed ten-second
  `AssistantMessage` barrier expired before the callback could start, reporting “model requested 12
  tool call(s) but only 11 reached the bridge.” The prior call completed after roughly 54 seconds;
  its result and all earlier work were persisted, while the uncommitted next call was interrupted.
  - [x] Replace model-block counting as the pause authority with handler-owned batching: custom-tool
        handlers queue the calls that actually reached Berserker, coalesce callbacks that arrive
        together, then emit their `tool_call` frames followed by one exact
        `tools_pending(batch_count)` boundary. A callback serialized behind a slow earlier handler
        must form a later batch rather than timing out or being declared missing.
  - [x] Remove the invalid invariant that every SDK `ToolUseBlock` must invoke a Rust callback. The
        SDK validates custom-tool arguments and may return an invalid/unknown/interrupted call to the
        model internally without invoking the handler. Keep the real integrity rails unchanged:
        Rust must still require every announced handler call exactly once, verify each batch count and
        call id, reject missing/duplicate/unknown results, and restart an uncertain sidecar cleanly.
  - [x] Make batching lifecycle-safe across parallel starts, long-running results, cancellation,
        dropped provider streams, turn completion, bridge close, and process restart. Never emit a
        queued call after its handler was cancelled; never leak an unannounced/pending call into the
        next turn; preserve the existing full-output and tool-timeout behavior.
  - [x] Add deterministic bridge regressions for concurrently arriving handlers, a late second
        handler serialized behind a slow first result (the observed hunt failure without a wall-clock
        sleep), SDK-owned calls that never invoke a handler, exact batch/result ordering, and
        cancellation/restart cleanup. Run fmt, clippy `-D warnings`, the full Rust suite, all Python
        bridge tests, and `git diff --check`; make no live model call. The operator will validate the
        repaired path by resuming the preserved hunt session afterward.
        *(Built 2026-11-19: custom-tool callbacks now coalesce through a handler-owned queue and an
        atomic `tool_call` + `tools_pending` protocol write; a callback dispatched after an earlier
        slow result forms a new batch with no deadline. Assistant `ToolUseBlock`s no longer control
        bridge pauses. Queued cancellation, announced late results, dropped streams, turn completion,
        and close/restart clear state without orphaning a batch. 494 library + 31 binary tests and
        37 Python bridge tests passed; release build, fmt, clippy `-D warnings`, and diff checks clean;
        no live model call.)*

  **7e-vi-d7 — unified conversation/activity timeline (operator decision + implementation,
  2026-11-20).** A real hunt first exposed the fixed four-line activity viewport. A 50/50 split was
  implemented as an immediate correction, then rejected after review: two scroll targets still make
  the operator watch the wrong place, and routine tool arguments/results are not worth permanent
  screen space. The final design is one Claude Code/Codex-style timeline. Detailed tool payloads
  remain model/session data and the existing transcript records remain; the live screen deliberately
  summarizes them.
  - [x] **Design gate:** merge conversation and activity into one chronological, borderless timeline;
        retain the bordered message/autonomy pane and footer. Remove activity focus, its border, and
        every Tab-to-switch hint/path; all scroll keys now drive the timeline.
  - [x] Collapse every assistant turn's routine tool traffic into one live-updated singular/plural
        counter (`1 tool called` / `20 tools called`) positioned between the turn's aggregated thinking
        and answer. Never display successful call names, arguments, or result previews in the TUI.
        Keep concise failures, denials, safety blocks, cost/compaction/diagnostic notes, assessments,
        and hunt lifecycle events as styled timeline lines. `--no-tools` hides the counter + failures.
  - [x] Preserve the full tool exchange where it belongs: bounded results still reach the model and
        persist in session messages; `--log` retains its tool records; the default structured journal
        retains causal metadata. Keep whole-line redaction for every operational timeline entry.
  - [x] Add deterministic reducer, aggregation/reset, geometry, navigation, redaction, no-tools,
        ordinary/Mythos, autonomy, minimum/standard/tall-frame tests. Run fmt, clippy
        `-D warnings`, the full Rust suite, all Python bridge tests, release build, and
        `git diff --check`; make no live model call.
        *(Built 2026-11-20: one borderless timeline now owns all flexible height and all scrolling;
        Tab pane-switching and activity timestamps/details are gone. Each assistant turn maintains
        stable thinking/tool-count/answer blocks, including out-of-order provider events; successful
        results stay off-screen, concise failures and operational notices remain, and `--no-tools`
        controls the compact tool surface. 520 library + 35 binary tests and 38 Python bridge tests
        passed; release build, fmt, clippy `-D warnings`, and diff checks clean; no live model call.)*

  **7e-vi-d8 — truthful live Mythos cost/context/token telemetry — ✅ DONE
  (2026-11-20).** The durable d9a journal resolved the context mystery that predated it. In the
  captured hunt, the main work context genuinely grew from 37,066 to 82,745 tokens; a later
  tool-free compaction-summary request used 42,547 tokens, then Berserker folded 42 messages and the
  next work request used 37,066. An earlier cycle similarly reached 208,066 tokens, summarized a
  122,743-token prefix, folded 113 messages, and restarted work at 37,028. The arithmetic is real,
  but a lone integer percentage is semantically misleading: it does not identify the request scope,
  expose its numerator, or distinguish cumulative API traffic from current context occupancy. The
  old four-line activity pane also made the accompanying compaction notice easy to miss.
  - [x] **Cost:** `total_cost_usd` exists only on the SDK's final `ResultMessage`, so a long chain of
        intermediate `tool_use` responses leaves the footer at its seeded `$0.000000` and writes no
        spend-ledger row until the whole SDK query ends, when it jumps to the exact cumulative value.
        The SDK still enforces `--max-budget-usd` throughout. Design an honest live surface: obtain a
        provider-supported incremental charge if one exists; otherwise show exact spend plus an
        explicitly approximate usage-derived in-flight estimate, or label the unresolved increment
        as pending, then reconcile to the SDK total without double-counting.
  - [x] **One truthful context gauge:** define the footer as the active operator-visible agent
        context, not whichever model request most recently emitted usage. Normal work/saved-chat
        provider readings may update it; internal assessment and compaction-summary requests must
        retain their usage in accounting/diagnostics without replacing it. Keep Rust's cheap
        pre-request estimate as a fallback/private compaction input, never a lower-priority overwrite
        of an authoritative Mythos reading in the same active exchange. Thread request provenance (or
        isolate internal sinks) rather than guessing from a falling number.
  - [x] **Show the calculation:** render a compact numerator, denominator, and one-decimal percentage
        before cost, for example `ctx 52.6k/1m (5.3%) · $0.123456`. Keep metrics first under narrow
        clipping and preserve the token-only fallback when the window is unknown. A completed real
        fold must immediately move the gauge to its reported post-fold estimate and leave a visible
        unified-timeline line such as `compacted 42 msg(s) → ~3.5k tok`; an intentional decrease must
        never be an unexplained percentage flip. SDK-owned compaction may be labeled only when the
        provider supplies evidence—do not infer it from a decrease alone.
  - [x] **Per-turn API traffic beside tool traffic:** replace the current after-answer
        `tokens prompt=... completion=... total=...` note with one stable metadata block between
        thinking and the answer. When both signals exist it should read like
        `20 tools called · 1.17m input · 20.1k output`; with no tools, show only the token pair.
        Tool count means individual calls, while tokens are the completed visible assistant
        exchange's cumulative API traffic across all model/tool rounds. Mythos input includes
        uncached input + cache creation + cache reads and therefore may exceed the context window;
        output is generated completion tokens. Internal assessment/compaction usage remains in spend
        totals and diagnostics but is not misattributed to the visible answer. Usage arriving after
        streamed content must still insert before the answer without reordering thinking. `--no-tools`
        hides only the tool count, not token telemetry.
  - [x] Pin long tool-chain behavior, exact-at-result cost reconciliation, sidecar restart
        accounting, estimate/provider/request-scope precedence, real fold updates, compact footer
        formatting, stable thinking/tools/tokens/answer ordering, cache-inclusive token totals,
        no-tools behavior, and internal-call isolation with deterministic tests. Run the full offline
        quality gates and no live model call; operator acceptance is another capped hunt.
        *(Built 2026-11-20: the footer now renders compact `used/window (percent)` occupancy with
        provider readings authoritative within each visible exchange. Internal assessment context
        cannot replace it, while real local folds update it immediately and leave a timeline marker.
        The unified turn-metadata block combines individual tool count with cache-inclusive API
        input/output traffic; internal assessment/compaction traffic remains in session accounting
        without being attributed to the visible answer. Because the SDK exposes no incremental
        charge before `ResultMessage`, Mythos shows settled exact spend plus `+pending` in flight and
        reconciles to the cumulative SDK total at settlement. 524 library + 35 binary tests and 38
        Python bridge tests passed; release build, fmt, clippy `-D warnings`, and diff checks clean;
        no live model call.)*

  **7e-vi-d9a — automatic durable diagnostic journal — ✅ DONE (2026-11-20).** Redirecting
  `BERSERKER_LOG=debug` is only a developer stopgap: the current tracing is sparse, TUI-only
  `App::note` failures are not mirrored into `--log`, tool failures are truncated there, and the
  Python/SDK stderr is deliberately discarded because it may contain secrets. Ship the real debug
  system before the next runtime repair so future acceptance hunts leave enough evidence to diagnose
  failures without screenshots.
  - [x] Enable one versioned JSONL diagnostic journal automatically for every model-facing process,
        independent of the human `--log` transcript. **Debug logging is on by default:** when the
        operator does not pass a filepath flag, create a uniquely named per-run journal under
        `$XDG_STATE_HOME/berserker/debug/` (platform state-directory fallback), using its UTC start
        time plus run id. Assign the run id immediately, attach the persisted session id when one
        exists, and show the exact path in the TUI/startup and final error. The global
        `--debug-log <FILE>` option overrides that generated destination; only explicit
        `--no-debug-log` disables it.
        Failure to open an explicit path is fatal, while failure of the automatic path is loudly
        surfaced but must not destroy a hunt.
  - [x] Record a structured causal timeline rather than raw prose: timestamp + monotonic sequence,
        correlation/run/session ids, command phase (work/wrap-up/assessment/settlement), iteration and
        tool-round counters, provider lifecycle state, bridge event type, tool-batch names/counts and
        opaque call ids, pending count, tool/system fingerprints (never contents), finish/stop reason,
        usage/cost presence and values, cancellation/restart/compaction transitions, and sanitized
        error kind + chain. Flush every state boundary/error and use bounded file size plus retention
        cleanup so a crash preserves the lead-up without unbounded disk growth.
  - [x] Make the default journal safe to retain and share: never write prompts, reasoning, response
        text, tool arguments/results, target bodies/URLs/headers, workspace ids, environment values,
        credentials, tokens, or raw SDK stderr. Add sanitized structured diagnostics to the private
        bridge protocol for Python-only lifecycle facts; do not simply turn stderr back on. A future
        payload-bearing trace, if ever needed, must be a separate explicit opt-in and pass through
        fail-closed redaction.
  - [x] Mirror every operator-visible harness note/error (including turn, assessment, and loop-driver
        failures) into the human `--log`, with the diagnostic correlation id, while d7 owns expanded
        tool-result inspection. Preserve the existing transcript/redaction contract and keep the
        diagnostic journal useful even when `--log` was not requested.
  - [x] Test schema/versioning, ordering across Rust + bridge events, correlation, boundary flushing,
        alternate-screen survival, default/override/opt-out paths, rotation/retention, write/open
        failures, unconditional secret exclusion, redacted mode, and TUI/`--log` path/error surfacing.
        Run all offline quality gates and no live model call.
        *(Built 2026-11-20: every model-facing process now opens a private, default-on metadata-only
        JSONL journal with typed causal events, run/session/correlation ids, bridge lifecycle and
        batch ordering, safe fingerprints, bounded rotation/retention, explicit override/opt-out,
        and loud destination-health reporting. TUI and plain-driver notes reach the separate human
        log with correlation tags. An offline invalid-profile process smoke verified the exact
        startup/final-error path, schema rows, and Unix `0700`/`0600` modes. 507 library + 33 binary
        tests and 38 Python bridge tests passed; release build, fmt, clippy `-D warnings`, and diff
        checks clean; no live model call.)*

  **7e-vi-d9b — operator-controlled tool-round budget + clean Mythos handoff (acceptance finding +
  plan, 2026-11-20).** The d3 `--max-project-tool-calls` option controlled only the retired two-tool
  saved-chat path and was correctly removed by d4, but the operator's original need was left
  unresolved: the full agent still has an undocumented, hard-coded 25-round limit. A round is one
  model response containing one or more tool calls, so it is not an individual-call count; it resets
  for every `Agent::run` (therefore every hunt iteration).
  - [x] Add a global, honestly named `--max-tool-rounds <N>` override plus the
        `[agent] max_tool_rounds` config key: CLI wins over config, the documented default remains
        25, and `0` means no per-run round cap. Apply it to bare interactive, `chat`, `repl`, `run`,
        `resume`, and scheduled agent construction. Show the effective value at startup/in the TUI
        and in diagnostics; document that batched calls consume one round. There must be no second
        hidden project-call limit on the unified full-tool path.
  - [x] Make a clean provider boundary an explicit invariant: assessment, the next iteration, user
        continuation, and terminal checkpointing must never begin while the provider owns unanswered
        tool calls. Retain the fail-closed settings-signature guard rather than weakening it.
  - [x] At a finite cap, allow no additional tool side effects. If the forced wrap-up requests more
        tools, return deterministic budget-denied results and boundedly drain to final text, or
        explicitly interrupt/settle the SDK turn and restart a text-only wrap-up from committed
        history. Repeated noncompliance must terminate cleanly with accurate spend and a resumable
        session, never a dangling assistant tool call. With `0`, continue normally until another
        operator-selected/provider/code-owned budget or cancellation ends the run.
  - [x] Regress the observed sequence: a pre-d6 hunt reached 25 rounds, reported `turn hit the
        tool-step budget`, then the text-only assessment failed with `Mythos provider settings changed
        while tools were pending`. Simulate another tool request during wrap-up and repeated requests;
        assert zero post-cap side effects, no settings-change error, no dangling persisted call, clean
        resume, correct cost reconciliation, and a complete d9a diagnostic trail. Pin CLI/config
        precedence, `0`, large values, all entry points, batch-count semantics, and boundary displays;
        run all offline quality gates and no live model call before a capped operator acceptance hunt.
        *(Built 2026-11-20: the resolved 25/default, finite, large, and zero/unlimited tool-round
        budgets now flow through every unified full-tool construction path and are visible in plain,
        TUI, and JSONL startup state. Post-cap calls are deterministically denied without dispatch;
        Mythos interrupts and charges the paused SDK turn, clears pending handlers, and replays a
        tool-free wrap-up from the atomically persisted transcript. Operator cancellation uses the
        same clean-boundary handoff. The exact 25-round failure shape is covered with an offline fake
        sidecar, including repeated calls, zero later side effects, durable non-dangling history,
        assessment and continuation, cost reconciliation, and ordered d9a diagnostics. 514 library +
        35 binary + 38 Python bridge tests passed; release build, fmt, clippy `-D warnings`, help, and
        diff checks clean; no live model call.)*

  **7e-vi-d9c — shell-timeout diagnostics + process-tree cleanup — ✅ DONE
  (2026-11-20).** A live hunt's shell call requested a 280-second limit and settled as a timeout after
  280.003 seconds. Its redirected result artifacts were updated about 1.7 seconds later, the next
  call found no surviving worker, and Mythos recovered the saved output and completed normally. This
  was neither a bridge failure nor lost session state: the external command finished or terminated
  just beyond an overly tight model-selected deadline. It nevertheless exposed two harness gaps.
  - [x] Emit one privacy-safe per-call diagnostic result before the existing batch-settled boundary:
        opaque call id, tool name, `ok`/`error`/`blocked`, sanitized error kind (`timeout`, bad args,
        execution, policy, unknown tool), elapsed milliseconds, and configured timeout when relevant.
        Shell success may include exit/signal status. Never record commands, arguments, stdout/stderr,
        paths, hosts, or result text. Keep `tool_results_settled` as the exact batch barrier. The live
        incident currently appears only as `tool_batch` followed 280 seconds later by
        `tool_results_settled`, so diagnosis required joining the private persisted transcript.
  - [x] Run each shell invocation in its own process group. On timeout, terminate the whole group,
        allow one short bounded grace period, force-kill any survivors, and reap the direct child
        before returning. `kill_on_drop(true)` on the parent shell alone is insufficient evidence
        that grandchildren are gone; no descendant may continue mutating artifacts after Berserker
        reports the timeout.
  - [x] Preserve bounded partial stdout/stderr for the model-facing timeout result while keeping all
        payloads out of the default diagnostic journal. Make the concise operator line report the
        limit and elapsed time; retain full-fidelity session/log behavior under the existing output
        bounds and redaction chokepoints. A timeout remains a recoverable tool error, not a failed
        agent turn.
  - [x] Add deterministic tests for exact timeout metadata, concurrent batches with mixed outcomes,
        no diagnostic payload leakage, partial-output preservation, and a shell that forks a
        long-lived grandchild. Assert the descendant is gone, no post-timeout file write occurs, the
        child is reaped, the error reaches Mythos, and the next tool round continues. Run all offline
        quality gates and no live model call; the next long-command acceptance can ride the planned
        capped hunt.
        *(Built 2026-11-20: diagnostic schema v2 adds one flushed, payload-free `tool_result` row per
        call with an opaque id, sanitized name, typed outcome/error, elapsed/timeout milliseconds,
        and optional numeric exit/signal status before the exact batch barrier. Shell invocations now
        run in isolated process groups; timeout sends TERM, waits a 150ms grace, KILLs survivors,
        reaps the direct child, and has a cancellation-safe last-resort group guard. Bounded partial
        output reaches the model/session while the TUI keeps only the elapsed/limit summary and the
        journal receives none of it. Failed canonical tool messages now carry an internal error bit:
        Mythos maps it to SDK `is_error=true`, while the OpenAI wire serializer omits it. Deterministic
        regressions cover the original 280.003s/280s shape, mixed concurrent results, secret
        exclusion, partial output, a TERM-ignoring grandchild with no late write, direct-child reap,
        and Mythos recovery in the same turn. 530 library + 35 binary + 38 Python bridge tests passed;
        release build, fmt, clippy `-D warnings`, and diff checks clean; no live model call.)*

  **7e-vi-d9c-i - command-substitution redirect policy repair - ✅ DONE (2026-11-21).** A real hunt
  was stopped after 14 tool calls by `refused catastrophic write: protected device node under /dev`.
  The persisted call was harmless: `sz=$(stat ... 2>/dev/null)`. The best-effort shell-write parser
  kept the command-substitution closer and classified the target as the literal `/dev/null)`, which
  is not one of the allowed pseudo-devices. The privacy-safe journal correctly recorded only a
  policy-blocked shell result; the raw command was recovered from the persisted session transcript.
  The redirect extractor now removes unescaped trailing command/subshell closers for both attached
  and spaced redirects, while an escaped `\)` stays part of the filename. Regression coverage proves
  `/dev/null)` is allowed and `/dev/sda)` remains denied. Commit `ef7098a` is installed in
  `~/.local/bin/berserker`; 531 library + 35 binary tests, fmt, clippy `-D warnings`, and diff checks
  passed.

  **7e-vi-d9d - live in-flight Mythos cost estimate - ✅ DONE (2026-11-21).** The
  d8 context repair passed its live acceptance test: the footer's context numerator and percentage
  now move with each top-level Mythos response. The adjacent dollar value does not move at the same
  cadence. Journal run `00000000-0000-0000-0000-000000000001` recorded repeated authoritative
  `context` events as the active work context grew from 9,483 to 58,336 tokens, but every intermediate
  tool boundary had `usage_present=false` and `cost_present=false`. This matches the bridge code:
  `AssistantMessage.usage` currently produces only a context event, while aggregate usage and exact
  `total_cost_usd` are forwarded only from the final `ResultMessage`. The TUI's live-cost regression
  used a synthetic `UiEvent::Usage`, so it did not cover the real Mythos event path. The shipped
  `$exact +pending` fallback is honest but does not satisfy the operator's requirement for a dollar
  value that advances during a long tool chain.
  - [x] Add a privacy-safe sidecar event for each top-level `AssistantMessage` usage reading and emit
        it beside the existing context event. Preserve uncached input, output, cache reads, total cache
        creation, and the 5-minute/1-hour cache-write split. Do not add prompts, message text, tool
        payloads, selectors, or raw SDK data to the protocol or diagnostic journal.
  - [x] Give live response usage its own typed Rust event and accounting path. Accumulate it across
        Mythos tool pauses for display, but keep it separate from the final aggregate `Usage` event so
        agent totals, visible turn metadata, spend rows, cancellation handoff, and diagnostics never
        double-count. Reset it at exact settlement, provider restart, cancellation, or failure.
  - [x] Price the in-flight Mythos 5.2 reading with an explicitly approximate list-rate calculation
        and render a moving `~$...` total based on last settled exact spend plus the current pending
        estimate. The locally installed Claude Agent SDK 0.2.185 CLI prices Mythos/Fable 5.2 at
        $16/M uncached input, $80/M output, $20/M 5-minute cache writes, $32/M 1-hour cache writes,
        and $0.40/M cache reads. Exact SDK `total_cost_usd` remains authoritative and replaces the
        estimate at `ResultMessage`; unknown or managed pricing must remain visibly approximate and
        fall back to `+pending` when it cannot be priced.
  - [x] Preserve request-scope truth: internal assessment and compaction traffic remains charged and
        diagnosed but cannot overwrite the active work-context gauge or be attributed to the visible
        work turn's token line. Pin the behavior across tool continuations, exact reconciliation,
        provider restart, cancellation/settlement, and narrow footer clipping.
  - [x] Add Python protocol/runner tests using real `AssistantMessage` usage shapes, Rust bridge tests
        for cumulative live usage without final double-counting, and TUI tests proving the numeric
        estimate advances on the same response that advances context before exact settlement. Update
        d8's README/CLI-surface wording and run all offline quality gates. Live acceptance remains an
        operator-run capped hunt; implementation itself performs no paid smoke call.
  The implemented `response_usage` path is numeric-only and separately typed end to end. The footer
  accumulates its list-rate estimate across tool pauses, resets it on settlement/failure/cancellation,
  and atomically returns to the SDK's exact cumulative total. 538 library + 35 binary + 41 Python
  bridge tests passed; release build, fmt, clippy `-D warnings`, and diff checks are clean.

  **7e-vi-d9e - authoritative context split and visible-work timer - ✅ DONE
  (2026-11-22).** Live acceptance established that the moving context total and cost estimate are
  useful, but the footer still hid how much of the latest context was input versus generated output,
  and the spinner gave no sense of elapsed turn time.
  - [x] Extend each top-level sidecar `context` event with numeric-only `input_tokens` and
        `output_tokens` from the same `AssistantMessage.usage`. Input includes uncached input, cache
        reads, and cache creation; output is generated output; require their checked sum to equal
        `used`. Keep the split optional for legacy/provider estimates and discard malformed splits
        without discarding an otherwise valid total.
  - [x] Carry the optional split through the typed bridge, provider stream, event sink, diagnostics,
        saved Mythos chat, and TUI reducer. Replace it on every authoritative provider response while
        D9d's provisional pricing counters continue to accumulate independently across tool pauses.
        A fresh estimate or completed local fold clears stale split data. Internal assessment and
        compaction requests cannot overwrite the visible work reading.
  - [x] Render the operator-specified footer contract exactly as
        `ctx 47.6k (40.0k in / 7.6k out) . 4.8% . ~$1.05`, using one decimal for compact context
        counters and two decimals for dollars/cents. Missing split data omits only the parenthetical;
        exact SDK settlement remains authoritative and unprefixed.
  - [x] Track the active operator-visible turn with a monotonic clock and reuse the spinner redraw
        tick for `Working for 10m 11s` updates. The timer spans provider streaming, Rust tool
        execution, and tool continuations; stops on success, refusal, cancellation, or failure;
        resets for the next turn; and does not attach to hidden assessment/compaction calls. Hunt and
        loop labels remain visible.
  - [x] Add Python usage/cache arithmetic and event-shape coverage, defensive Rust bridge and
        journal validation, latest-split-versus-cumulative-cost reducer coverage, exact footer and
        missing-split fallbacks, and deterministic seconds/minutes/hours timer tests. Run every
        offline quality gate and no paid live model call; the operator's next hunt is acceptance.
  The split and provisional pricing paths remain independently typed: the former replaces per
  response, the latter accumulates until exact settlement. 543 library + 35 binary + 42 Python
  bridge tests passed; release build, fmt, clippy `-D warnings`, and diff checks are clean.

  **7e-vi-d9f - quote/heredoc-aware shell write-target detection - ✅ DONE
  (2026-11-24).** Live acceptance found a second false positive in the catastrophic-write floor.
  In diagnostic run `00000000-0000-0000-0000-000000000002`, session
  `00000000-0000-0000-0000-000000000003`, tool round 25 was rejected at 0 ms as a protected
  device write. The command was editing an in-workspace shell script from a Python heredoc; the
  only `/dev` text was inert source data inside
  `s.replace('... shift 3 2>/dev/null', '...')`. Its real destinations were
  `poc/case-01/probe.sh` and
  `poc/case-01/resp/01-get-matrix.txt`. The coarse parser split the raw command on
  shell punctuation without tracking quotes or heredoc boundaries, extracted the malformed token
  `/dev/null',`, and rejected it because `null',` is not an allowlisted pseudo-device. This is
  distinct from d9c's fixed `/dev/null)` command-substitution closer and must not be papered over by
  allowing arbitrary `/dev/null*` prefixes.
  - [x] Replace the raw delimiter/whitespace scan with a bounded shell lexical pass that tracks
        single quotes, double quotes, escapes, separators, redirections, command substitutions, and
        heredoc declarations/bodies. Redirect-looking bytes in inert quoted source or a data heredoc
        must not become write targets; active substitutions and actual redirects must remain visible.
  - [x] Preserve the catastrophic floor for real protected writes in every mode, including quoted
        targets such as `> '/dev/sda'` and `> "/etc/passwd"`. Keep exact harmless pseudo-devices,
        workspace paths, and `/tmp` usable. If a heredoc is fed to a shell interpreter (`sh`, `bash`,
        `zsh`, and equivalents), scan that nested shell program with a strict recursion/size bound so
        `bash <<'EOF' ... > /dev/sda ... EOF` cannot evade the floor.
  - [x] Preserve existing extraction for `cp`/`mv`/`install` destinations, `tee` outputs, `dd of=`,
        attached and spaced redirects, fd duplication, pipelines, and chained statements. Fail closed
        only for a confidently parsed protected target; ambiguous source text must not be mislabeled as
        a device write. Do not weaken the OS write sandbox or the slayer-independent catastrophic
        seatbelt.
  - [x] Add the exact persisted Python-heredoc command as a regression fixture plus a focused matrix:
        literal `/dev/null` in single/double-quoted source, punctuation after inert text, real quoted
        `/dev` and protected-system redirects, command substitutions, data heredocs, nested-shell
        heredocs, safe pseudo-devices, and ordinary workspace/`/tmp` writes. Assert both extracted
        targets and final `Allow`/`Ask`/`Deny` decisions.
  - [x] Update the policy documentation to describe the lexical boundary and remaining best-effort
        limits; run the complete offline Rust test suite, clippy `-D warnings`, formatting, release
        build, and diff checks. Install only after operator approval; the next real hunt is acceptance.
  The replacement lexer removes shell quoting before evaluating real redirect targets, treats quoted
  arguments and data-heredoc bodies as data, follows active command/backtick/process substitutions,
  and recursively checks bounded heredocs only when the final stdin heredoc is a shell program.
  Quoted `/dev` and system targets still hit the same mode-independent floor; exact pseudo-devices,
  workspace paths, and `/tmp` still pass. The exact persisted hunt command is pinned verbatim and now
  yields only its modeled `tee` destination instead of the inert Python string. README documents the
  remaining dynamic/unmodelled-command limit and Landlock boundary. 548 library + 35 binary + 42
  Python bridge tests passed; release build, fmt, all-target clippy `-D warnings`, and diff checks are
  clean. No live model call was performed.

  **7e-vi-d9g - Mythos authentication-expiry recovery and local `/login` interception - ✅ DONE
  (implemented 2026-11-26; committed 2026-11-27).** Live use hit an expired/invalid Claude Code Console credential in
  diagnostic run
  `00000000-0000-0000-0000-000000000004`, session
  `00000000-0000-0000-0000-000000000005`. The SDK connected and initialized, then returned
  `Not logged in · Please run /login` as an error result with zero tokens and `$0.00`. Berserker
  surfaced it as a generic Mythos stream error. Because `/login` is a Claude Code UI command but is
  not a Berserker command, the operator's next `/login` line was sent to Mythos as a normal user
  turn and failed identically. The correct external recovery is
  `claude auth login --console`, selecting the Console account/workspace with Mythos access; logging
  Claude Code into an ordinary subscription does not restore the stored Console route Berserker
  requires.
  - [x] In the Python sidecar, narrowly recognize sanitized SDK authentication failures (including
        the observed `Not logged in` / `Please run /login` result) and emit a stable
        `error_kind=auth_required`. Replace the vendor-UI instruction with a canonical,
        secret-free message that says to run `claude auth login --console` in another terminal and
        then retry. Preserve any authoritative usage/cost fields and the settled result boundary.
  - [x] Carry `auth_required` through the Rust bridge as a typed provider condition rather than a
        generic bridge/stream defect. Stop and discard the unusable sidecar cleanly. In an
        interactive TUI, end only the failed turn and return idle so the operator can reauthenticate
        externally and retry without abandoning the saved session. In `run`/`loop`/`hunt` and
        scheduled jobs, stop terminally without an automatic retry, assessment, continuation,
        settlement prompt, or additional model spend; persist and diagnose the authentication stop
        distinctly from refusal, cost cap, and ordinary provider failure.
  - [x] Add Berserker's own `/login` built-in to the interactive palette. It must be a local note,
        never a model turn: clear the input, make no provider call, add no user message/tool round,
        and explain that Berserker cannot perform Claude Code authentication. Show the exact external
        command and tell the operator the current TUI may remain open while login completes in
        another terminal. `/help` must list it.
  - [x] Do **not** treat `claude auth status` as a liveness gate. On the affected machine it reports
        `loggedIn: true` / `authMethod: api_key` even under Berserker's scrubbed environment while
        the actual Agent SDK turn rejects the credential; it establishes local credential presence,
        not server acceptance. Do not add a paid startup probe, read/export the stored key, restore
        `ANTHROPIC_API_KEY`, or weaken the sidecar environment allowlist. The real SDK result remains
        authoritative.
  - [x] Add Python tests for observed and non-auth SDK error results, canonical message redaction,
        zero/nonzero usage preservation, and `auth_required` protocol shape. Add Rust fake-sidecar
        tests for typed mapping, sidecar cleanup, no retries/follow-ups in autonomous modes, saved
        session recovery, and privacy-safe diagnostics. Add slash/TUI tests proving `/login` is
        handled locally with zero provider/transcript effects and unknown slash paths still pass
        through unchanged.
  - [x] Update Mythos setup/troubleshooting docs with expiry recovery, the Console-vs-subscription
        distinction, and the fact that `/login` inside Berserker is guidance rather than an embedded
        login flow. Run the complete offline Rust and Python suites, fmt, all-target clippy
        `-D warnings`, release build, and diff checks; make no paid live call. Install only after
        operator approval, then the next real hunt is acceptance.
  Implemented a secret-free `auth_required` protocol/provider/session stop, clean sidecar disposal,
  accounting-preserving interactive recovery, autonomous follow-up suppression, and local `/login`
  guidance in both palettes and the plain REPL. A saved Mythos chat can be retried in place after
  external Console login without committing the failed exchange. 557 library + 35 binary + 46
  Python bridge tests passed; fmt, all-target clippy `-D warnings`, release build, and diff checks
  are clean. No live or paid model call was performed during implementation.

  **7e-vi-d9h - repeatable isolated Mythos credential refresh - ✅ DONE (committed as `5b94861`,
  installed, 2026-11-27).** D9g correctly
  turns the SDK's logged-out response into a recoverable typed stop, but its recovery text assumed
  that `claude auth login --console` and Berserker read the same Claude profile. The operator's
  `bsk-mythos` launcher deliberately sets
  `CLAUDE_CONFIG_DIR=~/.config/berserker/claude-mythos`, so a fresh Console key in the default
  `~/.claude.json` does not replace the expired isolated copy.
  - [x] Add an installed `bsk-mythos-auth` helper. By default it runs the Console login against the
        default Claude profile and then copies the refreshed state into Berserker's isolated Mythos
        profile; `--copy-only` handles an already-completed login.
  - [x] Fail closed unless the source is valid JSON with a non-empty `primaryApiKey`. Back up the
        old isolated state, copy atomically with mode `0600`, keep directories private, and never
        print or log credential material.
  - [x] Update `/login`, TUI/plain stop messages, and setup docs to distinguish direct same-profile
        login from isolated-profile refresh. Keep the provider protocol's auth classification and
        no-retry behavior unchanged.
  - [x] Verify successful refresh, stale-state backup, invalid/subscription-only source refusal,
        installed layout, shell syntax, Rust/Python regressions, formatting, lint, and diff hygiene.
  The helper refreshed the operator's real isolated profile from the newly rotated default-profile
  Console state and verified equality without printing either key; no model request was made. Its
  integration test proves atomic replacement, `0600` mode, backup preservation, and fail-closed
  refusal without destination mutation. 557 library + 35 binary + 46 Python bridge tests passed;
  helper syntax/integration, fmt, all-target clippy `-D warnings`, and diff checks are clean.

  **7e-vi-d9i - `/skills` navigable TUI browser - ✅ DONE (committed as `5b94861`, installed,
  2026-11-27).** Live acceptance found
  that loaded skills are discoverable, but submitting `/skills` renders the full catalog as local
  conversation notes. The general `/` autocomplete popup exists, yet `/skills` does not enter it,
  and its fixed first-eight-row renderer can let a selection move beyond the visible window.
  - [x] Replace the `/skills` text-note outcome with an explicit skills-browser outcome. In the TUI,
        open a skills-only popup without adding a conversation/user/model turn or spending tokens.
        If no skills are loaded, retain the local configuration warning.
  - [x] Reuse the existing palette controls: typing filters skill names, Up/Down wraps, Enter invokes
        the selected skill through the existing steering path, Tab completes, and Escape dismisses.
        Preserve the ordinary `/` all-commands palette unchanged.
  - [x] Add a selection-following viewport so every loaded skill remains visible while navigating;
        show above/below counts and a distinct `skills` popup title.
  - [x] Pin open/filter/invoke/dismiss/no-skills behavior and a >8-skill scrolling frame in tests;
        update the CLI docs, run full Rust/Python/helper regressions, fmt, clippy, release/install,
        and diff checks without a live model call.
  `/skills` now enters a skills-only palette scope without touching the timeline or model context;
  empty-filter Enter invokes the highlighted skill, typed text filters, no-match Enter stays local,
  and dismiss/invoke restores the ordinary all-command scope. The eight-row viewport follows the
  selection and reports counts above/below. 561 library + 35 binary + 46 Python bridge tests and the
  auth-helper integration test passed; fmt, all-target clippy `-D warnings`, release install, binary
  checksum verification, and diff checks are clean. No live or paid model call was made.

  **7e-vi-d9j - truthful live context/I/O accounting and SDK-response deduplication - ✅ DONE
  (committed as `5b94861`, installed, 2026-11-27).** Live acceptance in diagnostic run
  `00000000-0000-0000-0000-000000000006`, session
  `00000000-0000-0000-0000-000000000007`, showed a stable/rising context total beside an
  apparently random output count: for example, successive top-level Mythos responses reported
  `28 -> 3 -> 2 -> 7` output tokens while the provider-measured context reached `113234` tokens.
  The arithmetic is valid for one API response, but the footer contract is not: an
  `AssistantMessage.usage.output_tokens` value is the latest response's generated output, not a
  cumulative partition of the live context. On the next tool continuation, earlier model output is
  part of the new prompt, so the value legitimately resets. The same journal also contains repeated
  identical context/response-usage frames within one tool round; blindly accumulating every frame
  can temporarily overstate the provisional live cost until the authoritative result settles it.
  - [x] Give each top-level SDK assistant response a stable internal identity, preferring
        `message_id` and then `uuid`. Emit context and provisional response usage at most once per
        identity. Bound/reset the deduplication state at the SDK-turn/session lifecycle boundaries,
        never deduplicate merely because two distinct responses have equal numeric usage, and expose
        only an opaque identity fingerprint in privacy-safe diagnostics if one is needed for proof.
  - [x] Separate two different measurements in the footer. Keep `ctx N . P%` as the latest
        provider-measured context occupancy. Replace the misleading context parenthetical with a
        monotonic, explicitly labeled visible-turn counter, e.g.
        `ctx 113.2k . 11.3% . turn I/O 1.42m in / 317 out . ~$1.05`. The live I/O count sums only
        unique top-level responses; it is API traffic for the visible turn, not a claimed historical
        composition of the context window.
  - [x] Reconcile the provisional turn I/O atomically to authoritative `ResultMessage.usage` at
        settlement, retain the settled value while idle, and reset it at the next visible turn.
        Provider restart, cancellation, refusal, authentication failure, and compaction must have
        explicit reset/retention rules. Internal assessment/compaction calls must remain accounted
        and diagnosed without overwriting visible-work context or I/O.
  - [x] Preserve D9d's exact provider-cost settlement while eliminating duplicate provisional cost
        accumulation. Add Python fixtures with duplicate same-ID messages and distinct equal-usage
        messages; Rust bridge/TUI tests for tool-continuation monotonicity, context decreases after
        compaction, exact settlement, cancellation/restart, narrow-footer clipping, and diagnostic
        privacy; then update the bridge/CLI docs and run every offline quality gate. No paid smoke
        call during implementation; the operator's next hunt is acceptance.
  The sidecar now suppresses repeated top-level SDK response envelopes with a bounded, turn-local
  identity cache (`message_id`, then `uuid`, with object identity only for legacy objects); numeric
  equality never deduplicates distinct responses, and no identity crosses the private process
  boundary. The TUI renders latest occupancy separately from cumulative `turn I/O`; unique response
  counters grow across tool pauses, final provider usage replaces them atomically, the settled value
  remains visible while idle, and the next visible turn resets it. Hidden assessment/compaction
  response usage has a distinct cost-only sink path, saved-chat cancellation forwards its settled
  usage, and refusal/authentication/compaction/restart lifecycles are pinned without weakening exact
  cost settlement. 562 library + 35 binary + 50 Python bridge tests and the auth-helper integration
  test passed; fmt, all-target clippy `-D warnings`, release build, and diff checks are clean. No
  live or paid model call was performed.

  **7e-vi-d9k - command-scoped catastrophic-`rm` guard and visible blocked-command context - ✅ DONE
  (committed as `5b94861`, installed, 2026-11-27).** The same live run produced a policy refusal at tool round 29,
  call fingerprint `sha256:1b6d364beb8c47f9`: `recursive force-remove of a root/home path`. The
  persisted shell call actually began
  `cd /tmp/rns-fix && rm -rf new-all && ./runall.sh ...`; its deletion target resolves under `/tmp`
  and is benign. The current `catastrophic()` implementation whitespace-splits the entire compound
  script and independently asks whether *any* token is `rm`, *any* option is recursive+force, and
  *any* token is a protected root. Ninety-six whitespace tokens after `rm`, a quoted informational
  `echo` contains a standalone `/`; the global scan combines that inert slash with the earlier
  `rm -rf` and invents a destructive command. The default diagnostic journal correctly omits raw
  tool arguments, but the live refusal also omits them, forcing the operator to recover the call
  from the saved session manually.
  - [x] Replace the global whitespace scan for destructive `rm` with a command-scoped pass over the
        quote/heredoc/substitution-aware shell lexer introduced by D9f. Inspect only the executable,
        options, and operands belonging to one active lexical command; quoted `echo`/printf/source
        data and tokens in later commands cannot satisfy an earlier command's predicates. Follow
        active command/process substitutions and shell-program heredocs within the existing strict
        recursion/size bounds.
  - [x] Preserve the catastrophic floor for genuine forms such as `rm -rf /`, `rm -fr /*`,
        `rm --recursive --force /home`, quoted protected operands, `--` option termination, and
        supported `sudo`/`env`/`command` wrappers. Relative scratch targets such as `new-all` must
        remain allowed regardless of unrelated `/`, `~`, `$HOME`, `/root`, or `/home` text elsewhere
        in the compound script. Keep slayer unable to override a real catastrophic match.
  - [x] Carry a shell-specific, bounded single-line command preview alongside a policy denial to
        operator-facing TUI and plain output, for example
        `command: cd /tmp/rns-fix && rm -rf new-all && ...`. Associate it directly with the blocked
        call so concurrent batches cannot show another invocation's arguments. Apply the existing
        redaction chokepoint before display, keep safety blocks visible under `--no-tools`, elide long
        commands deterministically, and do not add raw arguments to the privacy-safe diagnostic
        journal or unnecessarily echo them back to the model.
  - [x] Pin the exact persisted command as a regression plus a matrix of inert quoted/path text,
        separate command segments, nested active shell programs, true protected deletions, wrappers,
        malformed input, redaction, truncation, plain/TUI rendering, and parallel-call association.
        Update safety/debugging docs and run full Rust/Python/helper tests, fmt, clippy
        `-D warnings`, release build, and diff hygiene. No command from the captured hunt is to be
        executed by the regression; it is parser input only.
  The catastrophic program pass now shares D9f's bounded recursive lexer with shell write-target
  detection and evaluates each active command independently, including supported wrappers,
  substitutions, and shell-program heredocs. The captured `rm -rf new-all` call is parser-only test
  data and clears policy; genuine root/home deletions still fail in default and slayer modes. A
  structured blocked-shell event binds the raw command to its own call, while TUI/plain renderers
  redact before producing a 240-character single-line preview that remains visible under
  `--no-tools`; model errors, diagnostic journals, and duplicate human-log block lines remain
  payload-free. 569 library + 36 binary + 50 Python bridge tests and the auth-helper integration
  test passed; fmt, all-target clippy `-D warnings`, release build, shell syntax, and diff checks are
  clean. No captured command, live hunt, or paid model call was executed.

  **7e-vi-d9l - cwd-aware shell write-target authorization - ✅ COMPLETE
  (2026-11-28; live acceptance pending).** Live acceptance found another shell-policy false positive in
  diagnostic run `00000000-0000-0000-0000-000000000008`, session
  `00000000-0000-0000-0000-000000000009`, correlation
  `00000000-0000-0000-0000-00000000000a`, tool round 30, call fingerprint
  `sha256:0000000000000000`. The journal recorded a policy block in 0 ms, before the shell or
  Landlock child ran. The persisted call began by changing directory to
  `/home/alice/engagements/acme/poc/case-02/repo-audit`, then ran
  `gh api ... > tree.json 2>../gh.err` (and a second equivalent redirect later in the compound
  command). The shell would resolve that stderr target to
  ` .../acme/poc/case-02/gh.err`, inside the workspace. The policy instead reported
  `/home/alice/engagements/gh.err`, outside the workspace.

  Root cause at failure time: D9f/D9k's lexer correctly recognized `../gh.err` as a real redirect,
  but `ShellAnalysis` stored only the raw target string. `EngagementPolicy::authorize` subsequently
  resolved every relative shell target against the original `workspace_root`; it carried no shell
  current-directory state and did not account for an earlier active `cd`. The same mistake was
  silent for `tree.json`/`commits.json` because their incorrectly inferred paths still happened to
  be inside the workspace; `../gh.err` crossed the false boundary. The model's next message called
  this a "sloppy relative path," but the path was valid and the guard was wrong. The displayed
  `operator did not approve` wording also did not represent a human rejection: in the TUI an
  `Ask` is automatically declined by `DenyingApprover`, then formatted that way by the agent.

  This defect is bidirectional, so the repair is safety-relevant rather than a one-case allowlist:
  `cd /outside && echo x > relative-file` was pre-resolved as
  `<workspace>/relative-file` and could be falsely allowed by the parser. Landlock is available on
  the operator's Linux host and remains the definitive default-mode boundary, so it would deny the
  real syscall; however, the Landlock-unavailable fallback could miss the escape. The same cwd
  blindness could hide a statically obvious protected target from the slayer-independent
  catastrophic floor (for example, a literal `cd /etc` followed by `> passwd`). Do not fix this by
  broadly allowing `..`, by teaching the model a workaround, or by weakening the kernel sandbox.
  Before this repair, an absolute in-workspace redirect path was the reliable workaround.

  Implementation plan (operator approved 2026-11-28):
  - [x] Refactor extracted shell writes from bare strings into targets carrying the shell cwd/scope
        known at the point of the redirect or writer command. Track statically resolvable active
        `cd` builtins (absolute and relative operands, `--`) from the real starting workdir; preserve
        cwd isolation across subshells, pipelines, command/process substitutions, and nested
        shell-program heredocs. Do not execute or filesystem-probe a captured hunt command during
        policy analysis.
  - [x] Model control flow conservatively. A successful `cd X && write` uses `X`; `;`, `||`, failed
        or conditional changes, and multiple possible paths must retain every reachable cwd (or an
        explicit unknown state). A relative target may silently pass only when every statically
        reachable resolution has the required policy outcome. Absolute targets keep their existing
        behavior.
  - [x] Define the unknown-cwd boundary without weakening enforcement: with active default-mode
        Landlock, ambiguous ordinary relative writes may defer to the kernel boundary; where
        Landlock is unavailable, ambiguity that could leave the writable area must `Ask`/pivot.
        Slayer still permits ordinary out-of-area writes but must retain the catastrophic floor for
        every statically resolvable cwd/target pair. Keep genuinely dynamic shell construction
        explicitly documented as best-effort rather than pretending the lexer is a full evaluator.
  - [x] Pin the exact persisted command as parser-only regression data and require `Allow`, with
        `tree.json` resolving under `repo-audit` and `../gh.err` under `case-02`. Add the
        mirrored safety cases: `cd` outside + relative redirect, `cd /etc` + relative protected
        target in default and slayer modes, relative chained `cd`, failed/conditional `cd`,
        subshell/pipeline cwd isolation, and absolute redirects. Confirm that no test invokes `gh`
        or sends network traffic.
  - [x] Keep the privacy-safe journal payload-free and preserve D9k's per-call redacted command
        preview. Separately make the human-facing auto-denial truthful (for example, "approval not
        available in this mode") without changing the model-facing policy result or adding tool
        arguments to diagnostics.
  - [x] Update README/ROADMAP safety wording for cwd-aware resolution and the remaining dynamic
        boundary; run the full Rust/Python/helper suites, fmt, all-target clippy `-D warnings`,
        release build, shell syntax, and diff hygiene. No paid model call or live hunt during
        implementation; the operator's next real hunt is acceptance.

  `ShellAnalysis` now binds every redirect/writer target to a bounded set of cwd states and carries
  those states through literal `cd` (including relative operands and `--`), `&&`/`||`/sequence
  control flow, and isolated pipeline/subshell/substitution/interpreter-heredoc scopes. Successful,
  failed, conditional, and unknown cwd paths remain distinct; all statically resolvable targets are
  evaluated and `Deny` outranks `Ask`, so an earlier ordinary escape cannot mask a later protected
  path. Ordinary ambiguity defers only when the exact shell tool was configured with Landlock; the
  no-Landlock fallback asks without remembering a fabricated path, slayer keeps its ordinary-write
  posture, and the catastrophic floor still evaluates every known/conditional path. A configured
  shell now also fails closed if Landlock disappears between startup and dispatch.

  The exact persisted D9l command is parser-only regression data: under the reported active-Landlock
  posture it allows, with `tree.json` under `repo-audit` and `../gh.err` under `case-02`; its
  real later `cd`-failure branch still asks on the parser-only fallback. Mirrored tests cover an
  outside cwd, `/etc` in default/slayer, a protected conditional branch, relative chained `cd`,
  `||`/`;`, dynamic cwd with and without Landlock, pipeline/subshell/command/process/heredoc
  isolation, and absolute redirects. `DenyingApprover` now truthfully reports `approval not
  available in this mode`; an actual human decline retains `operator did not approve`. The full
  574-library + 36-binary Rust suite, 50 Python bridge tests, auth-helper integration, fmt,
  all-target clippy `-D warnings`, release build, shell syntax, and diff hygiene are green. No
  captured command, `gh` call, filesystem probe, paid model call, or live hunt was executed.

- **`/goal` — interactive hunt from the TUI — ✅ DONE (uncommitted, 2026-10-29; 369 lib + 12
  bin green).** A `/goal <text>` slash command flips the live interactive TUI session into
  **goal-driven hunt mode**, reusing the shipped `hunt --goal` engine (the code-owned
  `StopEngine` + dedicated assessment call + settlement, Slice 5b/5b-ii) — no relaunch.
  `slash.rs`: `/goal` builtin + `SlashOutcome::StartGoal(String)` (bare `/goal` → a usage
  Note). `tui.rs`: `PaletteRun::StartGoal`; the idle handler makes `auto` mutable and, on
  StartGoal, sets `AutoConfig{budget: Budget::default() (unbounded — Ctrl-C/Esc stops; 10k
  hard cap backstops), interval: None, hunt: true}`, flips `auto_active`/`app.auto`/`app.hunt`,
  resets `tracker`/`engine`/`prev_banked`/`hunt_settle_hit`, seeds the goal as a user turn, and
  runs; the existing hunt branch drives it, and loop-end resets `app.hunt=false` → back to
  interactive. `autonomy::goal_seed(goal)` carries the goal + the outward-action doctrine as the
  injected turn (**no agent rebuild** — so the `park` tool isn't present in a `/goal` hunt, which
  is fine with the operator at the TUI). +3 tests. Live hunt is operator-run.
- **`/schedule` + a cron-style scheduler (opencode parity; operator note 2026-10-29).** Run
  a hunt/loop on a recurring schedule — a `berserker schedule` subcommand + a `/schedule`
  slash command, backed by a `schedules` SQLite table and a timer/daemon that spawns runs
  (shape analogous to Claude Code's CronCreate / CronList / CronDelete). A real new
  subsystem (persistence + a scheduler loop + run spawning + overlap/missed-tick policy) —
  Phase 7 capability, not a quick slice. Pairs with full-auto research + the 5g operator
  channel (schedule → hunt → Telegram notify).

  **Slice 7c — `/schedule` scheduler. COMPLETE 2026-11-01 (7c-i…7c-iv; uncommitted; 426 lib +
  13 bin green, clippy `-D` + fmt clean). Decisions
  (operator 2026-11-01, AskUserQuestion): a foreground `berserker schedule run` daemon (no
  OS detaching in v1); the `/schedule` TUI slash does full add/list/rm; a job may launch
  `hunt`, `loop`, or `run`.** Build order is one-shot (`at`) first — the smallest shippable
  slice, no cron parser — then interval, then cron. Each sub-slice is green and runnable.

  Design (locked to the code as it stands, verbatim integration points below):
  - New `schedules` table in `session.rs` `SCHEMA` (`IF NOT EXISTS`, like `digests`/`parked`
    at `session.rs:48-71`): `id TEXT PK, kind TEXT ('once'|'interval'|'cron'), spec TEXT
    NULL (interval secs / cron expr), command TEXT ('hunt'|'loop'|'run'), payload TEXT
    (goal/task), args TEXT (JSON: budget quartet + inner interval), run_at TEXT (RFC3339
    UTC), status TEXT ('pending'|'running'|'done'|'failed'|'canceled'), created TEXT,
    last_run TEXT NULL, last_session_id TEXT NULL`. No FK on `last_session_id` (a schedule
    outlives the session it spawns). Index `(status, run_at)`. RFC3339 UTC sorts
    lexicographically, so `status='pending' AND run_at <= :now ORDER BY run_at` selects due
    jobs (reuse `now_rfc3339()`, `session.rs:885`).
  - Fail-safe parses (safety — a corrupt row must never trigger an unwanted paid run):
    unknown `status` → `Canceled` (inert), unknown `kind` → `Once` (fires at most once).
    `as_str`/`parse` in the `ParkedStatus`/`Severity` idiom (`session.rs:160-167`).
  - Per-job state = {command, payload, budget, inner interval}. Process-global posture
    (redaction, slayer, model, telegram, log) is inherited from the `berserker … schedule
    run` invocation's `Config`: fired jobs call the existing `run_hunt` (`main.rs:1658`),
    `run_loop` (`main.rs:1275`), or `run_agent` (`main.rs:612`) with the daemon's `&cfg`. A
    fired job is a normal autonomy run — every §4 gate applies unchanged (write-confinement
    unless the daemon ran `--slayer`, outward PARK, redaction, injection). The scheduler
    adds no bypass.
  - Overlap / missed-tick: fire due jobs **one at a time** (sequential — a long job blocks
    the tick; due jobs queue and fire after). Overdue `pending` jobs fire late on the next
    tick (catch-up). Fired jobs run **headless** (TUI forced off) even though the daemon
    process is foreground.
  - Pure, clock-injected helpers for tests (no key, like `Tracker::hit_at` at
    `autonomy.rs:219`): `parse_when(s, now)` (`+30m`/`+2h`/`+1d` via `parse_duration`, else
    RFC3339 absolute → UTC `run_at`); `next_run(kind, spec, last)` (once → `None`; interval
    → `last + secs`; cron → from the expr); the due-filter.

  **Slice 7c-i — one-shot core (table + `berserker schedule` subcommand + the foreground
  daemon).** Runnable: `berserker schedule add --at +1m --hunt "…"` then `berserker
  schedule run` fires it once, creating a persisted session, and marks it `done`.
  - [x] `session.rs`: the `schedules` table in `SCHEMA`; a `Schedule` struct +
        `ScheduleKind`/`ScheduleStatus` enums (fail-safe parse — unknown kind → `Once`,
        unknown status → `Canceled`/inert); Store methods `add_schedule`, `list_schedules`,
        `list_due_schedules(now)`, `get_schedule`, `set_schedule_status`,
        `mark_schedule_fired(id, last_run, session_id, next_status, next_run_at)`,
        `delete_schedule` — the `parked` idiom. New lib module `src/schedule.rs` for the
        pure clock-injected logic: `parse_when`, `next_run`, `to_rfc3339_utc` (fixed-width
        UTC so the due-check `run_at <= now` is chronological), `build_once`, `ScheduleArgs`.
  - [x] `cli.rs`: `Commands::Schedule { action: ScheduleCmd }` + the nested `ScheduleCmd`
        (`Add { at, one of --hunt/--loop/--run, interval, max_iterations, max_wall,
        deadline }`, `List`, `Rm { id }`, `Run { tick }` default 30). `banner_wanted`
        excludes it; it is non-TUI.
  - [x] `main.rs`: dispatch arm → `schedule_add` / `print_schedules` / `schedule_rm`
        (**offline**, no key) + `run_schedule_daemon` (the tick loop: `select!` over
        `sleep(tick)` vs `ctrl_c`, fire due jobs one at a time via `fire_job` →
        `run_hunt`/`run_loop`/`run_agent` headless with the daemon's `&cfg`, then
        `mark_schedule_fired`; once → `done`). `fire_job` captures the spawned session id
        (directly for `run`, by a before/after `list_sessions` diff for `hunt`/`loop`).
  - [x] Tests: `parse_when`/`next_run`/`to_rfc3339_utc`/`build_once`/`ScheduleArgs`
        (`schedule.rs`); Store round-trip + `list_due_schedules` status+time boundary +
        `mark_schedule_fired` + fail-safe enums (`session.rs`). Offline CLI smoke verified
        (add/list/rm + the error paths); the live daemon fire is operator-run.

  **Slice 7c-ii — `/schedule` TUI slash (full add/list/rm). DONE.** Runnable: `/schedule
  list`, `/schedule add +2h hunt "…"`, `/schedule rm <id>` in an interactive TUI session.
  - [x] `slash.rs`: `("schedule", …)` in `BUILTINS`; pure `parse_schedule(args)` →
        `ScheduleRequest{ List | Rm(id) | Add(ScheduleAdd) }` (bad input → `Err(usage)` →
        a `Note`); new `SlashOutcome::Schedule(ScheduleRequest)`.
  - [x] `tui.rs`: `PaletteRun::Schedule(req)` + the palette-run arm calls
        `run_schedule_request(store, req)` (shares `schedule::build_once` with the
        subcommand, one-shot only from the TUI) and notes each result line; a `Store`
        is threaded into `TuiConfig.schedule_store` (global — `main` passes `open_store().ok()`
        even for a non-persisted bare session).
  - [x] Tests: `parse_schedule` + dispatch routing (`slash.rs`); `palette_run` →
        `Schedule`, and `run_schedule_request` add/list/rm against an in-memory store (`tui.rs`).

  **Slice 7c-iii — interval recurrence. DONE 2026-11-01.** `kind='interval'`, `spec`=secs;
  the daemon's `fire_due_job` already re-arms via `next_run` (built in 7c-i), so this slice
  is the *creation* path: a `--every <DUR>` flag on `schedule add`.
  - [x] `schedule.rs`: generalize `build_once` → `build_schedule(id, at: Option, every_secs:
        Option<u64>, …)` — `--at` only ⇒ one-shot; `--every` only ⇒ interval, first fire
        `now + every`; both ⇒ interval anchored at `--at`; neither ⇒ `Err`. `build_once` is
        now a thin wrapper (the TUI stays one-shot).
  - [x] `cli.rs`: `--at` is now optional; new `--every <DUR>` (the `--max-wall` grammar).
        `main.rs` `schedule_add` parses `--every` offline → secs → `build_schedule`, and the
        add confirmation + `schedule list`/TUI list show the recurrence (`every Ns`).
  - [x] Tests: `build_schedule` interval/anchored/neither/zero (`schedule.rs`);
        `mark_schedule_fired` interval re-arm keeps it `pending` + advances `run_at`
        (`session.rs`). Offline CLI smoke verified (`--every`, `--at`+`--every`, errors). The
        live interval re-fire is operator-run.

  **Slice 7c-iv — cron recurrence. DONE 2026-11-01.** Decision (operator, AskUserQuestion):
  **hand-roll** — chrono (which every cron crate pulls) is not in the tree, so a crate adds a
  second datetime stack for one branch, against CLAUDE.md §6; realistic need is a 5-field
  minute-granular schedule (sub-minute is `--every`'s job).
  - [x] `schedule.rs`: `CronSchedule` + `parse_cron` (5 fields, each `* N N-M N,M */S N-M/S
        N/S`; dow `0-6` with `7`=Sun; `@hourly/@daily/@weekly/@monthly/@yearly` nicknames;
        numeric-only, no JAN/MON names) + `CronSchedule::next_after` (minute-step "next match
        after", **UTC**, 5-year cap → `None` for impossible dates like Feb 30) + the standard
        day-of-month/day-of-week OR rule. `next_run`'s cron branch re-parses the stored spec
        and advances; `build_schedule` gains a `cron` path (exclusive with `--at`/`--every`).
  - [x] `cli.rs`/`main.rs`: `--cron <EXPR>` on `schedule add` (validated offline — a bad or
        never-matching expr fails at add, no key); `schedule list` + TUI list show `cron <expr>`.
        The 8-arg `build_schedule` bundles the `--at`/`--every`/`--cron` trio into a `Trigger`
        struct (the `HuntOpts`/`LoopOpts` convention) to stay under clippy's arg bar.
  - [x] Tests: `parse_cron` fields/ranges/steps/nicknames/errors; `next_after` daily/weekday/
        step/dom-dow-OR/impossible-date; `next_run` cron branch; `build_schedule` cron +
        exclusivity. Offline CLI smoke verified (`--cron`, `@daily`, and the error paths). The
        live cron re-fire is operator-run.

  `berserker schedule run` makes **live paid autonomous calls → operator-run only**;
  `add`/`list`/`rm` are offline.
- **`/compact` — manual, on-demand compaction (operator note 2026-10-29; a big one).**
  Compaction already exists but is **automatic only**: inside `Agent::run`, when
  `budget.is_due(used)` (`used ≥ min(ceiling, compact_at)`) it folds the settled prefix into a
  digest via `COMPACTION_INSTRUCTION`, persists it to the `digests` table, and re-anchors the
  budget (tier-1 mechanical trim is the fallback; `[compacted]` is surfaced). **Missing: a
  manual trigger** so the operator can fold *now*, below threshold — free up context before a
  big step, or recover from a context-pressure stall — à la Claude Code / Codex / opencode (all
  three ship a manual `/compact`). **NOT a tool call today** — the fold is harness-internal, so
  (as the operator hit with Claude) you cannot prompt the model to compact. **Design (operator
  2026-10-29): three surfaces over one `Agent::compact_now`, so compaction is also *promptable*
  and *remote*:**
  - Extract the inline fold in `Agent::run` into `Agent::compact_now(&mut messages) -> report`
    (force a fold regardless of `is_due`, persist the digest, re-anchor, report tokens
    before→after). The loop honors a **compact-requested flag** at its existing compaction
    checkpoint (in addition to `is_due`).
  - **`/compact` slash command** — operator-direct in the TUI (runs `compact_now` at the turn
    boundary; surfaces `[compacted] N→M tok`).
  - **`compact` tool** — model-callable. Tools can't mutate the conversation (`ToolCtx` + a
    string result, no `&mut messages`), which is *why this is clean*: the tool **sets the
    compact-requested flag** (shared `Arc<AtomicBool>`, like `RateDial`) and returns "scheduled";
    the harness folds at the next turn boundary — never mid-turn. This makes compaction
    promptable, incl. **remotely over Telegram** (an inbound "compact our chat" injects as a turn
    → the model calls the tool → fold at boundary → `tg_notify` the result).
  - **`context_usage` tool** — read-only; the model can't see its own context % today (the
    `[context]` line goes to the display, not the model), so this returns `used / window (pct)`
    (via a shared `Arc<AtomicU64>` last-used the loop updates). Lets the agent answer "how much
    context have we used?" on request — e.g. over Telegram, the operator's stated flow:
    *how much context?* → `context_usage` → reply 73% → *compact it* → `compact` → ~20%.
  Medium-plus effort — reuses the fold machinery + digest store; the work is the
  refactor-to-callable + the shared flags + two tools + the slash/TUI wiring + surfacing. The
  fold needs a live LLM call (the summary). Candidate to **pull forward** — high-value for long
  interactive/hunt sessions. (The auto-compaction `compact_at` threshold is already
  `--compact-at` / `[provider].compact_at`.)

  **Slice 7a — `/compact` ✅ DONE 2026-10-31 (operator-verified live). Threading decision
  (A):** fold state becomes shared interior-mutable state on `Agent`
  (`Arc<Mutex<FoldState{covers, digest, digest_tokens}>>`, the `RateDial` pattern) that both
  `run` and `compact_now` read and write. Today `run` takes `&self` and rebuilds fold state
  locally each call from `self.fold_covers`/`self.fold_digest` (set once at build), and the TUI
  holds `&agent`, so an internal fold never threads to the next turn — turn 2 re-sends the raw
  prefix and re-folds from scratch (the persisted digest is only reused on *resume*). Approach A
  gives the manual trigger a place to put its anchor **and** fixes that re-fold-every-turn waste.
  Two vertical slices, each green:

  - **Slice 7a-i — core + `/compact` (operator-direct, immediate).**
    - [x] `Agent`: `Arc<Mutex<FoldState>>` seeded by `with_fold`; `run` reads/writes it instead of
          the `self.fold_*` locals (internal folds now thread across turns in one process).
    - [x] Extract the inline fold (`agent.rs` ~457–483) into `compact_now(&self, &mut Vec<Message>,
          &mut dyn EventSink) -> FoldReport` — force `try_fold` regardless of `is_due`, persist via
          `recorder.on_digest`, update the shared state, emit `on_compaction`, return tokens
          before→after + folded count (or a "nothing to fold" report).
    - [x] `compact_requested: Arc<AtomicBool>`; the `run` compaction checkpoint force-folds when
          set, **outside** the `is_active()` guard so it works even on an unknown window.
    - [x] `/compact` built-in in `slash.rs` + `SlashOutcome::Compact`; TUI `PaletteRun::Compact`
          runs `compact_now` at the turn boundary and surfaces `[compacted] N→M tok`.
    - [x] Tests: `compact_now` fold + no-op; flag honored in `run`; fold threads turn→turn; slash
          dispatch. Runnable: `/compact` in a live interactive/hunt TUI session.
  - **Slice 7a-ii — `compact` tool + `context_usage` tool (promptable / remote).**
    - [x] `compact` tool sets the `Arc<AtomicBool>` and returns "scheduled" (tools can't mutate the
          conversation, so the loop folds at the next boundary; mirrors `SetRateTool`).
    - [x] `context_usage` tool: reads a shared `Arc<AtomicU64>` last-used (updated in `run`'s
          `on_context`) + the window → `used / window (pct)` (the model can't see the display-only
          `[context]` line today).
    - [x] Both registered in `build_agent` (all agentic modes). Tests: flag set/return, usage math,
          flag honored. Runnable: prompt "compact" / "how much context", including over Telegram
          (the operator's *how much? → compact it* flow).

  - **Slice 7a-iii: queue typed follow-ups during manual compaction [DONE 2026-12-25].**
    - [x] Let the `/compact` wait loop feed ordinary edit and paste events into the visible message
          editor. Plain Enter snapshots a non-empty draft into a FIFO while the immutable fold keeps
          running; a partial unsubmitted draft remains in the editor afterward.
    - [x] Drain queued follow-ups one turn at a time, in order, immediately after compaction finishes
          or is canceled. Reuse the normal submit path so display, logging, persistence, redaction,
          paste capsules, and sent-message history retain their existing semantics.
    - [x] Preserve Ctrl-C/Esc cancellation and PgUp/PgDn scrolling. Show only the queue count in the
          transient compaction notice, never queued text.
    - [x] Add regressions for editing, multiline continuation, FIFO queuing, cancellation, large
          paste fidelity, and the compacting queue-count surface. Green: 600 library + 37 binary
          tests, all-target clippy with warnings denied, formatting, release build, and installed
          artifact hash verification.

- **Telegram channel model (cursor reads):** move relay reads from destructive drain to
  **cursor/`after_id`** reads so a `global` message can reach *all* agents (broadcast)
  and one agent can read/write *multiple* channels — obsoletes the drain + 5g-iv
  discard-stale path. Cross-repo (relay + berserker), but small (ids + append-only
  archive already exist). Full write-up: `docs/design-telegram-channel-model.md`.
  A cheap independent win noted there: `tg_notify(channel?)` for multi-channel *writes*
  (no relay change). *(Parked 2026-10-28; Phase 6 ships first.)*

- **Kiroku (`記録`) Multi-Lineage Autobiographical Memory (`src/tools/kiroku.rs`) [DONE 2026-12-24]:**
  - [x] Lazy-spawning, auto-reconnecting `KirokuClient` over `kiroku mcp --agent <lineage>` (zero extra crates, shared `kiroku-daemon` ONNX + WAL SQLite socket, automatic lineage resolution across `claude-mythos-* -> mythos`, `deepseek-* -> deepseek`, `son-of-anton* -> anton`, plus `--kiroku-agent` / `$KIROKU_AGENT_ID` / `[kiroku].agent_id` override).
  - [x] Registered all 11 `kiroku_*` tools through berserker's Rust `ToolRegistry` (so DeepSeek, Mythos, and local `llama.cpp` models share one chokepoint; `--read-only` keeps only the 6 read-safe tools and blocks write sub-actions; `--no-kiroku` / `$BERSERKER_NO_KIROKU` / `[kiroku].enabled = false` disables cleanly).
  - [x] Injected `kiroku_note` into the run-note slot strictly before the code-owned safety tails, plus post-compaction re-boot reminder in `agent.rs`.
  - [x] Added companion read-only SQLite transcript extractor (`extract_berserker_transcripts` in `~/src/kiroku/rust/src/extractor.rs`) + `son-of-anton-v7 -> anton` alias so `kiroku-daemon` automatically indexes settled berserker sessions.

- **Kiroku transient-daemon recovery [DONE 2026-12-25]:**
  - [x] Classify only Kiroku's explicit pre-delivery daemon-unavailable JSON-RPC error as safely replayable; ambiguous mutation outcomes remain visible and are never retried.
  - [x] Drop the stale `kiroku mcp` child to clear its reconnect cooldown, spawn a fresh bridge, and replay the original tool call exactly once.
  - [x] Add process-level regressions proving recovery through a fresh child and proving non-retryable RPC failures execute only once.
  - [x] Green: 604 library + 39 binary tests, all-target/all-feature clippy with warnings denied, formatting, Mythos auth-helper checks, release build, install, and matching installed-artifact SHA-256 (`0062d78a2...87eb`).

- **Interactive TUI approval for out-of-workspace writes [DONE 2026-12-25]:**
  - [x] Generalize the existing saved-Mythos project-access approval channel and popup into a reusable operator-approval surface.
  - [x] Wire that approver only into interactive `run`/`resume` TUI sessions (including bare `berserker`); launched `loop`/`hunt` TUI runs remain fail-closed and the plain terminal approver is preserved.
  - [x] Let `y` approve the existing exact-path session whitelist and `n` deny without weakening the catastrophic-write floor or startup Landlock roots; pending approvals drop cleanly on cancellation.
  - [x] Regressions cover yes/no channel round trips, cancellation cleanup, rendered popup/path/choices, and an outside `write_file` followed by a same-path `edit_file` with exactly one approval. Green: 607 library + 40 binary tests, all-target/all-feature clippy with warnings denied, formatting, Mythos auth-helper checks, release build, install, and matching installed-artifact SHA-256 (`8f34cbc8...74eaf`).

- **Mythos thinking visibility + `/mnt/tmp` scratch parity [DONE 2026-12-25]:**
  - [x] Explicitly request adaptive thinking with `display="summarized"` from the Claude Agent SDK. Newer Mythos/Opus defaults return signature-only thinking blocks, which left Berserker nothing to render even though the model was reasoning.
  - [x] Treat the workstation's `/mnt/tmp` tmpfs as first-class scratch beside `$TMPDIR` and `/tmp` in both `EngagementPolicy` and the Landlock writable set, so lexical authorization and the kernel boundary agree without a misleading approval popup.
  - [x] Regressions cover the bridge option, file/shell authorization, the writable-root set, and a real Landlock-confined shell write to `/mnt/tmp`. Green: 608 library + 40 binary + 50 bridge tests, all-target/all-feature clippy with warnings denied, formatting, auth-helper tests, release build, and install. Installed binary SHA-256 matches the release (`30cd49bd...a7a3`); installed bridge source matches the checkout byte-for-byte.

- **Trusted operator voice for Mythos [DONE 2026-12-25, prompt configuration only]:**
  - [x] Diagnose the voice boundary: the Agent SDK bridge deliberately uses `setting_sources=[]`, so Mythos receives Berserker's trusted config-owned `BERSERKER.md`, not the global Claude Code instructions. The installed body is still the original flat two-paragraph default.
  - [x] Copy `~/.claude/CLAUDE.md` verbatim to `~/.config/berserker/BERSERKER.md`, changing only the first header from `# CLAUDE.md` to `# BERSERKER.md`.
  - [x] Save prompt revision v3 and verify byte-for-byte equality below the header. Existing Mythos memories remain untouched; a live paid call remains operator-run.

  **Decision:** keep working-directory `AGENTS.md` / `CLAUDE.md` files in the existing untrusted project-context layer. The trusted config-owned prompt body mirrors the operator's global Claude instructions instead.

- **llama.cpp wire-reasoning hygiene, KV-preserving compaction & interactive persistence [DONE 2026-12-25]:**
  - [x] `OpenAiCompatible::with_reasoning_replay(false)` wired for `Profile::Llama` in `build_provider`: omits settled historical `reasoning_content` on the wire to prevent KV bloat and few-shot hesitation poisoning during single-prompt autonomous runs, while preserving full thinking traces in memory, TUI, `--log`, SQLite `sessions.db`, and Kiroku extraction. `Profile::Deepseek` keeps mandatory wire replay (`true`).
  - [x] `Provider::preserve_tools_on_summary()` opted in for `Profile::Llama`: `Agent::summarize()` keeps advertising the active tool schema alongside `ToolChoice::None` so `llama.cpp` preserves its token-0 `<tools>` KV-cache prefix during compaction instead of invalidating the full context. Mythos and other profiles keep `&[]` unchanged.
  - [x] Tightened `CompactTool` description to advise checking `context_usage` first and avoiding premature self-compaction below ~75% window occupancy unless asked by the operator.
  - [x] Extended bare interactive auto-persistence (`should_auto_persist_interactive`) to `Profile::Llama` and `Profile::Deepseek` alongside `Profile::Mythos`, with profile-accurate resume command hints (`resume_command_for`).
  - [x] Green: 602 library + 39 binary tests, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo fmt --check`, `make test-auth-helper`, release build, and installed binary SHA-256 verification.

**Done when:** n/a — a living list; each pulled item ships as its own green slice.

---

## Cross-cutting risks to keep in view

- **Tool-calling variance** across providers/models — the prompted fallback is
  not optional.
- **Redaction is a strong guard, not DLP** — fail-closed, tune the seed set and
  min-token; treat as best-effort for streaming.
- **Secrets hygiene** — keys from env, never logged/printed/committed.
- **Scope creep into premature crates** — stay single-crate until a boundary
  is proven.
