# berserker-bridge

The Claude Agent SDK sidecar behind `berserker --mythos`. It is spawned by the
Rust binary and speaks JSON lines on stdin/stdout — one object per line, no
nesting beyond the object. Protocol version: **1** (Slice 7e-i, text only).

The sidecar owns the SDK conversation: the model, the system prompt, prompt
caching, thinking-block replay, compaction, and the per-run cost cap. It also
runs the SDK's inner tool loop, but in 7e-i **no tools are registered**; tool
specs arrive in `init` and are rejected until Slice 7e-ii wires the round trip
back to berserker's permission chokepoint. SDK built-in tools are always
disabled (`tools=[]`), and user/project Claude Code settings are never loaded
(`setting_sources=[]`, `strict_mcp_config=True`).

## Authentication

The sidecar uses the credential stored by Claude Code, not `ANTHROPIC_API_KEY`:
the Rust side removes that variable from the sidecar's environment, matching the
proven recipe in `the standalone SDK spike`. The workspace
selector travels in `ANTHROPIC_CUSTOM_HEADERS` as `anthropic-workspace-id`.

The workspace id is configuration, never hardcoded: `init.workspace_id`, else
`$ANTHROPIC_WORKSPACE_ID`, else `workspace_id` in
`~/.config/anthropic/configs/default.json`.

## Requests (berserker -> sidecar)

```json
{"type":"init","model":"...","system_prompt":"...","tools":[],"workspace_id":"...","max_budget_usd":50.0,"effort":"high","credential_source":"stored"}
{"type":"user","text":"..."}
{"type":"tool_result","call_id":"...","content":"...","is_error":false}
{"type":"interrupt"}
{"type":"shutdown"}
```

`init` may be sent once per sidecar process; a later `init` tears the SDK
session down and starts a new one. `tool_result` is reserved for Slice 7e-ii and
is answered with an `error` event for now.

## Events (sidecar -> berserker)

```json
{"type":"text_delta","text":"..."}
{"type":"thinking_delta","text":"..."}
{"type":"tool_call","call_id":"...","name":"...","arguments":{}}
{"type":"turn_done","usage":{"prompt_tokens":0,"completion_tokens":0,"total_tokens":0,"prompt_cache_hit_tokens":0,"prompt_cache_miss_tokens":0},"cost_usd":0.0,"stop_reason":"stop","session_id":"...","error":null}
{"type":"error","message":"...","fatal":false}
```

`stop_reason` is normalized to the OpenAI vocabulary berserker already parses:
`stop`, `length`, `tool_calls`, `content_filter`, `interrupted`, or the raw SDK
value. `error` on `turn_done` is the SDK's error text when `is_error` is set;
berserker surfaces it as a provider error. `fatal` on an `error` event means the
sidecar cannot continue and exits nonzero after emitting it.

`usage` sums the three Anthropic input counters into `prompt_tokens` (per the
Slice 7d spike correction), so berserker's context budgeting sees real input
size. `cost_usd` is the SDK's `total_cost_usd` for the run.

## Development

```sh
uv sync --project bridge
uv run --project bridge python -m unittest discover -s bridge/tests
```

The Rust side spawns `uv run --project <bridge> --quiet python -m
berserker_bridge`, or a fake sidecar in tests, so the protocol is exercised
without network access.
