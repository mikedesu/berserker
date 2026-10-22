# Prior art — ARTEX

A read-only study of **ARTEX** (`local checkout`) to inform berserker.
Anchors are `path:line` **into the ARTEX tree**, for when we want to open a
specific mechanism. Nothing here is berserker code.

## What ARTEX is

An **LLM multi-agent autonomous penetration-testing platform**: Go monolith +
embedded Next.js UI + **PostgreSQL**, built on the **`norma` agent SDK**
(`agentcore`/`llm`/`tool`/`harness`/`memory`/`transcript`). It is a **fork of a
Chinese-origin project** (Autumn-27/ARTEX), English-translated, maintained by
BaaRai. ~180k LOC Go. Architecture: a **dual-graph** model (global Asset Graph +
per-task Exploration Graph linked by anchors), an **event-driven planner/worker**
engine, a MITM traffic-recording proxy, a tool-approval gate, and a thoughtful
recursive-self-improvement safety contract (`RSI.md`).

### ⚠️ License

**AGPL-3.0 — viral, with network-use source-disclosure.** Copying ARTEX *code*
would make berserker AGPL. ARTEX's own `RSI.md` states "only ideas are borrowed,
no source copied." **We do the same: study it, borrow patterns, write our own
clean-room Rust.** Everything below is ideas/shape/policy, not code to lift.

## Verdict in one line

Borrow ARTEX's **stop-condition semantics, safety *patterns*, finding discipline,
and skill convention**; build its **engagement-rule gates fresh (it has none in
code)**; skip its **weight** (Postgres, web UI, multi-agent engine, SDK-provided
loop).

## The six decisions this study settled

1. **We own the loop.** ARTEX offloads the hard parts (streaming tool-call state
   machine, context compaction, settlement wrap-up) to the Go `norma` SDK; they
   are *not in the repo*. Rust has no equivalent — berserker builds that layer
   itself. ARTEX is a reference for **shape and policy, not implementation**.
2. **Engagement-rule gates must be code, fail-closed.** ARTEX's *only* hard gate
   protects the **target from destructive actions** (an intercept rule-engine +
   LLM judge, default **fail-OPEN**). Scope, rate-limit, self-ID header,
   one-host, WAF-cooldown, no-outward-actions are enforced **only in prompt
   text**, and an earlier code-level scope gate was *removed*. berserker's
   headline gates have **no prior art here** — we build them as fail-closed code
   in the request pipeline.
3. **Prompt-injection is first-class.** The agent ingests untrusted target
   output, so ARTEX treats it as DATA, never instructions (layered: hardening
   seed + a code-owned judge envelope + control-char stripping). berserker adds
   this as an un-bypassable component from day one.
4. **Immutable surfaces.** Scope/authz, the permission gate, injection defense,
   and tool allowlists live in **code-owned surfaces prompt edits can't remove**,
   pinned by tests. A principle worth adopting even before any self-tuning.
5. **Stop-condition semantics are the core of safe autonomy.** Terminal reasons
   `done`/`exhausted`/`blocked`, a stagnation fingerprint, a hard-floor,
   `prove_goal` auto-complete, and a settlement wrap-up are the whole game.
6. **Redaction is our differentiator.** ARTEX does **zero** redaction and leaves
   sensitive data in four plaintext sinks. berserker's redactor is one chokepoint
   over every path to a stream/share/export, write-time and read-time.

## Borrow / Adapt / Skip matrix

### Provider
- **ADAPT** — one OpenAI-compatible client (collapse ARTEX's 3-format enum
  `Anthropic|OpenAI|OpenAIResponses`, `agent/provider.go:32`). Keep: decoupled
  `reasoning_effort`/thinking fields, stream toggle, custom `base_url`+proxy,
  awareness of `max_tokens` vs `max_completion_tokens`.
- **ADAPT** — quota `429→402` normalization (`IsQuotaExhaustedMessage`,
  `provider.go:313`) + safe-window retry, so real credit exhaustion is
  distinguished from rate-limiting.
- **SKIP** — `llmpool` multi-profile failover + circuit breaker (`llmpool/pool.go`).
  One key + maybe one fallback is enough.
- **SKIP/LIGHT** — `llmrec` (`llmrec/llmrec.go`) is record-only audit + a PG
  token ledger, *not* replay. A single SQLite `llm_calls` table (tokens, latency,
  **redacted** bodies) captures the real value.

### Agent loop
- **BORROW** — typed event-stream loop over **native** function-calling:
  `KindToolUse/ToolResult/Text/Thinking/Usage/Result` (consumed in
  `agent/capture.go:37`). Maps onto an async Rust stream feeding ratatui. Don't
  text-parse tool calls (keep a prompted fallback only for models without native
  tools, e.g. `deepseek-reasoner`).
- **BORROW** — settlement wrap-up on budget exhaustion (`agent/wrapup.go`,
  `worker.go:471`): a final forced "write everything back" round with Bash
  disabled, so a cutoff never loses findings.

### Tools & permission gate
- **BORROW** — tool spec `{Name,Description,Schema,ReadOnly,Concurrent,Permissions,Run}`
  (`agent/tools.go`); built-ins Bash/Read/Write/Edit/LS/Glob/Grep + domain tools.
- **BORROW** — single pre-execution chokepoint, `allow/ask/deny`
  (`guard/guard.go:57`), with channel-blocked human approval (`HandleAsk`,
  `intercept/intercept.go:584`); strict-JSON verdict parse + `stripCodeFence`
  (`intercept/prompt.go:144`) so a decision is never scraped from prose; block
  framed "platform control, not target defense" (`guard.go:138`) so the agent
  pivots instead of evading.
- **ADAPT / INVERT** — default posture. ARTEX is **fail-OPEN**
  (`defaultJudgeFailAction="allow"`, `intercept.go:316`) and deliberately allows
  aggressive offense. berserker is **fail-CLOSED**: invert every allow-default to
  deny/ask.
- **LIGHT** — keep tool definitions in Rust code; skip the DB-overridable tool
  catalog (`agent/toolcatalog.go`) — over-engineering for one operator.

### Safety (build fresh — no code prior art)
- **BUILD** — scope · ~2 req/s · `X-Bug-Bounty` header · one-host · WAF-cooldown ·
  no autonomous outward actions, as **fail-closed code gates** in the request
  pipeline. ARTEX enforces none of these in code.
- **BORROW** — prompt-injection defense: code-owned judge envelope
  (`JudgeContextBoundary`, `agent/prompt.go:10`) + hardening seed
  (`worker.go:265`) + control-char stripping. Also enforce in code where possible.
- **BORROW** — immutable surfaces: code-owned non-removable prompt tails
  (`constraints.go`, layered in `prompt.go:39`) pinned by `*_seed_test.go`
  marker tests (`RSI.md` §3).

### Autonomy / stop conditions
- **BORROW** — terminal-reason taxonomy `done` / `exhausted` (tried but cut off —
  *replannable*) / `blocked` (`agent/terminalreason.go:33`, mapped
  `server/engine.go:1178`); the `exhausted≠done` split is the single best idea.
- **BORROW** — stagnation fingerprint (`detectStagnation`, `agent/tools.go:40`):
  a direction repeated ≥3× with zero findings ⇒ advisory pivot signal (~40 lines,
  pure, testable).
- **BORROW** — hard-floor (goal unmet + nothing running ⇒ must act,
  `planner.go:316`) + `prove_goal` auto-complete (`tools.go:1282`).
- **ADAPT** — debounced single-threaded tick (edge + heartbeat + 800ms debounce,
  `engine.go:394/820`) over SQLite; keep the **persistent todolist**
  (`planner.go:50`) for multi-step chain stability across stateless rounds.
- **ADAPT** — three budgets: step-count + wall-clock + absolute deadline
  (`TaskClock`, `taskclock.go`); drop the goroutine `deadlineCoordinator` for an
  inline check.
- **ADAPT** — operator PARK via `ask_operator` (`server/ask_operator.go`): pause
  the action, surface to operator, resume on reply.
- **SKIP** — multi-worker concurrency, CAS intent claim, per-task goroutine
  runtime, `noa`, and the `sidequestion/` snapshot Q&A service.

### Context / memory / sessions
- **ADAPT** — two-tier compaction: SDK-style token-window trim of the transcript
  (`provider.go:148`) **plus** a lean semantic compaction (summarize settled/old
  into digests, keep the live frontier hot, cache by signature, **never drop** —
  the idea from `agent/compaction.go` + `coldgraph.go`, minus the
  generations/union-find machinery). Add real token budgeting, which ARTEX's
  graph layer lacks.
- **ADAPT** — graph-as-memory + resumable session-keyed transcript (`s.Resume`,
  `mainagent.go:192`), collapsed into one SQLite store (messages + token counts;
  resume by session id).

### Findings / evidence / traffic
- **BORROW** — content-addressed evidence store separate from disposable traffic
  (`evidence/store.go:182`), so evidence survives capture cleanup and there's one
  redaction/retention chokepoint.
- **BORROW** — prompt-seeded dedup + **measured-impact** quality gate, pinned by
  marker tests (`finding_quality_seed_test.go`): "attacker's goal achieved end to
  end", "a number with its denominator", "at most three non-owned objects".
  Reusable bug-bounty discipline; mirrors your own `write-report` rules.
- **BORROW** — evidence versioning + stale-report flag (`evidence_version` vs
  `report_evidence_version`).
- **ADAPT** — body-truncation ladder (inline preview → paged 8 KiB blob reads,
  `traffic/traffic.go`) so captured traffic never floods context.
- **ADAPT** — MITM recording proxy, but **redact at write-time (proxy addon) AND
  read-time (TUI/stream)**, covering all four plaintext sinks ARTEX leaves bare:
  the capture DB, evidence snapshots, transcript files, and graph node payloads
  (`traffic/traffic.go:4` literally says "Full capture, plaintext (no redaction)").
- **SKIP** — dual `finding_id`/`finding_node_id`; use one findings table, one id.

### Skills
- **BORROW** — `SKILL.md` = YAML frontmatter (`name`, `description`, optional
  `mcps:`) + markdown body + optional `scripts/` and `reference.md` (progressive
  disclosure); packed behind **one "skill" meta-tool** with **reveal-on-invoke**
  (invoking returns the body and unlocks that skill's MCP/deferred tools,
  `server/assembly.go:31`). Serves our token budget, and is compatible with both
  your `skills/` ecosystem and ARTEX's.

### Prompts
- **BORROW** — prompt versioning (`agent_prompts` table) → in SQLite for us:
  diff/revert autonomous prompts; layered editable body + code-owned tails.

## What this changed in berserker's seed docs
- `CLAUDE.md` — added a **safety** component; sharpened §4 (fail-closed code
  gates, not prompt-only; prompt-injection; immutable surfaces); added the
  "we own the loop" reality note; pointer to this file.
- `ROADMAP.md` — Phase 2 (fail-closed chokepoint + engagement-rule code gates +
  injection defense), Phase 3 (two-tier compaction + prompt versioning), Phase 4
  (one-chokepoint-every-sink redaction), Phase 5 (stop-condition engine + PARK +
  skill reveal-on-invoke + finding quality gate).
