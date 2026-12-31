# berserker Upgrade Plan: 2027 Long-Run Resilience & Local-LLM Harness Slices

Target repo: `/home/darkmage/src/mikedesu/berserker` (baseline HEAD `5811097`, Rust edition 2024, single crate, AGPL-3.0)
Status: Planned (6 clean-room slices R1 to R6 following completed Codex v0.181 slices C1 to C6, `783f8e4` `AfterLastUser` replay, and `5811097` 2-turn verbatim reasoning loop guard)

## Engineering Rules for the Implementing Agent
- Keep `berserker` as a single clean-room Rust crate with zero new heavy dependencies (`tokio`, `reqwest`, `rusqlite`, `serde_json`, `sha2`, `regex`, `uuid`, `time` already available).
- Run `make check` (`cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test`) after every slice.
- Preserve `--kiroku-only` lockdown isolation and static system-prompt prefix stability (keep KV prefix caching intact on every normal turn).
- Add additive SQLite migrations only in `src/session.rs::migrate()`, keeping existing `~/.local/share/berserker/sessions.db` rows intact.
- Commit one slice per commit with explicit `git add <files>`.

## Completed Precursors (2026-12-30 Live Season 3 Telemetry)
- [x] `783f8e4`: `ReasoningReplay::AfterLastUser` for `Profile::Llama` (eliminated Turn 3+ zero-think collapse on active tool loops).
- [x] `5811097`: 2-turn verbatim reasoning copy-loop guard with automatic `Message::user` reset boundary (live-verified on Season 3 `lab-15`, `lab-16`, `lab-17` solved after save #3, `lab-19`, `lab-20`, `lab-27`).

## Slice R1: P1/P2 Loop-Guard Escalation and Automatic 2z Zero-Think Breaker (Priority 1)
Motivation: Live Season 3 continuous telemetry (`38df0ef1`) showed that while the 2-turn reasoning guard recovered 100% via its `user` reset boundary (and Window 5 rotation auto-healed zero-think on its own), repeated P1 tool-repeat denials returned only `role=tool` errors and allowed 6 to 10 consecutive blocked turns once the model slipped into zero-think mode (e.g. `lab-24`, `lab-25`).
- [ ] Track consecutive P1/P2 `LoopGuard` denials in `src/agent.rs`; on the 2nd consecutive P1/P2 block, append a mechanical `Message::user` reset boundary (clearing stale wire loop state under `AfterLastUser`) and reset the denial streak.
- [ ] Add a `Profile::Llama` automatic zero-think detector (active when thinking is enabled): if 3 consecutive tool-bearing turns emit 0 trimmed chars of `reasoning_content`, append a mechanical `Message::user` reset boundary so `AfterLastUser` drops the `<think></think>` (`2z`) absorbing tail without coaching.
- [ ] Unit + async `Agent` tests verifying recovery on repeated P1 denials and 3-turn zero-think streaks without false positives when thinking is disabled.

## Slice R2: Turn-Level Aggregate Output Budgeting, Frozen Prefix Fate, and Empty-Result Sentinels (Priority 1)
Motivation: Per-call output limits still allow parallel tool batches to inject 250+ KB in one turn, and empty outputs from silent commands at the prompt tail destabilize local reasoning boundaries.
- [ ] Replace empty or whitespace-only tool text outputs with an explicit zero-byte completion sentinel naming the tool.
- [ ] Enforce a turn-level aggregate byte budget across wire-grouped tool outputs: sort unseen outputs descending by byte size and replace the largest with an atomic per-call disk spill file plus a newline-aligned preview until within budget, exempting bounded slice reads to avoid recursive spills.
- [ ] Persist each `call_id` spill decision (verbatim vs stored preview text) in SQLite session metadata and freeze previously serialized outputs across follow-up turns, resumes, and forks for 100% KV prefix stability.
- [ ] Tests: 10 parallel 25 KB outputs under a 64 KB cap spill only the 3 largest once; historical wire bytes stay identical across 5 turns and cold reload; empty outputs emit a sentinel; spill-file slice reads never re-spill.

## Slice R3: Stream Idle Watchdog, Orphaned Tool-Call Repair, and Overflow Circuit Breaker (Priority 1)
Motivation: Unattended overnight runs can hang on silent SSE sockets, leave trailing assistant `tool_calls` unanswered after mid-turn cancellation (triggering permanent HTTP 400 errors on resume), or fail hard on HTTP 400/413 context-limit spikes.
- [ ] Add an inter-chunk stream idle watchdog reset on every SSE delta, kept distinct from connect and first-token prefill deadlines (scaling prefill deadline with uncached prompt delta for 200k+ local prefills); drop pooled sockets on reset/pipe errors and retry transient 408/429/502/503/529 with jitter.
- [ ] On every exit path (cancel, abort, error, panic recovery), synthesize matching `role=tool` error results for any unanswered `tool_calls` in the trailing assistant turn before persisting or retrying.
- [ ] On context-overflow errors (400/413), clamp output tokens if headroom suffices or execute one reactive elision/rotation and replay under a strict 3-failure circuit breaker (skipping stop hooks on error turns).
- [ ] Tests: stalled SSE stream aborts within idle deadline + 150 ms, synthesizes error results, drops socket, and recovers; mocked 413 triggers one reactive rotation and succeeds; 3 consecutive overflows trip the circuit breaker cleanly.

## Slice R4: Cache-Aware Two-Regime Stale Tool-Result Elision (Priority 2)
Motivation: Bulk read-only command outputs account for 70% to 85% of context growth; full rotation drops working continuity early, while per-turn mutation breaks local KV prefix caches.
- [ ] Classify tools into elidable (read-only inspection and command output) and protected (notes, findings, user steering, loop-guard notices).
- [ ] Run micro-compaction in two KV-aware regimes before triggering full rotation: (1) cold-cache scrub after idle time exceeds KV TTL or on cold resume, replacing elidable outputs older than K newest calls (K >= 1) above a byte floor with compact tombstones preserving any spill path; (2) warm-cache batch scrub near ~88% of threshold, eliding an older band in a single batch so KV re-prefill is paid once per few dozen turns.
- [ ] Subtract freed token delta from the anchored estimator immediately so rotation checks see recovered headroom.
- [ ] Tests: turns below high-water mark mutate zero historical messages (100% KV prefix stability); crossing idle TTL or 88% elides bulky old outputs in one batch and skips full rotation when post-elision context fits.

## Slice R5: Scoped Parallel Tool Batching and Async Subagent/Shell Mailboxes (Phase 2)
- [ ] Add an input-dependent concurrency-safety predicate per tool: run contiguous safe reads concurrently, serialize stateful/mutating commands, emit results in call order, and share a batch cancellation token so a shell failure cancels sibling shells without aborting the turn.
- [ ] Track background shell jobs and subagents under one unified state machine (`pending`, `running`, `completed`, `failed`, `stopped`) with non-double-counted token accounting and agent-scoped turn-boundary mailboxes (zero cross-talk between root and subagents).
- [ ] On stop, suppress kill-signal noise for background shells and return partial subagent findings with resumable task IDs.
- [ ] Tests: read, read, write, read executes `[read, read]` concurrently, then `write`, then `read`, in order; stopping a subagent delivers partial findings and resumes cleanly by task ID.

## Slice R6: Split-Turn Token Accounting, Diminishing-Returns Pacing, and Viewport-Bounded TUI Diffing (Phase 2)
- [ ] Harden anchored token estimation across interleaved multi-tool batches (walk back to the earliest record sharing the latest response ID, ignore synthetic errors, apply 4/3 scaling for dense JSON/hex, carry task budgets across rotations using pre-rotation context size rather than cumulative billed tokens).
- [ ] Add a diminishing-returns pacing governor for autonomous modes: halt auto-continuations once >= 3 continuations fire and two consecutive cycles each yield < 500 net tokens.
- [ ] Bound TUI render cost to O(viewport rows): coalesce stream deltas on a 16 to 33 ms tick, freeze settled turns into pre-wrapped scrollback blocks, cache Unicode widths, and diff 2D viewport grids into merged ANSI patches.
- [ ] Tests: 6-way interleaved parallel tool batch counts all 6 outputs; pacing halts after two consecutive sub-500-token cycles; 120 tok/s stream on a 5,000-turn transcript stays under 2 ms p99 frame time.
