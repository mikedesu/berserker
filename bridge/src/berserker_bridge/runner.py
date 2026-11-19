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
WORKSPACE_CONFIG = Path.home() / ".config" / "anthropic" / "configs" / "default.json"
SECRET_KEY_RE = re.compile(r"(?i)\bsk-(?:ant-)?[A-Za-z0-9_-]{8,}")
SECRET_HEADER_RE = re.compile(
    r"(?im)\b(authorization|x-api-key|anthropic-workspace-id)\s*:\s*[^\r\n]+"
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


class Bridge:
    """One SDK conversation per sidecar process."""

    def __init__(self, emit) -> None:
        self._emit = emit
        self._client = None
        self.text_chat = False
        self.query_sent = asyncio.Event()
        self.query_sent.set()
        # Tool calls awaiting berserker's results, keyed by the id we minted.
        self._pending: dict[str, asyncio.Future] = {}
        # Handlers that have emitted their tool_call for the current turn.
        self._started = 0
        # Canonical names installed in the current SDK session.
        self._tool_names: set[str] = set()
        # Configured by Rust from the selected profile/CLI override. The SDK
        # owns compaction; this is only the denominator for its live usage gauge.
        self.context_window = 0
        # Exact request selectors scrubbed from SDK exception text.
        self._sensitive_values: list[str] = []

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
            self._tool_names = {name for name, _, _ in specs}
        else:
            self._tool_names = set()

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
        # commands especially). Raise the CLI's per-call MCP wall clock so a slow
        # but legitimate tool is not cancelled out from under the Rust side.
        tool_timeout = os.environ.get("MCP_TOOL_TIMEOUT") or "1800000"
        options = ClaudeAgentOptions(
            model=model,
            max_budget_usd=sdk_budget,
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
            env={
                "ANTHROPIC_CUSTOM_HEADERS": _custom_headers(workspace_id),
                "MCP_TOOL_TIMEOUT": tool_timeout,
            },
            system_prompt=system_prompt,
        )
        client = ClaudeSDKClient(options=options)
        await client.connect()
        self._client = client
        self.text_chat = text_chat
        self.context_window = context_window
        return resume is not None

    def _tool_handler(self, name: str):
        """Build one SDK custom-tool handler for a berserker tool.

        The SDK handler receives only the arguments, never the Anthropic
        tool_use id, so the sidecar mints the id berserker will echo back.
        """

        async def handler(arguments: dict[str, Any]) -> dict[str, Any]:
            loop = asyncio.get_running_loop()
            call_id = f"mythos-{uuid.uuid4().hex}"
            future = loop.create_future()
            # Register before emitting: berserker can answer as soon as it sees
            # the frame. `_started` counts only after the frame is flushed, so
            # the pause barrier cannot overtake the tool_call line.
            self._pending[call_id] = future
            try:
                await self._emit(protocol.tool_call(call_id, name, arguments))
                self._started += 1
                result = await future
            finally:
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

    async def _wait_for_handlers(self, count: int) -> None:
        """Wait until every tool handler for this assistant message has emitted."""

        loop = asyncio.get_running_loop()
        deadline = loop.time() + 10.0
        while self._started < count:
            if loop.time() > deadline:
                raise BridgeError(
                    f"model requested {count} tool call(s) but only "
                    f"{self._started} reached the bridge"
                )
            await asyncio.sleep(0.005)

    def _our_tool(self, qualified_name: str) -> bool:
        # Qualified (`mcp__berserker__shell`) is the default; tolerate the
        # no-prefix mode some Claude Code configurations use.
        if qualified_name in self._tool_names:
            return True
        prefix = "mcp__berserker__"
        return qualified_name.startswith(prefix) and (
            qualified_name[len(prefix):] in self._tool_names
        )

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
        future.set_result(request)

    async def turn(self, text: str) -> None:
        if self._client is None:
            raise BridgeError("user sent before init")

        # These imports are cheap once the SDK is loaded.
        from claude_agent_sdk import (
            AssistantMessage,
            ResultMessage,
            StreamEvent,
            TextBlock,
            ThinkingBlock,
            ToolUseBlock,
        )

        self._started = 0
        try:
            await self._client.query(text)
        finally:
            self.query_sent.set()
        saw_text = False
        saw_thinking = False
        saw_result = False
        expected_calls = 0
        raw_stop_reason = None
        refusal_category = None
        saw_refusal = False

        async for message in self._client.receive_response():
            if isinstance(message, StreamEvent):
                # The raw Anthropic stream event deliberately is not logged or
                # forwarded: only the delta text and the refusal signal cross
                # the bridge.
                event = message.event or {}
                if event.get("type") == "message_delta":
                    delta = event.get("delta") or {}
                    if isinstance(delta.get("stop_reason"), str):
                        raw_stop_reason = delta["stop_reason"]
                    details = delta.get("stop_details")
                    if isinstance(details, dict):
                        category = details.get("category")
                        if isinstance(category, str) and category:
                            refusal_category = category
                    continue
                if event.get("type") != "content_block_delta":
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
                tool_blocks = 0
                for block in message.content:
                    if isinstance(block, ToolUseBlock):
                        # The handler emits the tool_call frame; count only calls
                        # addressed to this bridge. A hallucinated name is the
                        # SDK's error to return, not a pause.
                        if self._our_tool(block.name):
                            tool_blocks += 1
                    elif isinstance(block, TextBlock) and not saw_text:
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
                    context = protocol.context_from_sdk(
                        message.usage, self.context_window
                    )
                    if context is not None:
                        await self._emit(context)
                if tool_blocks:
                    expected_calls += tool_blocks
                    await self._wait_for_handlers(expected_calls)
                    await self._emit(protocol.tools_pending(tool_blocks))
            elif isinstance(message, ResultMessage):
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
        if self.text_chat:
            await self.query_sent.wait()
        await self._client.interrupt()

    async def close(self) -> None:
        client, self._client = self._client, None
        self._pending.clear()
        self._started = 0
        self._tool_names = set()
        if client is None:
            return
        try:
            await client.disconnect()
        except Exception:
            pass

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
        await emit(protocol.error(f"interrupt failed: {bridge.safe_error(exc)}"))


async def run(stream_out=sys.stdout) -> int:
    emitter = Emitter(stream_out)
    bridge = Bridge(emitter.emit)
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
                    await emitter.emit(
                        protocol.error(bridge.safe_error(exc), fatal=True)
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
                    await emitter.emit(
                        protocol.error(bridge.safe_error(exc), fatal=False)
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
