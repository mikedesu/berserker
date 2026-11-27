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
        "response_usage",
        "tool_call",
        "tools_pending",
        "diagnostic",
        "refusal",
        "turn_done",
        "error",
    }
)

DIAGNOSTIC_EVENTS = frozenset(
    {
        "initialized",
        "turn_started",
        "tool_batch",
        "tool_result_received",
        "turn_result",
        "interrupt_requested",
        "interrupted",
        "closing",
        "closed",
        "error",
        "eof",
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


def context(
    used: int,
    window: int,
    *,
    input_tokens: int | None = None,
    output_tokens: int | None = None,
) -> dict[str, Any]:
    """Latest top-level model context occupancy for display/accounting.

    Older sidecars emitted only ``used`` and ``window``.  The optional split is
    included only as a complete, internally consistent pair so a newer Rust
    client can display it without guessing while legacy events remain valid.
    """

    event: dict[str, Any] = {"type": "context", "used": used, "window": window}
    if (
        isinstance(input_tokens, int)
        and not isinstance(input_tokens, bool)
        and input_tokens >= 0
        and isinstance(output_tokens, int)
        and not isinstance(output_tokens, bool)
        and output_tokens >= 0
        and input_tokens + output_tokens == used
    ):
        event["input_tokens"] = input_tokens
        event["output_tokens"] = output_tokens
    return event


def response_usage_from_sdk(raw: Any) -> dict[str, Any] | None:
    """Build a privacy-safe usage event for one top-level model response.

    The final SDK result can aggregate several API responses around tool pauses.
    This event deliberately preserves the individual response's pricing buckets
    so Rust can show an approximate in-flight cost without treating it as final
    token accounting.
    """

    if not isinstance(raw, dict):
        return None
    cache_creation = raw.get("cache_creation")
    if not isinstance(cache_creation, dict):
        cache_creation = {}
    usage = {
        "uncached_input_tokens": _int(raw.get("input_tokens")),
        "output_tokens": _int(raw.get("output_tokens")),
        "cache_read_input_tokens": _int(raw.get("cache_read_input_tokens")),
        "cache_creation_input_tokens": _int(
            raw.get("cache_creation_input_tokens")
        ),
        "cache_creation_5m_input_tokens": _int(
            cache_creation.get(
                "ephemeral_5m_input_tokens",
                raw.get("cache_creation_5m_input_tokens"),
            )
        ),
        "cache_creation_1h_input_tokens": _int(
            cache_creation.get(
                "ephemeral_1h_input_tokens",
                raw.get("cache_creation_1h_input_tokens"),
            )
        ),
    }
    if not any(usage.values()):
        return None
    return {"type": "response_usage", "usage": usage}


def tool_call(call_id: str, name: str, arguments: Any) -> dict[str, Any]:
    return {
        "type": "tool_call",
        "call_id": call_id,
        "name": name,
        "arguments": arguments,
    }


def tools_pending(count: int) -> dict[str, Any]:
    """Emitted after all `tool_call` frames in one handler-owned batch.

    The SDK turn is now blocked on berserker's results; the Rust side executes
    the calls and answers with `tool_result` frames, which resumes the turn.
    """

    return {"type": "tools_pending", "count": count}


def diagnostic(
    event: str,
    *,
    tool_names: list[str] | None = None,
    call_ids: list[str] | None = None,
    pending_count: int | None = None,
    resumed: bool | None = None,
    fatal: bool | None = None,
    error_kind: str | None = None,
) -> dict[str, Any]:
    """Sanitized Python-only lifecycle metadata for Rust's JSONL journal.

    This shape deliberately has no generic message/payload field. Prompts,
    deltas, arguments/results, selectors, environment values, and SDK stderr
    cannot be represented here.
    """

    if event not in DIAGNOSTIC_EVENTS:
        raise ProtocolError(f"unknown diagnostic event: {event!r}")
    message: dict[str, Any] = {"type": "diagnostic", "event": event}
    if tool_names:
        message["tool_names"] = list(tool_names)
    if call_ids:
        message["call_ids"] = list(call_ids)
    if pending_count is not None:
        message["pending_count"] = max(0, int(pending_count))
    if resumed is not None:
        message["resumed"] = bool(resumed)
    if fatal is not None:
        message["fatal"] = bool(fatal)
    if error_kind:
        message["error_kind"] = _safe_label(error_kind)
    return message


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


def error(
    message: str,
    *,
    fatal: bool = False,
    error_kind: str | None = None,
) -> dict[str, Any]:
    event: dict[str, Any] = {
        "type": "error",
        "message": message,
        "fatal": fatal,
    }
    if error_kind:
        event["error_kind"] = _safe_label(error_kind)
    return event


def normalize_stop_reason(raw: str | None) -> str | None:
    if raw is None:
        return None
    return STOP_REASON_MAP.get(raw, raw)


def _safe_label(value: str) -> str:
    """Bound a class/event label without forwarding arbitrary exception text."""

    label = "".join(ch for ch in value if ch.isalnum() or ch in "_-")[:64]
    return label or "unknown"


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
    usage = usage_from_sdk(raw)
    used = usage["total_tokens"]
    if used <= 0:
        return None
    return context(
        used,
        window,
        input_tokens=usage["prompt_tokens"],
        output_tokens=usage["completion_tokens"],
    )


def _int(value: Any) -> int:
    return (
        value
        if isinstance(value, int) and not isinstance(value, bool) and value >= 0
        else 0
    )
