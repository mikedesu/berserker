# berserker-bridge

The Claude Agent SDK sidecar behind `berserker --mythos`. It is spawned by the
Rust binary and speaks JSON lines on stdin/stdout — one object per line, no
nesting beyond the object. Protocol version: **1** (Slices 7e-i through 7e-iii).

The sidecar owns the SDK conversation: the model, the system prompt, prompt
caching, thinking-block replay, compaction, and the per-run cost cap. SDK
built-in tools are always disabled (`tools=[]`), and user/project Claude Code
settings and MCP servers are never loaded (`setting_sources=[]`,
`strict_mcp_config=True`). Berserker's own tools are registered as SDK custom
tools on an in-process MCP server named `berserker`; every handler forwards the
call over the pipe to berserker, which runs it through its normal authorization
and execution chokepoint. **No tool executes in this process.**

The sidecar explicitly selects adaptive thinking with `display="summarized"`.
Current Mythos/Opus SDK defaults otherwise return signature-only thinking blocks,
which prove reasoning occurred but contain no text for Berserker to render.

## Authentication

The sidecar uses the credential stored by Claude Code, not `ANTHROPIC_API_KEY`,
matching the proven recipe from the standalone Agent SDK spike. Rust clears the child
environment, then restores only the non-secret process settings needed to find
`uv`, the stored login, locale/temp directories, and certificate bundles.
Provider keys, tokens, proxy credentials, and caller
`ANTHROPIC_CUSTOM_HEADERS` never reach the sidecar. The workspace selector
travels over the private JSON-lines pipe; the sidecar constructs exactly one SDK
custom header, `anthropic-workspace-id`.

The workspace id is configuration, never hardcoded: `init.workspace_id`, else
`$ANTHROPIC_WORKSPACE_ID`, else `workspace_id` in
`~/.config/anthropic/configs/default.json`.

Authenticate the Claude Code credential against the Anthropic Console account whose
workspace has Mythos access. For a shared/default profile:

```sh
claude auth login --console
```

For Berserker's standard isolated profile, use `bsk-mythos-auth`; it performs the
Console login in the default profile and safely refreshes the isolated copy. If the
login was already completed, use `bsk-mythos-auth --copy-only`.

An ordinary Claude subscription login is a different route and does not restore the
Console credential Mythos needs. The sidecar recognizes the SDK's explicit logged-out
result, replaces its Claude-UI `/login` hint with the external command above, and emits
`error_kind: "auth_required"`. Rust discards that SDK client immediately. Interactive
sessions can remain open and retry after external login; autonomous modes stop before
any retry, assessment, continuation, or settlement call. The bridge does not inspect
stored keys, restore credential environment variables, make a paid startup probe, or
use `claude auth status` as a liveness gate.

## Requests (berserker -> sidecar)

```json
{"type":"init","model":"...","system_prompt":"...","tools":[],"workspace_id":"...","max_budget_usd":50.0,"effort":"high","context_window":1000000,"credential_source":"stored"}
{"type":"user","text":"..."}
{"type":"tool_result","call_id":"mythos-...","content":"...","is_error":false}
{"type":"interrupt"}
{"type":"shutdown"}
```

`init.tools` is the OpenAI-shaped tool list supplied by berserker. Each
entry becomes an SDK custom tool; its model-facing name is
`mcp__berserker__<name>`, while every frame on the pipe uses berserker's
`<name>`. A later `init` tears the SDK session down and starts a new one.
`max_budget_usd` may be a positive number, `0`, or `null`; `null`/`0` means no
SDK budget. The Rust side sends only the run's **remaining** allowance after a
sidecar restart, so the per-run cap survives a history-rewrite restart.
`context_window` is the selected profile/CLI value in tokens; `0` means unknown.
It is used only to turn the SDK's per-response usage into a display percentage.

Saved Mythos chats send `text_chat: true`. The TUI advertises
`list_project_files` and `read_project_file` and asks for access to the launch
directory on first use. Plain terminal chat sends an empty `tools` list.
Both can include a `resume` session ID from the last completed reply. The
sidecar replies with `ready` and a `resumed` boolean before accepting the prompt.
When the SDK session file is missing, berserker replays the saved conversation
and its source references. Resuming restores the SDK's prior spend, which
berserker subtracts when recording new charges.

On cancellation, berserker sends `interrupt`, collects any reported charge,
and closes the SDK client. The transcript retains completed exchanges. The same
clean boundary is enforced at Berserker's tool-round cap: a post-cap call is never
executed, the paused SDK turn is interrupted and charged, and the wrap-up restarts
from the settled Rust transcript with an empty tool catalog. Assessment or user
continuation therefore never inherits unanswered SDK tool handlers.

`tool_result` answers one `tool_call` frame by the sidecar-minted `call_id`. It
is delivered immediately (not queued behind the blocked turn) and resolves the
handler's future, which resumes the SDK turn.

## Events (sidecar -> berserker)

```json
{"type":"ready","resumed":false}
{"type":"text_delta","text":"..."}
{"type":"thinking_delta","text":"..."}
{"type":"context","used":350000,"window":1000000}
{"type":"diagnostic","event":"tool_batch","tool_names":["shell"],"call_ids":["mythos-..."],"pending_count":1}
{"type":"tool_call","call_id":"mythos-...","name":"shell","arguments":{}}
{"type":"tools_pending","count":1}
{"type":"refusal","category":"cyber"}
{"type":"turn_done","usage":{"prompt_tokens":0,"completion_tokens":0,"total_tokens":0,"prompt_cache_hit_tokens":0,"prompt_cache_miss_tokens":0},"cost_usd":0.0,"stop_reason":"stop","session_id":"...","error":null,"error_kind":null}
{"type":"error","message":"...","fatal":false}
```

Custom-tool callbacks that reach the sidecar are announced in handler-owned
batches: every `tool_call` frame in one batch is followed by an exact
`tools_pending(count)`. berserker executes those calls (authorize → run → bound)
and answers with `tool_result` frames; the same SDK turn then continues and ends
in another `tools_pending` or a `turn_done`. Concurrent callbacks coalesce, while
a callback the SDK serializes behind a slow earlier handler forms a later batch.
SDK-owned validation failures never enter a handler and therefore need no bridge
call or pause. The sidecar mints the call id because the SDK's custom-tool handler
receives only the arguments, never the Anthropic `tool_use` id.

`diagnostic` carries Python-only lifecycle facts into Rust's default-on JSONL
journal: initialization, turn start/result, exact handler batch formation, result
delivery, interruption, close, EOF, and sanitized exception class. Its schema has
no generic message or payload field, so it cannot represent prompts, deltas, tool
arguments/results, workspace selectors, environment values, or SDK stderr. Rust
one-way fingerprints call IDs before writing them. These frames are metadata only
and are never forwarded to the model or displayed as conversation content.

`context` is emitted once for each unique top-level `AssistantMessage.usage`. `used` sums
the current input, cache-read, cache-creation, and output counters for that one
model response; `input_tokens` carries the first three buckets and `output_tokens`
carries the last, with `input_tokens + output_tokens == used`. Rust treats the
split as optional for legacy sidecars and discards a partial or non-summing split
without discarding the valid total. The event deliberately does not use the
turn-level result usage, which can aggregate repeated tool-continuation requests.
The update drives the TUI gauge only. Mythos compaction remains owned by the
Claude Agent SDK.

`response_usage` is emitted beside `context` from the same top-level response. It
contains numeric-only uncached input, output, cache-read, total cache-creation,
and five-minute/one-hour cache-write counters. The sidecar deduplicates repeated
SDK envelopes by `message_id`, then `uuid`; equal numeric usage on distinct response
ids remains distinct traffic. Identities stay inside the sidecar and never enter the
protocol or journal. Rust accumulates the counters for the footer's in-flight
`~$…` estimate and the active visible turn's I/O preview; they never enter final
session accounting, transcript metadata, or spend-ledger rows. `turn_done` usage
and `total_cost_usd` remain authoritative and replace both provisional displays at
settlement.

`stop_reason` is normalized to the OpenAI vocabulary berserker already parses:
`stop`, `length`, `tool_calls`, `content_filter`, `interrupted`, or the raw SDK
value. `error` on `turn_done` is the SDK's error text when `is_error` is set;
berserker surfaces it as a provider error. `error_kind: "cost_cap"` marks the
SDK's `error_max_budget_usd` result, which berserker turns into a clean
`Finish(CostCap)` stop instead of an error. `fatal` on an `error` event means
the sidecar cannot continue and exits nonzero after emitting it.

`error_kind: "auth_required"` can appear on either the settled `turn_done` result or
an `error` event raised while initializing/streaming. Its message is canonical,
secret-free recovery guidance; Rust maps it to a typed provider stop and never treats
the vendor's `/login` text as a Berserker model turn.

A refused turn emits `refusal` with the API's `stop_details.category` when the
raw stream carried it (`"unspecified"` otherwise), then `turn_done` with
`content_filter`. berserker surfaces it and never reroutes.

`usage` sums the three Anthropic input counters into `prompt_tokens` (per the
Slice 7d spike correction), so berserker's context budgeting sees real input
size. `cost_usd` is the SDK's cumulative `total_cost_usd` for the current SDK
session; the Rust side keeps the run total across restarts, writes the per-turn
delta to the spend ledger, and computes the 50/80 warnings from the original cap.

`MCP_TOOL_TIMEOUT` defaults to 30 minutes for the CLI's per-call wall clock, so a
slow but legitimate berserker tool (a long shell command) is not cancelled
before its result comes back. The operator's own value wins. Raw SDK/uv stderr
is discarded because it is not a trusted secret-safe log surface; actionable
errors cross the structured protocol with workspace selectors and key-shaped
values scrubbed.

## Development

```sh
uv sync --project bridge --frozen
uv run --project bridge python -m unittest discover -s bridge/tests
```

The Rust side spawns `uv run --project <bridge> --quiet --no-sync python -m
berserker_bridge`; installation already synchronized the locked environment,
so runtime never changes it or reaches a package index. Tests use a fake sidecar,
so the protocol and the
pause/resume tool round trip are exercised without network access.
