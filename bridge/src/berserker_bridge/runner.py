"""Drive the Claude Agent SDK over the JSON-lines bridge protocol."""

from __future__ import annotations

import asyncio
from contextlib import suppress
import json
import os
import re
import sys
import uuid
from pathlib import Path
from typing import Any

from . import protocol

DEFAULT_MODEL = "claude-mythos-5-2"
DEFAULT_EFFORT = "high"
DEFAULT_MAX_BUDGET_USD = 50.0
MIN_SDK_AUTOCOMPACT_WINDOW = 100_000
DEFAULT_MCP_TOOL_TIMEOUT_MS = 1_800_000
UNLIMITED_MCP_TOOL_TIMEOUT_MS = 86_400_000
MCP_TOOL_TIMEOUT_HEADROOM_SECS = 60
MAX_RESPONSE_IDENTITIES = 4_096
WORKSPACE_CONFIG = Path.home() / ".config" / "anthropic" / "configs" / "default.json"
SECRET_KEY_RE = re.compile(r"(?i)\bsk-(?:ant-)?[A-Za-z0-9_-]{8,}")
SECRET_HEADER_RE = re.compile(
    r"(?im)\b(authorization|x-api-key|anthropic-workspace-id)\s*:\s*[^\r\n]+"
)
AUTH_REQUIRED_MESSAGE = (
    "Mythos authentication is required. Run `bsk-mythos-auth` for Berserker's "
    "isolated Claude profile, or run `claude auth login --console` for the same "
    "CLAUDE_CONFIG_DIR, then retry in Berserker."
)


class BridgeError(RuntimeError):
    """A protocol or SDK problem the operator can act on."""


class Emitter:
    """Serialize protocol events onto stdout, one JSON object per line."""

    def __init__(self, stream: Any) -> None:
        self._stream = stream
        self._lock = asyncio.Lock()

    async def emit(self, message: dict[str, Any]) -> None:
        line = protocol.encode(message)
        async with self._lock:
            self._stream.write(line)
            self._stream.flush()

    async def emit_many(self, messages: list[dict[str, Any]]) -> None:
        """Write one protocol batch without a cancellation point between lines."""

        lines = [protocol.encode(message) for message in messages]
        async with self._lock:
            for line in lines:
                self._stream.write(line)
            self._stream.flush()


class Bridge:
    """One SDK conversation per sidecar process."""

    def __init__(self, emit, emit_many=None) -> None:
        self._emit = emit
        self._emit_many = emit_many or self._emit_sequentially
        self._client = None
        self.text_chat = False
        self.query_sent = asyncio.Event()
        self.query_sent.set()
        # Tool calls awaiting berserker's results, keyed by the id we minted.
        self._pending: dict[str, asyncio.Future] = {}
        # Handler callbacks waiting to be announced to berserker. The lock
        # keeps every tool_call...tools_pending batch contiguous with respect
        # to other handler batches; non-tool stream events may interleave.
        self._unannounced: dict[
            str, tuple[str, dict[str, Any], asyncio.Future]
        ] = {}
        self._batch_lock = asyncio.Lock()
        # Configured by Rust from the selected profile/CLI override. The SDK
        # owns compaction; this is only the denominator for its live usage gauge.
        self.context_window = 0
        # Exact request selectors scrubbed from SDK exception text.
        self._sensitive_values: list[str] = []

    async def _emit_sequentially(
        self, messages: list[dict[str, Any]]
    ) -> None:
        """Test/embed fallback; the sidecar runtime supplies atomic emit_many."""

        for message in messages:
            await self._emit(message)

    @property
    def connected(self) -> bool:
        return self._client is not None

    async def initialize(self, request: dict[str, Any]) -> bool:
        # Lazy import: the SDK is only needed when a real init arrives, and the
        # protocol tests must run without it.
        from claude_agent_sdk import ClaudeAgentOptions, ClaudeSDKClient

        await self.close()

        model = _string(request.get("model")) or DEFAULT_MODEL
        effort = _string(request.get("effort")) or DEFAULT_EFFORT
        if effort not in protocol.EFFORT_LEVELS:
            raise BridgeError(f"unknown effort level: {effort!r}")
        budget = request.get("max_budget_usd")
        sdk_budget = _sdk_budget(budget)
        context_window = _context_window(request.get("context_window"))
        compact_at = _compact_at(request.get("compact_at"))
        auto_compact_window = _sdk_auto_compact_window(context_window, compact_at)
        tool_timeout_secs = _tool_timeout_secs(request.get("tool_timeout_secs"))

        specs = _tool_specs(request.get("tools") or [])
        # text_chat is the existing saved-chat protocol mode.
        text_chat = request.get("text_chat") is True
        resume = _string(request.get("resume"))
        if resume is not None and not text_chat:
            raise BridgeError("session resume is available for saved Mythos chats")
        if text_chat and any(
            name not in {"list_project_files", "read_project_file"}
            for name, _, _ in specs
        ):
            raise BridgeError("saved Mythos chat only accepts project inspection tools")
        if resume is not None:
            from claude_agent_sdk import get_session_info

            # Check local availability before sending a prompt. Rust replays the
            # committed transcript if the SDK's session file is unavailable.
            if get_session_info(resume) is None:
                resume = None
        mcp_servers: dict[str, Any] = {}
        allowed_tools: list[str] = []
        if specs:
            from claude_agent_sdk import ToolAnnotations, create_sdk_mcp_server, tool

            # Berserker already bounds tool output; keep that full result inline
            # instead of letting the CLI spill it and hand the model a preview.
            annotations = ToolAnnotations(
                maxResultSizeChars=200_000,
                readOnlyHint=True if text_chat else None,
            )
            mcp_servers = {
                "berserker": create_sdk_mcp_server(
                    "berserker",
                    tools=[
                        tool(name, description, parameters, annotations)(
                            self._tool_handler(name)
                        )
                        for name, description, parameters in specs
                    ],
                )
            }
            allowed_tools = [
                f"mcp__berserker__{name}" for name, _, _ in specs
            ] + [name for name, _, _ in specs]

        credential_source = _string(request.get("credential_source")) or "stored"
        if credential_source not in protocol.CREDENTIAL_SOURCES:
            raise BridgeError(f"unknown credential_source: {credential_source!r}")
        # Proven recipe: use only Claude Code's stored login. Rust normally starts
        # this process from an allowlisted environment; repeat the removal here so
        # a manually-launched bridge cannot accidentally select an environment key
        # or append caller-controlled headers.
        for name in (
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_CUSTOM_HEADERS",
            "CLAUDE_CODE_OAUTH_TOKEN",
        ):
            os.environ.pop(name, None)

        workspace_id = _string(request.get("workspace_id")) or _workspace_from_environment()
        if not workspace_id:
            raise BridgeError(
                "no Anthropic workspace id: init.workspace_id, "
                "$ANTHROPIC_WORKSPACE_ID, or workspace_id in "
                f"{WORKSPACE_CONFIG}"
            )
        self._sensitive_values = [workspace_id]

        system_prompt = _string(request.get("system_prompt"))
        # A tool result can take as long as berserker's own tool timeout (shell
        # commands especially). Raise the CLI's per-call MCP wall clock with
        # headroom above Rust's shell timeout so Rust always owns clean timeout
        # teardown and partial output rather than the CLI cutting the pipe early.
        tool_timeout = os.environ.get("MCP_TOOL_TIMEOUT") or str(
            _mcp_tool_timeout_ms(tool_timeout_secs)
        )
        sdk_env = {
            "ANTHROPIC_CUSTOM_HEADERS": _custom_headers(workspace_id),
            "MCP_TOOL_TIMEOUT": tool_timeout,
        }
        if auto_compact_window is not None:
            sdk_env["CLAUDE_CODE_AUTO_COMPACT_WINDOW"] = str(auto_compact_window)
        options = ClaudeAgentOptions(
            model=model,
            max_budget_usd=sdk_budget,
            # Mythos uses adaptive thinking, but current SDK/model defaults expose
            # only an encrypted signature. Ask for the provider's safe summary so
            # Berserker has actual thinking text to stream into its reasoning pane.
            thinking={"type": "adaptive", "display": "summarized"},
            # Berserker's tools arrive as SDK custom tools (in-process MCP);
            # built-in Claude Code tools stay disabled.
            tools=[],
            allowed_tools=allowed_tools,
            mcp_servers=mcp_servers,
            # Never load user/project Claude Code settings or MCP servers.
            setting_sources=[],
            strict_mcp_config=True,
            # Pre-approved tools run; anything else is denied rather than
            # prompting a terminal that does not exist under the bridge.
            permission_mode="dontAsk",
            include_partial_messages=True,
            effort=effort,
            resume=resume,
            verbatim_prompts=text_chat,
            env=sdk_env,
            system_prompt=system_prompt,
        )
        client = ClaudeSDKClient(options=options)
        await client.connect()
        self._client = client
        self.text_chat = text_chat
        self.context_window = context_window
        resumed = resume is not None
        await self._emit(
            protocol.diagnostic(
                "initialized",
                tool_names=[name for name, _, _ in specs],
                pending_count=0,
                resumed=resumed,
            )
        )
        return resumed

    def _tool_handler(self, name: str):
        """Build one SDK custom-tool handler for a berserker tool.

        The SDK handler receives only the arguments, never the Anthropic
        tool_use id, so the sidecar mints the id berserker will echo back.
        """

        async def handler(arguments: dict[str, Any]) -> dict[str, Any]:
            loop = asyncio.get_running_loop()
            call_id = f"mythos-{uuid.uuid4().hex}"
            future = loop.create_future()
            # Register before announcing: berserker can answer as soon as the
            # batch reaches it. Only callbacks that actually enter this handler
            # become bridge calls; SDK-owned validation failures never do.
            self._pending[call_id] = future
            self._unannounced[call_id] = (name, arguments, future)
            try:
                await self._announce_tool_batch(call_id)
                # Keep an announced result slot alive if the SDK cancels this
                # handler while Rust is already executing it. The late result
                # is still accepted and cleaned up rather than misreported as
                # an unknown call; turn teardown clears it if no result comes.
                result = await asyncio.shield(future)
            finally:
                if self._unannounced.pop(call_id, None) is not None:
                    pending = self._pending.pop(call_id, None)
                    if pending is not None and not pending.done():
                        pending.cancel()
                elif future.done():
                    self._pending.pop(call_id, None)
            content = result.get("content")
            return {
                "content": [
                    {
                        "type": "text",
                        "text": content if isinstance(content, str) else "",
                    }
                ],
                "is_error": bool(result.get("is_error")),
            }

        return handler

    async def _announce_tool_batch(self, call_id: str) -> None:
        """Announce callbacks that reached berserker as one exact batch.

        The first arriving handler yields once so callbacks dispatched in the
        same event-loop wave can join it. A callback serialized behind a slow
        earlier result arrives later and therefore forms its own batch; no
        model-block count or wall-clock deadline is involved.
        """

        async with self._batch_lock:
            if call_id not in self._unannounced:
                return
            await asyncio.sleep(0)
            batch = [
                (queued_id, name, arguments, future)
                for queued_id, (name, arguments, future) in self._unannounced.items()
                if not future.cancelled()
            ]
            if not batch:
                return
            for queued_id, _, _, _ in batch:
                self._unannounced.pop(queued_id, None)
            try:
                messages = [
                    protocol.diagnostic(
                        "tool_batch",
                        tool_names=[name for _, name, _, _ in batch],
                        call_ids=[queued_id for queued_id, _, _, _ in batch],
                        pending_count=len(self._pending),
                    ),
                ] + [
                    protocol.tool_call(queued_id, name, arguments)
                    for queued_id, name, arguments, _ in batch
                ]
                messages.append(protocol.tools_pending(len(batch)))
                await self._emit_many(messages)
            except BaseException:
                # A partially written protocol batch makes this SDK turn
                # unusable. Release every sibling handler; Rust treats the
                # resulting bridge error as uncertain and restarts cleanly.
                for _, _, _, future in batch:
                    if not future.done():
                        future.cancel()
                for queued_id, _, _, _ in batch:
                    self._pending.pop(queued_id, None)
                raise

    def _clear_tool_state(self) -> None:
        """Cancel handler waits and discard anything not yet announced."""

        self._unannounced.clear()
        for future in self._pending.values():
            if not future.done():
                future.cancel()
        self._pending.clear()

    async def deliver_tool_result(self, request: dict[str, Any]) -> None:
        call_id = request.get("call_id")
        if not isinstance(call_id, str) or not call_id:
            await self._emit(
                protocol.error("tool_result.call_id must be a non-empty string")
            )
            return
        future = self._pending.get(call_id)
        if future is None or future.done():
            await self._emit(
                protocol.error(f"tool_result for unknown call {call_id}")
            )
            return
        await self._emit(
            protocol.diagnostic(
                "tool_result_received",
                call_ids=[call_id],
                pending_count=max(0, len(self._pending) - 1),
            )
        )
        future.set_result(request)
        self._pending.pop(call_id, None)

    async def turn(self, text: str) -> None:
        try:
            await self._run_turn(text)
        except BaseException:
            # A dropped SDK stream, cancellation, or protocol write failure
            # invalidates every handler from this turn. The Rust bridge will
            # restart the uncertain sidecar before retrying.
            self._clear_tool_state()
            raise

    async def _run_turn(self, text: str) -> None:
        if self._client is None:
            raise BridgeError("user sent before init")

        await self._emit(
            protocol.diagnostic(
                "turn_started", pending_count=len(self._pending)
            )
        )

        # These imports are cheap once the SDK is loaded.
        from claude_agent_sdk import (
            AssistantMessage,
            ResultMessage,
            StreamEvent,
            TextBlock,
            ThinkingBlock,
        )

        try:
            await self._client.query(text)
        finally:
            self.query_sent.set()
        saw_text = False
        saw_thinking = False
        saw_result = False
        raw_stop_reason = None
        refusal_category = None
        saw_refusal = False
        # Track active top-level streaming message usage across message_start ->
        # message_delta so ctx and provisional usage reflect the true final
        # output_tokens instead of freezing at Block 1's initial 2..8 tokens.
        active_stream_id: str | None = None
        active_stream_usage: dict[str, Any] | None = None
        # Highest output_tokens already emitted per response identity. First
        # observation emits full context + response_usage; later observations
        # with higher output_tokens refresh the idempotent context gauge and
        # emit only the incremental output_tokens delta (never double-counting
        # prompt/cache tokens).
        seen_response_outputs: dict[tuple[str, str | int], int] = {}

        async def _emit_response_metrics(
            identity: tuple[str, str | int], raw_usage: Any
        ) -> None:
            context = protocol.context_from_sdk(raw_usage, self.context_window)
            response_usage = protocol.response_usage_from_sdk(raw_usage)
            if context is None and response_usage is None:
                return
            out_tokens = (
                response_usage["usage"]["output_tokens"]
                if response_usage is not None
                else 0
            )
            prev_out = seen_response_outputs.get(identity)
            if prev_out is None:
                _record_response_output(
                    seen_response_outputs, identity, out_tokens
                )
                if context is not None:
                    await self._emit(context)
                if response_usage is not None:
                    await self._emit(response_usage)
            elif out_tokens > prev_out:
                seen_response_outputs[identity] = out_tokens
                if context is not None:
                    await self._emit(context)
                delta = protocol.response_usage_from_sdk(
                    {"output_tokens": out_tokens - prev_out}
                )
                if delta is not None:
                    await self._emit(delta)

        async for message in self._client.receive_response():
            if isinstance(message, StreamEvent):
                # The raw Anthropic stream event deliberately is not logged or
                # forwarded: only the delta text, refusal signal, and sanitized
                # top-level usage totals cross the bridge.
                event = message.event or {}
                ev_type = event.get("type")
                is_top_level = getattr(message, "parent_tool_use_id", None) is None
                if ev_type == "message_start":
                    if is_top_level:
                        msg_obj = event.get("message")
                        if isinstance(msg_obj, dict):
                            msg_id = msg_obj.get("id")
                            active_stream_id = (
                                msg_id if isinstance(msg_id, str) and msg_id else None
                            )
                            start_usage = msg_obj.get("usage")
                            active_stream_usage = (
                                dict(start_usage)
                                if isinstance(start_usage, dict)
                                else None
                            )
                    continue
                if ev_type == "message_delta":
                    delta = event.get("delta") or {}
                    if isinstance(delta.get("stop_reason"), str):
                        raw_stop_reason = delta["stop_reason"]
                    details = delta.get("stop_details")
                    if isinstance(details, dict):
                        category = details.get("category")
                        if isinstance(category, str) and category:
                            refusal_category = category
                    if is_top_level and active_stream_usage is not None:
                        delta_usage = event.get("usage")
                        if isinstance(delta_usage, dict):
                            merged = dict(active_stream_usage)
                            for k, v in delta_usage.items():
                                if v is not None:
                                    merged[k] = v
                            active_stream_usage = merged
                            if active_stream_id is not None:
                                identity: tuple[str, str | int] = (
                                    "message_id",
                                    active_stream_id,
                                )
                            else:
                                identity = ("stream", id(active_stream_usage))
                            await _emit_response_metrics(identity, merged)
                    continue
                if ev_type != "content_block_delta":
                    continue
                delta = event.get("delta") or {}
                kind = delta.get("type")
                if kind == "text_delta":
                    chunk = delta.get("text")
                    if isinstance(chunk, str) and chunk:
                        saw_text = True
                        await self._emit(protocol.text_delta(chunk))
                elif kind == "thinking_delta":
                    chunk = delta.get("thinking")
                    if isinstance(chunk, str) and chunk:
                        saw_thinking = True
                        await self._emit(protocol.thinking_delta(chunk))
            elif isinstance(message, AssistantMessage):
                for block in message.content:
                    if isinstance(block, TextBlock) and not saw_text:
                        # Fallback when the CLI emits no partial events.
                        if block.text:
                            await self._emit(protocol.text_delta(block.text))
                    elif isinstance(block, ThinkingBlock) and not saw_thinking:
                        if block.thinking:
                            await self._emit(protocol.thinking_delta(block.thinking))
                # This is the latest individual API response, unlike the result
                # usage which may add several tool-continuation calls together.
                # Ignore nested/subagent messages (SDK built-ins are disabled,
                # but the top-level check keeps the protocol truthful).
                if message.parent_tool_use_id is None:
                    identity = _assistant_response_identity(message)
                    await _emit_response_metrics(identity, message.usage)
            elif isinstance(message, ResultMessage):
                if self._pending or self._unannounced:
                    raise BridgeError(
                        "SDK turn ended with unresolved tool handler(s)"
                    )
                saw_result = True
                error_text = None
                if message.is_error:
                    error_text = message.result or "; ".join(message.errors or [])
                    error_text = error_text or f"request failed: {message.subtype}"
                    error_text = _redact_sensitive(
                        error_text, self._sensitive_values
                    )
                error_kind = (
                    "cost_cap"
                    if "max_budget" in (message.subtype or "")
                    else None
                )
                if error_kind is None and _is_auth_required(error_text):
                    error_text = AUTH_REQUIRED_MESSAGE
                    error_kind = "auth_required"
                if message.terminal_reason in ("aborted_streaming", "aborted_tools"):
                    stop_reason = message.terminal_reason
                else:
                    stop_reason = message.stop_reason or raw_stop_reason or message.terminal_reason
                if not saw_refusal and (
                    stop_reason == "refusal" or refusal_category is not None
                ):
                    await self._emit(
                        protocol.refusal(refusal_category or "unspecified")
                    )
                    saw_refusal = True
                await self._emit(
                    protocol.diagnostic(
                        "turn_result", pending_count=len(self._pending)
                    )
                )
                await self._emit(
                    protocol.turn_done(
                        usage=protocol.usage_from_sdk(message.usage),
                        cost_usd=message.total_cost_usd,
                        stop_reason=stop_reason,
                        session_id=message.session_id,
                        error=error_text,
                        error_kind=error_kind,
                    )
                )
        if not saw_result:
            raise BridgeError("SDK turn ended without a result message")

    async def interrupt(self) -> None:
        if self._client is None:
            return
        await self._emit(
            protocol.diagnostic(
                "interrupt_requested", pending_count=len(self._pending)
            )
        )
        if self.text_chat:
            await self.query_sent.wait()
        await self._client.interrupt()
        await self._emit(
            protocol.diagnostic(
                "interrupted", pending_count=len(self._pending)
            )
        )

    async def close(self) -> None:
        client, self._client = self._client, None
        self._clear_tool_state()
        if client is None:
            return
        await self._emit(protocol.diagnostic("closing", pending_count=0))
        try:
            await client.disconnect()
        except Exception:
            pass
        await self._emit(protocol.diagnostic("closed", pending_count=0))

    def safe_error(self, exc: BaseException) -> str:
        """Operator-facing exception text with request selectors and keys removed."""

        return _safe_exception(exc, self._sensitive_values)


async def read_requests(queue: asyncio.Queue, bridge: Bridge, emit) -> None:
    """Read stdin; interrupts act immediately, everything else is queued."""

    loop = asyncio.get_running_loop()
    pending: set[asyncio.Task] = set()
    while True:
        line = await loop.run_in_executor(None, sys.stdin.readline)
        if not line:
            await emit(
                protocol.diagnostic(
                    "eof", pending_count=len(bridge._pending)
                )
            )
            await queue.put({"type": "eof"})
            if bridge.text_chat:
                # A terminal or parent process can disappear mid-turn. EOF
                # should stop the text request as well as close the sidecar.
                with suppress(Exception):
                    await asyncio.wait_for(bridge.interrupt(), timeout=2)
            return
        line = line.strip()
        if not line:
            continue
        try:
            request = protocol.parse_request(line)
        except protocol.ProtocolError as exc:
            await emit(protocol.error(f"bad request: {exc}"))
            continue
        kind = request["type"]
        if kind == "interrupt":
            task = asyncio.create_task(_interrupt(bridge, emit))
            pending.add(task)
            task.add_done_callback(pending.discard)
        elif kind == "tool_result":
            # The turn coroutine is blocked inside the SDK waiting for this
            # result, so it must be delivered now, not queued behind it.
            await bridge.deliver_tool_result(request)
        elif kind == "shutdown":
            await queue.put(request)
            return
        else:
            if kind == "user" and bridge.text_chat and _string(request.get("text")):
                # Stdin can deliver a prompt and an interrupt back to back.
                # Wait for the prompt to reach the SDK before interrupting it.
                bridge.query_sent.clear()
            await queue.put(request)


async def _interrupt(bridge: Bridge, emit) -> None:
    try:
        await bridge.interrupt()
    except Exception as exc:  # noqa: BLE001 - surfaced over the protocol
        await emit(
            protocol.diagnostic(
                "error",
                pending_count=len(bridge._pending),
                fatal=False,
                error_kind=type(exc).__name__,
            )
        )
        await emit(protocol.error(f"interrupt failed: {bridge.safe_error(exc)}"))


async def run(stream_out=sys.stdout) -> int:
    emitter = Emitter(stream_out)
    bridge = Bridge(emitter.emit, emitter.emit_many)
    queue: asyncio.Queue = asyncio.Queue()
    reader = asyncio.create_task(read_requests(queue, bridge, emitter.emit))
    status = 0
    try:
        while True:
            request = await queue.get()
            kind = request["type"]
            if kind in {"eof", "shutdown"}:
                break
            if kind == "init":
                try:
                    resumed = await bridge.initialize(request)
                    if request.get("text_chat") is True:
                        await emitter.emit({"type": "ready", "resumed": resumed})
                except Exception as exc:  # noqa: BLE001 - fatal: no SDK session
                    safe_error, error_kind = _classify_error(
                        bridge.safe_error(exc)
                    )
                    await emitter.emit(
                        protocol.diagnostic(
                            "error",
                            pending_count=len(bridge._pending),
                            fatal=True,
                            error_kind=error_kind or type(exc).__name__,
                        )
                    )
                    await emitter.emit(
                        protocol.error(
                            safe_error,
                            fatal=True,
                            error_kind=error_kind,
                        )
                    )
                    status = 1
                    break
            elif kind == "user":
                text = request.get("text")
                if not isinstance(text, str) or not text:
                    await emitter.emit(protocol.error("user.text must be non-empty"))
                    continue
                try:
                    await bridge.turn(text)
                except Exception as exc:  # noqa: BLE001 - surfaced, session survives
                    safe_error, error_kind = _classify_error(
                        bridge.safe_error(exc)
                    )
                    await emitter.emit(
                        protocol.diagnostic(
                            "error",
                            pending_count=len(bridge._pending),
                            fatal=False,
                            error_kind=error_kind or type(exc).__name__,
                        )
                    )
                    await emitter.emit(
                        protocol.error(
                            safe_error,
                            fatal=False,
                            error_kind=error_kind,
                        )
                    )
    finally:
        reader.cancel()
        await bridge.close()
    return status


async def _main() -> int:
    return await run()


def main() -> int:
    try:
        return asyncio.run(_main())
    except KeyboardInterrupt:
        return 130


def _string(value: Any) -> str | None:
    return value if isinstance(value, str) and value else None


def _assistant_response_identity(message: Any) -> tuple[str, str | int]:
    """Return a turn-local identity without serializing SDK message data.

    Current Agent SDK releases expose both fields.  ``message_id`` identifies
    the provider response and therefore wins; ``uuid`` is the SDK envelope
    fallback.  Older SDK/test objects get an in-process object identity so two
    distinct equal-usage responses are never collapsed by their numbers.
    """

    for field in ("message_id", "uuid"):
        value = getattr(message, field, None)
        if isinstance(value, str) and value:
            return (field, value)
    return ("object", id(message))


def _record_response_output(
    seen: dict[tuple[str, str | int], int],
    identity: tuple[str, str | int],
    output_tokens: int,
) -> None:
    if len(seen) >= MAX_RESPONSE_IDENTITIES:
        # dict preserves insertion order.  Eviction keeps memory bounded while
        # retaining the identities most likely to be replayed near a tool pause.
        seen.pop(next(iter(seen)))
    seen[identity] = output_tokens


def _is_auth_required(message: str | None) -> bool:
    """Recognize only the SDK/CLI's explicit logged-out recovery error."""

    if not message:
        return False
    normalized = " ".join(message.casefold().split())
    return "not logged in" in normalized and "run /login" in normalized


def _classify_error(message: str) -> tuple[str, str | None]:
    if _is_auth_required(message):
        return AUTH_REQUIRED_MESSAGE, "auth_required"
    return message, None


def _sdk_budget(value: Any) -> float | None:
    """`init.max_budget_usd`: positive USD, `0`/null = no cap, anything else bad."""

    if value is None or value == 0:
        return None
    if (
        isinstance(value, (int, float))
        and not isinstance(value, bool)
        and value > 0
    ):
        return float(value)
    raise BridgeError("max_budget_usd must be a positive number, 0, or null")


def _context_window(value: Any) -> int:
    """`init.context_window`: positive tokens, `0`/null = unknown."""

    if value is None or value == 0:
        return 0
    if isinstance(value, int) and not isinstance(value, bool) and value > 0:
        return value
    raise BridgeError("context_window must be a positive integer, 0, or null")


def _compact_at(value: Any) -> int:
    """`init.compact_at`: positive tokens, `0`/null = full context_window."""

    if value is None or value == 0:
        return 0
    if isinstance(value, int) and not isinstance(value, bool) and value > 0:
        return value
    raise BridgeError("compact_at must be a positive integer, 0, or null")


def _sdk_auto_compact_window(context_window: int, compact_at: int) -> int | None:
    """Resolve `CLAUDE_CODE_AUTO_COMPACT_WINDOW` for the bundled Claude CLI.

    The CLI enforces a 100k minimum and caps to the model's window, compacting
    near ~96.7% of the configured window (e.g. ~967k on a 1,000,000 window).
    Setting this overrides Anthropic's lower server-pushed default (~33%).
    """

    target = compact_at if compact_at > 0 else context_window
    if context_window > 0 and target > context_window:
        target = context_window
    if target < MIN_SDK_AUTOCOMPACT_WINDOW:
        return None
    return target


def _tool_timeout_secs(value: Any) -> int | None:
    """`init.tool_timeout_secs`: non-negative seconds (`0` = unlimited), null = default."""

    if value is None:
        return None
    if isinstance(value, int) and not isinstance(value, bool) and value >= 0:
        return value
    raise BridgeError("tool_timeout_secs must be a non-negative integer or null")


def _mcp_tool_timeout_ms(tool_timeout_secs: int | None) -> int:
    """Compute the CLI's `MCP_TOOL_TIMEOUT` in ms with headroom over Rust's shell timeout."""

    if tool_timeout_secs is None:
        return DEFAULT_MCP_TOOL_TIMEOUT_MS
    if tool_timeout_secs == 0:
        return UNLIMITED_MCP_TOOL_TIMEOUT_MS
    return max(
        DEFAULT_MCP_TOOL_TIMEOUT_MS,
        (tool_timeout_secs + MCP_TOOL_TIMEOUT_HEADROOM_SECS) * 1000,
    )


def _tool_specs(tools: Any) -> list[tuple[str, str, dict[str, Any]]]:
    """Validate the OpenAI-style specs from `init` into SDK tool arguments."""

    if not isinstance(tools, list):
        raise BridgeError("init.tools must be a list")
    specs: list[tuple[str, str, dict[str, Any]]] = []
    seen: set[str] = set()
    for entry in tools:
        if not isinstance(entry, dict) or entry.get("type") != "function":
            raise BridgeError("each tool spec must use type=function")
        function = entry.get("function")
        if not isinstance(function, dict):
            raise BridgeError("tool spec is missing function")
        name = _string(function.get("name"))
        parameters = function.get("parameters")
        if not name or not isinstance(parameters, dict):
            raise BridgeError("tool spec needs function.name and function.parameters")
        if name in seen:
            raise BridgeError(f"duplicate tool name: {name}")
        seen.add(name)
        description = _string(function.get("description")) or name
        specs.append((name, description, parameters))
    return specs


def _workspace_from_environment() -> str | None:
    value = os.environ.get("ANTHROPIC_WORKSPACE_ID")
    if value:
        return value
    try:
        data = json.loads(WORKSPACE_CONFIG.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None
    workspace_id = data.get("workspace_id") if isinstance(data, dict) else None
    return workspace_id if isinstance(workspace_id, str) and workspace_id else None


def _custom_headers(workspace_id: str) -> str:
    """Construct the sole custom header used by the stored-login route."""

    return f"anthropic-workspace-id: {workspace_id}"


def _redact_sensitive(text: str, sensitive_values=()) -> str:
    redacted = str(text)
    for value in sensitive_values:
        if value:
            redacted = redacted.replace(value, "<redacted>")
    redacted = SECRET_KEY_RE.sub("<redacted>", redacted)
    return SECRET_HEADER_RE.sub(lambda match: f"{match.group(1)}: <redacted>", redacted)


def _safe_exception(exc: BaseException, sensitive_values=()) -> str:
    name = type(exc).__name__
    message = _redact_sensitive(str(exc), sensitive_values).strip()
    return f"{name}: {message}" if message else name
