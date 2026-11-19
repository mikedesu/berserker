"""JSON-lines protocol shared by the sidecar and the Rust bridge.

Kept free of SDK imports so the protocol and its tests run anywhere.
"""

from __future__ import annotations

import json
from typing import Any

PROTOCOL_VERSION = 1

REQUEST_TYPES = frozenset({"init", "user", "tool_result", "interrupt", "shutdown"})
EVENT_TYPES = frozenset(
    {
        "text_delta",
        "thinking_delta",
        "context",
        "tool_call",
        "tools_pending",
        "refusal",
        "turn_done",
        "error",
    }
)

EFFORT_LEVELS = frozenset({"low", "medium", "high", "xhigh", "max"})
CREDENTIAL_SOURCES = frozenset({"stored"})

# Anthropic stop reasons -> the OpenAI vocabulary berserker's FinishReason parses.
STOP_REASON_MAP = {
    "end_turn": "stop",
    "stop_sequence": "stop",
    "max_tokens": "length",
    "tool_use": "tool_calls",
    "refusal": "content_filter",
    "aborted_streaming": "interrupted",
    "aborted_tools": "interrupted",
}


class ProtocolError(ValueError):
    """A line was not a valid protocol object."""


def encode(message: dict[str, Any]) -> str:
    """Encode one protocol object as a single line."""

    return json.dumps(message, ensure_ascii=False, separators=(",", ":")) + "\n"


def parse_request(line: str) -> dict[str, Any]:
    """Parse and validate one request line from berserker."""

    try:
        message = json.loads(line)
    except json.JSONDecodeError as exc:
        raise ProtocolError(f"invalid JSON: {exc.msg}") from exc
    if not isinstance(message, dict):
        raise ProtocolError("request must be a JSON object")
    kind = message.get("type")
    if kind not in REQUEST_TYPES:
        raise ProtocolError(f"unknown request type: {kind!r}")
    return message


def text_delta(text: str) -> dict[str, Any]:
    return {"type": "text_delta", "text": text}


def thinking_delta(text: str) -> dict[str, Any]:
    return {"type": "thinking_delta", "text": text}


def context(used: int, window: int) -> dict[str, Any]:
    """Latest top-level model context occupancy for display/accounting."""

    return {"type": "context", "used": used, "window": window}


def tool_call(call_id: str, name: str, arguments: Any) -> dict[str, Any]:
    return {
        "type": "tool_call",
        "call_id": call_id,
        "name": name,
        "arguments": arguments,
    }


def tools_pending(count: int) -> dict[str, Any]:
    """Emitted after all `tool_call` frames for one assistant message.

    The SDK turn is now blocked on berserker's results; the Rust side executes
    the calls and answers with `tool_result` frames, which resumes the turn.
    """

    return {"type": "tools_pending", "count": count}


def refusal(category: str) -> dict[str, Any]:
    """A refused turn. Surfaced by berserker, never rerouted."""

    return {"type": "refusal", "category": category}


def turn_done(
    *,
    usage: dict[str, int] | None = None,
    cost_usd: float | None = None,
    stop_reason: str | None = None,
    session_id: str | None = None,
    error: str | None = None,
    error_kind: str | None = None,
) -> dict[str, Any]:
    return {
        "type": "turn_done",
        "usage": usage
        or {
            "prompt_tokens": 0,
            "completion_tokens": 0,
            "total_tokens": 0,
            "prompt_cache_hit_tokens": 0,
            "prompt_cache_miss_tokens": 0,
        },
        "cost_usd": cost_usd,
        "stop_reason": normalize_stop_reason(stop_reason),
        "session_id": session_id,
        "error": error,
        "error_kind": error_kind,
    }


def error(message: str, *, fatal: bool = False) -> dict[str, Any]:
    return {"type": "error", "message": message, "fatal": fatal}


def normalize_stop_reason(raw: str | None) -> str | None:
    if raw is None:
        return None
    return STOP_REASON_MAP.get(raw, raw)


def usage_from_sdk(raw: dict[str, Any] | None) -> dict[str, int]:
    """Sum the Anthropic input counters; keep the split for cache accounting."""

    raw = raw or {}
    input_tokens = _int(raw.get("input_tokens"))
    cache_read = _int(raw.get("cache_read_input_tokens"))
    cache_creation = _int(raw.get("cache_creation_input_tokens"))
    output_tokens = _int(raw.get("output_tokens"))
    prompt_tokens = input_tokens + cache_read + cache_creation
    return {
        "prompt_tokens": prompt_tokens,
        "completion_tokens": output_tokens,
        "total_tokens": prompt_tokens + output_tokens,
        "prompt_cache_hit_tokens": cache_read,
        "prompt_cache_miss_tokens": input_tokens + cache_creation,
    }


def context_from_sdk(raw: Any, window: Any) -> dict[str, Any] | None:
    """Build a context event from one top-level SDK assistant response.

    Unlike ``ResultMessage.usage`` (which can aggregate several API calls in an
    SDK turn), ``AssistantMessage.usage`` describes the response whose prompt is
    currently occupying the model window. Unknown or malformed values produce no
    gauge rather than a fabricated percentage.
    """

    if (
        not isinstance(raw, dict)
        or not isinstance(window, int)
        or isinstance(window, bool)
        or window <= 0
    ):
        return None
    used = usage_from_sdk(raw)["total_tokens"]
    return context(used, window) if used > 0 else None


def _int(value: Any) -> int:
    return (
        value
        if isinstance(value, int) and not isinstance(value, bool) and value >= 0
        else 0
    )
