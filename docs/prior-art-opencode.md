# Prior art — opencode

A read-only study of **opencode** (`~/src/opencode`, sst, **MIT**) scoped to what
berserker Phase 2 needs: the tool system, the permission model, the agent loop,
and system-prompt assembly. Anchors are `path:line` into the opencode tree
(under `packages/`). MIT means we can reference patterns freely; we still write
our own Rust.

## Headline

opencode is the *closest* prior art to berserker in shape (single-operator CLI
agent) and — key finding — it is **no longer built on the Vercel AI SDK**. It
ships `@opencode/ai`, a from-scratch SDK replacement (own SSE parser, transport,
per-provider protocol codecs, typed `LLMEvent`/`LLMRequest` schemas, retry). The
only AI-SDK dependency is `core/aisdk.ts` importing `@ai-sdk/provider` *types* as
an adapter. **So the loop, streaming, tool orchestration, and prompts are all
first-party** — opencode is a full reference for the from-scratch loop, not a
thin wrapper, and it proves the layer we must build in Rust is the normal amount
of work.

## Tool system + permissions

### How it works
- **Tool shape** (`packages/schema/src/tool.ts:92`): `name`, input `Schema`,
  `description`, `execute(input, ctx)`, optional `output` schema, `options`
  (`namespace`, `permission` action name, `codemode`, `pinned`). **No
  `readOnly`/`dangerous` metadata** — the only security hint is which permission
  action the tool declares. `tool/runtime.ts:22` renders input schema → JSON
  Schema for the model; `:30` decodes/validates and formats validation errors
  back to the model.
- **Built-ins** are "plugins" under `packages/core/src/tool/plugin/*.ts`
  (`edit.ts`, `shell.ts`=bash, `write.ts`, `read.ts`, `grep.ts`, `glob.ts`,
  `patch.ts`, `websearch.ts`), added via ordered last-wins registry transforms
  (`tool.ts:161`), snapshot → model definitions + execute closure (`:227`).
- **Dispatch + output bounding**: the loop forks a fiber per tool-call; output
  is capped **centrally after execute** (`tool-output.ts:69`): `MAX_LINES=2000`,
  `MAX_BYTES=50KiB`, overflow spilled to a retained file with a
  `[showing lines 1-N of M; full output saved to <file>]` marker.
- **`edit` (`tool/plugin/edit.ts`)**: exact find/replace, `replaceAll` default
  false ⇒ must match exactly once or FAIL. Three-tier fallback: (1) exact
  `indexOf`; (2) Unicode-normalized (smart quotes/dashes/nbsp folded, `:49`);
  (3) line-based, trailing-ws-insensitive block (`:66`). Runs on an LF "view"
  then maps offsets back so CRLF/mixed endings survive (`:168`, `:131`). Typed
  failures (identical/empty/not-found/>1-match/no-op). Diff preview attached to
  the permission request **before** the write.
- **`bash`/`shell`**: `command`, authorized `workdir`, `timeout` (default
  120000ms, 0=off), `background`. **No static banned list** — a parser
  (`shell/parse.ts`) decomposes into sub-invocations, deriving a permission
  `resource` (binary+args) and a `save` wildcard (`git commit *`); each
  sub-command asserts the `shell` action. Injects `AGENT=1`/`OPENCODE=1` env.
- **Permissions (`permission.ts`)**: ordered `{action, resource, effect:
  allow|deny|ask}`, wildcard, **last-match-wins** (`:74`); default when nothing
  matches = **`ask`**. Enforced **inside each tool's `execute`** (every tool
  calls `permission.assert`) — the registry does no authorization. A declined
  permission is thrown as an **`Effect.die` defect** so a tool cannot catch a
  "no" and launder it into model output; decline-with-feedback = typed
  `CorrectedError` (model continues). Policy layers: managed/org
  (`managed-policy.ts`) + agent/session + saved rules.

### ⚠ The load-bearing weakness we must not inherit
Authorization lives in the leaves **by convention** — `tool/AGENTS.md:52` states
a tool that forgets to assert has no gate. For a fail-closed security tool this
is unacceptable: berserker routes every call through **one structural
`authorize()`** before `execute`, defaulting to **deny**.

## Agent loop + system prompt

### How it works (`packages/core/src/session/runner/`)
- `llm.ts:56` `drain` — outer driver: `while(true)` admits queued
  input/compaction, runs a step, increments; `Complete` when the inbox drains.
- `step.ts:73` `attempt` — one provider attempt: streams events, **forks a fiber
  per non-provider-executed `tool-call` as it arrives** (tools run concurrently),
  `Fiber.awaitAll` after the stream, classifies exits into an `Outcome` tagged
  union (`Completed{needsContinuation}`, `Retry`, `Continue`, `OutputLimit`…).
- **Termination**: `needsContinuation` = a step executed tool calls; a plain-text
  finish ends the drain. **Max-steps** (`llm.ts:221`): append a wrap-up prompt
  **and** set `toolChoice:"none"` for a forced text-only turn. **Output-limit**
  (`finish=length`): inject a continue, 3 consecutive → fail. Abort: Effect
  interruption, final settlement under `uninterruptibleMask` so results persist
  on cancel.
- **Tool results aren't fed inline**: persisted as events; the next step rebuilds
  the transcript from history.
- **Tool-call parsing is native-only** — there is **no** prompted/text fallback
  for models without function-calling.
- **System prompt** (`model-request.ts:92`): an **array of SystemParts**. If an
  agent sets `system`, it **fully replaces** the base (`config/plugin/agent.ts:202`)
  — there is **no non-removable safety tail**. `initial` is a content-addressed
  instruction baseline (`instructions/`) with `AGENTS.md` walk-up discovery and
  mid-session diffs.
- **Events** (`ai/schema/events.ts`): a rich `LLMEvent` union (`text/reasoning/
  tool-input` start/delta/end, `tool-call`, `tool-result`, `tool-error`,
  `step-finish`, `finish{reason}`…) folded into one assistant message (`:469`,
  `:642`).

## Borrow / Adapt / Skip (Phase 2)

**BORROW**
- Loop shape: outer drain over logical steps, each one provider attempt; execute
  tool calls concurrently as they arrive, await all, continue while a step ran
  tools, stop on text finish.
- Widen our `StreamEvent` to the `LLMEvent` vocabulary + a fold reducer (ours is
  too coarse for a UI).
- Max-steps wrap-up (inject instruction **and** `tool_choice=none`); output-limit
  continuation.
- `edit` three-tier match + LF-view/offset-mapback; hard-fail on 0 or >1 match.
- Central post-execute output bounding (lines+bytes, spill-to-file + marker).
- Permission ruleset: ordered `{action, resource, effect}`, wildcard,
  last-match-wins; **decline-as-defect** (anti-laundering) + typed
  decline-with-feedback.
- Gate `bash` on the **parsed** command (binary+args), not the raw string; env
  injection is the hook for our `X-Bug-Bounty` header.

**ADAPT**
- Make the permission gate **structural** (one `authorize()` before every
  `execute`) — not opencode's by-convention leaf-asserts. But berserker's default
  is **allow** (low-friction is the product thesis): it is fail-closed *only* on
  the authorization dimension (scope / rate / self-ID) plus a small
  irreversible-local denylist; `ask` is reserved for the PARK class.
- Tool-result feedback: single-operator berserker keeps an in-memory
  `Vec<Message>` and appends results in place (no DB/event-sourcing).
- Abort: a tokio `CancellationToken` + `select!` + a drop-guard that still
  records tool/step results on cancel (vs Effect fibers/`uninterruptibleMask`).
- System prompt as an array of parts, but with **always-appended safety tails the
  editable body cannot replace** — fixing opencode's full-override gap.

**ADD (no opencode equivalent)**
- A **prompted/JSON tool-call fallback** under the native path (opencode is
  native-only; `deepseek-reasoner` and others need it).
- The **engagement gates** (scope allowlist, per-host rate limit, mandatory
  self-ID header) as first-class `resources` on the structural chokepoint.

**SKIP**
- The Effect runtime/Layer DI, `@opencode/ai` provider/protocol zoo,
  `aisdk.ts`/`aisdk-native.ts` compat shims (we need only OpenAI-compatible,
  already built), WebSocket transport, Bus/DB/projector persistence, CodeMode,
  the tree-sitter/WASM shell parser as-is (adopt the parse-to-gate concept only),
  and catalog-visibility filtering **as a security mechanism** (it's UX, never a
  gate).

## What this changed in Phase 2 (ROADMAP)
Agent-loop bullet (drain/attempt split, concurrent tools, widened events + fold
reducer, max-steps wrap-up, output-limit continue); permission bullet (structural
chokepoint, `{action,resource,effect}` last-match-wins, decline-as-defect);
built-in tools (edit three-tier match, central output bounding, bash
gate-on-parsed-command + header hook); a new layered-system-prompt bullet with
non-removable safety tails.
