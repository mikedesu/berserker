# berserker Upgrade Plan: Codex v0.181.0 Architecture Parity

Target repo: `/home/darkmage/src/mikedesu/berserker` (HEAD `881cd49`, Rust edition 2024, single crate, AGPL-3.0)
Reference baseline: `/home/darkmage/src/codex/codex-rs` (`main @ cfbdbdcc4a`, `rust-v0.181.0-alpha.34`, Dec 2026)
Status: Ready for independent agent implementation (6 self-contained slices)

## Engineering Rules for the Implementing Agent
- Keep `berserker` as a single Rust crate (do not split into workspace crates yet; follow `CLAUDE.md` Section 3).
- Preserve all existing invariants: `make check` (`cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test`, bridge `pytest`) must pass cleanly after every slice.
- Preserve `--kiroku-only` lockdown isolation (do not register new filesystem, shell, network, or external hook capabilities when `cfg.kiroku_only == true`).
- Preserve static system-prompt prefix stability (do not inject per-turn mutable fields into the system message; keep provider KV prefix caching intact).
- Use zero new heavy dependencies (`Cargo.toml` already provides `tokio`, `reqwest`, `rusqlite` bundled, `serde_json`, `sha2`, `regex`, `uuid`, `time`).
- Add additive SQLite migrations only in `src/session.rs::migrate()` (`CREATE TABLE IF NOT EXISTS` / column checks); never break existing `~/.local/share/berserker/sessions.db` rows.
- Commit one slice per commit with explicit `git add <files>`.

## Motivation
Long multi-task agent runs (especially on local 35B models and extended frontier sessions) degrade once accumulated raw tool output crosses ~250k tokens, while LLM-only summarization introduces factual drift and mid-turn latency. Latest Codex (`v0.181.0-alpha.34`) solves these failure modes cleanly through symmetric output bounding, lossless context-window rotation paired with queryable history/notes tools, diff-only runtime state updates, lifecycle hooks, and placeholder-based credential brokering.

---

## Slice C1: Symmetric Head+Tail Output Bounding

Codex reference:
- `codex-rs/utils/head-tail-buffer/src/lib.rs`
- `codex-rs/utils/output-truncation/src/lib.rs`

Current gap in `berserker`:
- `src/tools/output.rs::bound_output()` truncates head-only (`.take(limits.max_lines)`), which drops tracebacks, test summaries, and final status lines at the bottom of long outputs.

Implementation checklist:
- [x] Add a `HeadTailBuffer` helper in `src/tools/output.rs` splitting `max_lines` and `max_bytes` 50/50 between leading prefix ("head") and trailing suffix ("tail"), always respecting UTF-8 char boundaries.
- [x] Emit an explicit middle omission marker between head and tail: `[... omitted N lines / M bytes ...]` while retaining the existing full-output spill file path marker (`berserker-spill-<nanos>.txt`) at the end.
- [x] Keep short outputs (within both `max_lines` and `max_bytes`) 100% byte-for-byte unchanged.
- [x] Add a small `ErrorContextBudget` helper (`MAX_DETAIL_BYTES = 256`, `MAX_TOTAL_BYTES = 512`) in `src/tools/output.rs` for bounding verbose tool/provider error strings injected into context.
- [x] Update `src/tools/shell.rs` (if it performs separate pre-truncation) so all bounded command outputs flow consistently through head+tail preservation.

Acceptance tests (`src/tools/output.rs`):
- [x] Short output returns verbatim with no spill file created.
- [x] 1,000-line output with `max_lines = 20` keeps lines `0..10` AND `990..1000`, includes the middle omission marker, and writes all 1,000 lines intact to the spill file.
- [x] Multi-byte UTF-8 input truncated on tight `max_bytes` never panics and stays valid UTF-8.
- [x] `ErrorContextBudget::take()` caps single details at 256 bytes and cumulative errors at 512 bytes.

---

## Slice C2: Lossless Context-Window Rotation & Compaction Fallback

Codex reference:
- `codex-rs/core/src/compact_token_budget.rs`
- `codex-rs/core/src/context/token_budget_context.rs`
- `codex-rs/core/src/session/mod.rs` (`start_new_context_window`)
- `codex-rs/core/src/compact_retained_tool_outputs.rs`
- `codex-rs/core/src/compact_model_fallback.rs`

Current gap in `berserker`:
- `Agent::run` supports only LLM-summarized folding (`digests` table). Summarization can drift on counts/IDs, blocks the active turn while waiting on a summary completion, and has no fallback model if the active model fails summarization.

Implementation checklist:
- [ ] Add `ContextMode` enum (`Summarize`, `Rotate`) in `src/context.rs` and wire into `Config` (`src/config.rs`), CLI (`--context-mode summarize|rotate`, `$BERSERKER_CONTEXT_MODE`, `[context].mode`), defaulting to `Summarize` for backward compatibility.
- [ ] Add optional `[context].compact_model` fallback config (`Option<String>`) for `Summarize` mode when the primary summarization request fails.
- [ ] Extend `src/session.rs` schema additively with a `windows` table: `(session_id TEXT, window_num INTEGER, window_id TEXT, start_seq INTEGER, end_seq INTEGER, created TEXT, PRIMARY KEY (session_id, window_num))`, plus `Store` helpers `record_window()`, `list_windows()`, and `latest_window()`.
- [ ] Implement `Agent::rotate_window()` in `src/agent.rs`:
  - Skip any LLM summarization call.
  - Close the current window `[start_seq..end_seq]` in SQLite (raw `messages` remain 100% untouched).
  - Open `window_num + 1` with a new UUID `window_id`, retaining only: (a) the original user task message (`seq == 0`), (b) any messages tagged retained/pinned up to a `16_000`-token cap, and (c) a compact structured window header reporting `first_window_id`, `previous_window_id`, `current_window_id`, and a pointer to `history_*` / `note_*` tools.
  - Reset `last_usage = None`, update `anchor_len`, emit `sink.on_compaction(...)`, and persist the new window boundary so `berserker resume` reloads directly into the active window.
- [ ] Route both auto-threshold triggers (`budget.should_compact`) and manual triggers (`/compact`, `CompactTool`) through `rotate_window()` when `ContextMode::Rotate` is active.
- [ ] Ensure `SDK`-managed providers (`manages_own_context() == true`) remain unaffected.

Acceptance tests (`src/agent.rs`, `src/session.rs`, `src/cli.rs`):
- [ ] Rotation opens window 2 with zero extra provider completions and drops active request tokens below threshold.
- [ ] All raw messages from window 1 remain queryable in SQLite `messages` and untouched.
- [ ] `berserker resume` after a rotation reconstructs window 2 cleanly without replaying window 1 verbatim and preserves tool-call / tool-result pairing.
- [ ] `Summarize` mode falls back to `compact_model` when the primary summarization call errors.

---

## Slice C3: Session History Retrieval & Scratchpad Notes Tools

Codex reference:
- `codex-rs/ext/history-notes/src/tools.rs`
- `codex-rs/ext/history-notes/src/backend.rs`

Current gap in `berserker`:
- Raw messages exist in SQLite `sessions.db`, but the model has no tool to search or read earlier context windows after compaction/rotation, nor a structured session-scoped scratchpad that persists across window rotations.

Implementation checklist:
- [ ] Add `session_notes` table via additive migration in `src/session.rs`: `(session_id TEXT NOT NULL, key TEXT NOT NULL, content TEXT NOT NULL, updated TEXT NOT NULL, PRIMARY KEY (session_id, key))`.
- [ ] Add `Store` query helpers in `src/session.rs`:
  - `list_session_windows(session_id)`
  - `search_session_messages(session_id, query, window_num: Option<i64>, limit: usize)` (case-insensitive substring/token match over `messages.json`, returning `(seq, window_num, role, snippet)`; optional FTS5 index if desired, keeping migration zero-risk).
  - `read_session_message(session_id, seq, offset: usize, max_chars: usize)` (paged verbatim read, bounded to `12_000` chars per call).
  - `note_list(session_id, prefix)`, `note_read(session_id, key)`, `note_write(session_id, key, content)`, `note_append(session_id, key, content)`, `note_search(session_id, query)`.
- [ ] Implement `src/tools/history_notes.rs` registering 8 compact tools backed by `Arc<Store>` + `session_id`:
  - Read-only history group: `history_list_windows`, `history_search`, `history_read_item`.
  - Scratchpad notes group: `note_list`, `note_read`, `note_write`, `note_append`, `note_search` (`note_write`/`note_append` omitted under `--read-only`).
- [ ] Register these tools in `src/main.rs` whenever a persisted session store is active, and exclude them when `cfg.kiroku_only == true` (preserving `--kiroku-only` lockdown).
- [ ] Add a concise 4-line guidance block in `src/prompt.rs` (only when these tools are registered) explaining that `note_*` persists across context rotations and `history_*` retrieves exact prior window items.

Acceptance tests (`src/tools/history_notes.rs`, `src/session.rs`, `src/main.rs`):
- [ ] End-to-end test: write note in window 1, rotate to window 2, read note back verbatim, and retrieve a window-1 tool output via `history_search` + `history_read_item`.
- [ ] Paging on `history_read_item` handles multi-byte UTF-8 safely and caps response size.
- [ ] Cross-session isolation: session B cannot read or search messages or notes belonging to session A.
- [ ] `--kiroku-only` registers zero `history_*` or `note_*` tools; `--read-only` omits `note_write`/`note_append`.

---

## Slice C4: Diff-Only Dynamic World-State Injection

Codex reference:
- `codex-rs/core/src/context/world_state/mod.rs`
- `codex-rs/core/src/context/world_state/context_window_guidance.rs`

Current gap in `berserker`:
- Runtime context changes mid-session (e.g. pacing rate changes via `set_rate`, window transitions, active budget thresholds) either do not refresh cleanly or risk invalidating the prompt prefix cache if rendered into the system prompt.

Implementation checklist:
- [ ] Add `src/context_state.rs` with a `WorldStateSnapshot` struct capturing mutable session metadata: `cwd`, `window_id`, `rate_per_sec`, `read_only`, `slayer`, `compact_threshold`, and optional `guidance` text.
- [ ] Implement `WorldStateSnapshot::render_diff(prev: Option<&Self>) -> Option<String>`:
  - Returns `None` on steady-state turns when nothing changed (zero extra tokens!).
  - Returns a compact structured `<runtime_state_update>` block containing ONLY changed fields when a transition occurs.
  - Emits a full baseline after window rotation (Slice C2) or on turn 1.
- [ ] Wire diff tracking into `Agent::run` (`src/agent.rs`) without mutating `system_message` (keeping the static system prompt hash 100% invariant for KV prefix cache reuse across providers).

Acceptance tests (`src/context_state.rs`, `src/agent.rs`):
- [ ] Identical consecutive snapshots emit `None`.
- [ ] Changing one field (e.g. `rate_per_sec`) emits only that field.
- [ ] Static system prompt bytes remain identical across 10 turns with mid-run state updates.

---

## Slice C5: Declarative Lifecycle Hooks

Codex reference:
- `codex-rs/hooks/`
- `codex-rs/core/src/hook_runtime.rs`
- `codex-rs/core/src/compact_token_budget.rs`

Current gap in `berserker`:
- Compaction and session lifecycle events have no external hook surface, forcing ad-hoc external scripts for post-compaction memory re-anchoring (e.g. Kiroku) or session telemetry.

Implementation checklist:
- [ ] Add `src/hooks.rs` supporting `[hooks]` configuration in `src/config.rs`:
  - Events: `pre_compact`, `post_compact`, `session_end`.
  - Per-hook config: `command: Vec<String>`, `timeout_secs: u64` (default `10`), `fail_closed: bool` (default `false`).
- [ ] Execute hooks asynchronously with strict timeout + process-group kill on timeout; pass structured JSON event metadata on stdin (`session_id`, `event`, `window_num`, `tokens_used`, `cwd`).
- [ ] Parse optional JSON response on stdout: `{ "additional_context": "...", "abort": false }`. Inject `additional_context` as a bounded untrusted context note on `post_compact`; honor `abort: true` on `pre_compact` when configured.
- [ ] Disable all external command hooks automatically when `cfg.kiroku_only == true` or `--no-hooks` CLI flag is passed.

Acceptance tests (`src/hooks.rs`, `src/agent.rs`, `src/cli.rs`):
- [ ] `post_compact` hook receives valid JSON payload and its `additional_context` appears in the post-fold transcript.
- [ ] Slow hook exceeding `timeout_secs` is terminated cleanly and fail-open allows the agent run to continue.
- [ ] `fail_closed = true` aborts compaction cleanly when hook exits non-zero.
- [ ] `--kiroku-only` and `--no-hooks` execute zero hooks.

---

## Slice C6: Placeholder Credential-Broker Proxy

Codex reference:
- `codex-rs/network-proxy/src/credential_broker/replacement.rs`
- `codex-rs/network-proxy/src/credential_broker/file.rs`
- `codex-rs/network-proxy/src/domain_matcher_tests.rs`

Current gap in `berserker`:
- Subprocesses spawned by `shell` and headers passed to `http_fetch` operate directly on raw secret strings if provided in environment variables or arguments, exposing secrets to model transcripts and unintended outbound hosts.

Implementation checklist:
- [ ] Add `src/cred_broker.rs` reading optional managed credentials from `~/.config/berserker/credentials.toml` (enforcing the exact same fail-closed `0600` regular-file / non-symlink permission check used for `~/.config/berserker/env` in `src/config.rs`).
- [ ] Credential entry schema: `name` (alphanumeric/underscore), `env_var` (or `value_env` referencing host env), `allowed_hosts: Vec<String>` (exact host or `*.domain` suffix match), optional `header_name`.
- [ ] At session startup, generate a per-session opaque placeholder (`BSK_CRED_<NAME>_<16HEX>`) for each configured credential:
  - Expose ONLY the placeholder token to `shell` child environment variables (never the raw secret).
  - Register every real secret string automatically in `src/redact.rs` so echoed responses or terminal output are scrubbed fail-closed.
- [ ] Integrate substitution in two paths:
  - `src/tools/http.rs` (`HttpFetchTool`): before sending an HTTP request, check if any header/URL/body contains a registered placeholder; substitute the real secret ONLY if the request host matches `allowed_hosts`, otherwise fail closed with a clear host-mismatch error before any network bytes leave the process.
  - Optional loopback HTTP proxy (`--cred-proxy`, bound to `127.0.0.1:0` with `HTTP_PROXY` exported to `shell` children) applying the exact same host-allowlist substitution for HTTP requests from shell scripts.

Acceptance tests (`src/cred_broker.rs`, `src/tools/http.rs`):
- [ ] Non-`0600` or symlinked `credentials.toml` is rejected fail-closed.
- [ ] Placeholder substitutes cleanly on exact and wildcard `*.example.com` allowlisted hosts.
- [ ] Placeholder on a non-allowlisted host (including lookalike suffixes like `evil-example.com` or `example.com.evil.test`) is rejected and real secret bytes never appear on the wire.
- [ ] Real secret values are never present in child `shell` env and are automatically redacted if echoed in output.

---

## Explicitly Deferred (Not Recommended for berserker)
- Embedded V8 JS `code-mode` runtime (`code-mode-runtime`): adds heavy native build dependencies and gRPC IPC complexity; `berserker` already has fast native `shell` scripting in a single Rust binary.
- Codex local 2-phase memory writer (`memories/write`): already superseded in this ecosystem by `kiroku` (which provides multi-lineage voice isolation, tamper-evident ledger sealing, and cross-harness recall).
- Codex `message-board`: already covered by `agent-bbs` (`src/tools/bbs.rs`).
- `realtime-webrtc`, `voice-host`, and `windows-sandbox-rs`: outside `berserker`'s Linux CLI scope.

## Recommended Execution Order & Verification Gate
1. Slice C1 (Head+Tail Output Bounding) -> fastest standalone win, zero schema changes.
2. Slice C2 (Lossless Window Rotation) + Slice C3 (History/Notes Tools) -> primary anti-context-rot upgrade.
3. Slice C4 (Diff-Only World State) -> locks in KV prefix cache efficiency across long runs.
4. Slice C5 (Lifecycle Hooks) -> wires clean `PreCompact`/`PostCompact` integration (Kiroku + external tooling).
5. Slice C6 (Placeholder Credential Broker) -> defense-in-depth secret isolation for `http_fetch` and `shell`.

Per-slice verification command (must exit 0 before committing each slice):
```zsh
cd /home/darkmage/src/mikedesu/berserker && make check
```
