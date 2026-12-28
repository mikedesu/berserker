import asyncio
import io
import os
import sys
import unittest
from types import SimpleNamespace
from unittest import mock

from berserker_bridge import runner


def spec(name, parameters=None, description="run it"):
    return {
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": parameters
            or {"type": "object", "properties": {}},
        },
    }


class EmitterTests(unittest.IsolatedAsyncioTestCase):
    async def test_emit_many_writes_one_complete_protocol_batch(self):
        stream = io.StringIO()
        emitter = runner.Emitter(stream)
        messages = [
            runner.protocol.tool_call("c1", "shell", {"command": "true"}),
            runner.protocol.tools_pending(1),
        ]

        await emitter.emit_many(messages)

        self.assertEqual(
            stream.getvalue(),
            "".join(runner.protocol.encode(message) for message in messages),
        )


class ToolSpecTests(unittest.TestCase):
    def test_accepts_openai_function_specs(self):
        specs = runner._tool_specs([spec("shell", description="run a command")])
        self.assertEqual(specs[0][0], "shell")
        self.assertEqual(specs[0][1], "run a command")
        self.assertEqual(specs[0][2]["type"], "object")

    def test_description_falls_back_to_the_name(self):
        entry = spec("read_file")
        del entry["function"]["description"]
        self.assertEqual(runner._tool_specs([entry])[0][1], "read_file")
        entry = spec("read_file")
        entry["function"]["description"] = ""
        self.assertEqual(runner._tool_specs([entry])[0][1], "read_file")

    def test_rejects_malformed_specs(self):
        bad = [
            "not-a-list",
            [{"type": "other"}],
            [{"type": "function"}],
            [{"type": "function", "function": {"name": ""}}],
            [{"type": "function", "function": {"name": "x"}}],
            [{"type": "function", "function": {"name": "x", "parameters": []}}],
        ]
        for tools in bad:
            with self.assertRaises(runner.BridgeError):
                runner._tool_specs(tools)

    def test_rejects_duplicate_names(self):
        with self.assertRaises(runner.BridgeError):
            runner._tool_specs([spec("shell"), spec("shell")])


class BudgetTests(unittest.TestCase):
    def test_positive_budget_is_a_float(self):
        self.assertEqual(runner._sdk_budget(50), 50.0)
        self.assertEqual(runner._sdk_budget(0.25), 0.25)

    def test_zero_and_null_disable_the_cap(self):
        self.assertIsNone(runner._sdk_budget(0))
        self.assertIsNone(runner._sdk_budget(0.0))
        self.assertIsNone(runner._sdk_budget(None))

    def test_rejects_negative_and_non_numeric(self):
        for bad in (-1, "5", True, []):
            with self.assertRaises(runner.BridgeError):
                runner._sdk_budget(bad)


class ContextWindowTests(unittest.TestCase):
    def test_positive_window_and_unknown_values(self):
        self.assertEqual(runner._context_window(1_000_000), 1_000_000)
        self.assertEqual(runner._context_window(0), 0)
        self.assertEqual(runner._context_window(None), 0)

    def test_rejects_malformed_window(self):
        for bad in (-1, 1.5, "1000000", True, []):
            with self.assertRaises(runner.BridgeError):
                runner._context_window(bad)

    def test_compact_at_and_sdk_auto_compact_window(self):
        self.assertEqual(runner._compact_at(800_000), 800_000)
        self.assertEqual(runner._compact_at(0), 0)
        self.assertEqual(runner._compact_at(None), 0)
        for bad in (-1, 1.5, "800000", True, []):
            with self.assertRaises(runner.BridgeError):
                runner._compact_at(bad)

        # Default Mythos (1M window, compact_at=0) forwards full 1M so SDK compacts near ~967k.
        self.assertEqual(runner._sdk_auto_compact_window(1_000_000, 0), 1_000_000)
        # Explicit compact_at overrides down; values above context_window are capped.
        self.assertEqual(runner._sdk_auto_compact_window(1_000_000, 800_000), 800_000)
        self.assertEqual(runner._sdk_auto_compact_window(1_000_000, 2_000_000), 1_000_000)
        # Explicit compact_at without a known context_window still applies when >= 100k.
        self.assertEqual(runner._sdk_auto_compact_window(0, 500_000), 500_000)
        # Unknown/small values below CLI minimum (100k) omit the override.
        self.assertIsNone(runner._sdk_auto_compact_window(0, 0))
        self.assertIsNone(runner._sdk_auto_compact_window(1_000_000, 50_000))
        self.assertIsNone(runner._sdk_auto_compact_window(64_000, 0))

    def test_tool_timeout_secs_and_mcp_timeout_headroom(self):
        self.assertIsNone(runner._tool_timeout_secs(None))
        self.assertEqual(runner._tool_timeout_secs(0), 0)
        self.assertEqual(runner._tool_timeout_secs(1_800), 1_800)
        for bad in (-1, 1.5, "1800", True, []):
            with self.assertRaises(runner.BridgeError):
                runner._tool_timeout_secs(bad)

        self.assertEqual(runner._mcp_tool_timeout_ms(None), 1_800_000)
        self.assertEqual(runner._mcp_tool_timeout_ms(120), 1_800_000)
        self.assertEqual(runner._mcp_tool_timeout_ms(1_800), 1_860_000)
        self.assertEqual(runner._mcp_tool_timeout_ms(3_600), 3_660_000)
        self.assertEqual(runner._mcp_tool_timeout_ms(0), 86_400_000)


class HeaderTests(unittest.TestCase):
    def test_workspace_header_is_the_only_custom_header(self):
        with mock.patch.dict(
            os.environ,
            {
                "ANTHROPIC_CUSTOM_HEADERS": (
                    "anthropic-workspace-id: old\nx-secret: do-not-forward"
                )
            },
            clear=False,
        ):
            headers = runner._custom_headers("wrkspc_new")
        self.assertEqual(headers, "anthropic-workspace-id: wrkspc_new")
        self.assertNotIn("x-secret", headers)

    def test_exception_text_redacts_workspace_keys_and_auth_headers(self):
        error = RuntimeError(
            "workspace wrkspc_private rejected sk-ant-api03-supersecret "
            "Authorization: Bearer also-secret"
        )
        rendered = runner._safe_exception(error, ["wrkspc_private"])
        self.assertIn("RuntimeError", rendered)
        self.assertNotIn("wrkspc_private", rendered)
        self.assertNotIn("sk-ant-api03-supersecret", rendered)
        self.assertNotIn("also-secret", rendered)
        self.assertGreaterEqual(rendered.count("<redacted>"), 3)


class TextChatTests(unittest.IsolatedAsyncioTestCase):
    async def test_resume_configures_literal_text_without_tools(self):
        client = SimpleNamespace(connect=mock.AsyncMock(), disconnect=mock.AsyncMock())
        options = mock.Mock()
        sdk = SimpleNamespace(
            ClaudeAgentOptions=options,
            ClaudeSDKClient=mock.Mock(return_value=client),
            get_session_info=mock.Mock(return_value=object()),
        )
        request = {
            "text_chat": True,
            "resume": "42f89cee-0c10-478e-8968-e3f3900642e3",
            "workspace_id": "fixture-workspace",
        }
        bridge = runner.Bridge(mock.AsyncMock())
        with mock.patch.dict(sys.modules, {"claude_agent_sdk": sdk}), mock.patch.dict(os.environ, {}):
            self.assertTrue(await bridge.initialize(request))
        settings = options.call_args.kwargs
        self.assertEqual(settings["resume"], request["resume"])
        self.assertTrue(settings["verbatim_prompts"])
        for key in ("tools", "allowed_tools", "setting_sources"):
            self.assertEqual(settings[key], [])
        self.assertEqual(settings["mcp_servers"], {})
        self.assertTrue(settings["strict_mcp_config"])
        self.assertEqual(
            settings["thinking"],
            {"type": "adaptive", "display": "summarized"},
        )
        client.connect.assert_awaited_once()
        await bridge.close()

    async def test_initialize_drops_environment_credentials_and_headers(self):
        client = SimpleNamespace(connect=mock.AsyncMock(), disconnect=mock.AsyncMock())
        options = mock.Mock()
        sdk = SimpleNamespace(
            ClaudeAgentOptions=options,
            ClaudeSDKClient=mock.Mock(return_value=client),
        )
        inherited = {
            "ANTHROPIC_API_KEY": "sk-ant-api03-secret",
            "ANTHROPIC_AUTH_TOKEN": "auth-secret",
            "ANTHROPIC_CUSTOM_HEADERS": "x-secret: inherited",
            "CLAUDE_CODE_OAUTH_TOKEN": "oauth-secret",
        }
        bridge = runner.Bridge(mock.AsyncMock())
        with mock.patch.dict(sys.modules, {"claude_agent_sdk": sdk}), mock.patch.dict(
            os.environ, inherited, clear=True
        ):
            self.assertFalse(
                await bridge.initialize(
                    {
                        "workspace_id": "fixture-workspace",
                        "credential_source": "stored",
                    }
                )
            )
            for name in inherited:
                self.assertNotIn(name, os.environ)
        settings = options.call_args.kwargs
        self.assertEqual(
            settings["env"],
            {
                "ANTHROPIC_CUSTOM_HEADERS": (
                    "anthropic-workspace-id: fixture-workspace"
                ),
                "MCP_TOOL_TIMEOUT": "1800000",
            },
        )
        await bridge.close()

    async def test_initialize_sets_sdk_auto_compact_window_env(self):
        client = SimpleNamespace(connect=mock.AsyncMock(), disconnect=mock.AsyncMock())
        options = mock.Mock()
        sdk = SimpleNamespace(
            ClaudeAgentOptions=options,
            ClaudeSDKClient=mock.Mock(return_value=client),
        )
        bridge = runner.Bridge(mock.AsyncMock())
        with mock.patch.dict(sys.modules, {"claude_agent_sdk": sdk}), mock.patch.dict(
            os.environ, {}, clear=True
        ):
            await bridge.initialize(
                {
                    "workspace_id": "fixture-workspace",
                    "credential_source": "stored",
                    "context_window": 1_000_000,
                    "compact_at": 0,
                }
            )
            self.assertEqual(
                options.call_args.kwargs["env"]["CLAUDE_CODE_AUTO_COMPACT_WINDOW"],
                "1000000",
            )
            await bridge.initialize(
                {
                    "workspace_id": "fixture-workspace",
                    "credential_source": "stored",
                    "context_window": 1_000_000,
                    "compact_at": 800_000,
                }
            )
            self.assertEqual(
                options.call_args.kwargs["env"]["CLAUDE_CODE_AUTO_COMPACT_WINDOW"],
                "800000",
            )
        await bridge.close()

    async def test_environment_credential_source_is_rejected(self):
        sdk = SimpleNamespace(ClaudeAgentOptions=mock.Mock(), ClaudeSDKClient=mock.Mock())
        bridge = runner.Bridge(mock.AsyncMock())
        with mock.patch.dict(sys.modules, {"claude_agent_sdk": sdk}):
            with self.assertRaisesRegex(runner.BridgeError, "unknown credential_source"):
                await bridge.initialize(
                    {
                        "workspace_id": "fixture-workspace",
                        "credential_source": "environment",
                    }
                )
        sdk.ClaudeSDKClient.assert_not_called()

    async def test_resume_with_only_project_file_tools(self):
        client = SimpleNamespace(connect=mock.AsyncMock(), disconnect=mock.AsyncMock())
        options = mock.Mock()
        read, list_files = "read_project_file", "list_project_files"
        sdk = SimpleNamespace(
            ClaudeAgentOptions=options,
            ClaudeSDKClient=mock.Mock(return_value=client),
            get_session_info=mock.Mock(return_value=object()),
            ToolAnnotations=mock.Mock(),
            create_sdk_mcp_server=mock.Mock(return_value="project server"),
            tool=mock.Mock(return_value=lambda handler: handler),
        )
        session = "42f89cee-0c10-478e-8968-e3f3900642e3"
        bridge = runner.Bridge(mock.AsyncMock())
        with mock.patch.dict(sys.modules, {"claude_agent_sdk": sdk}), mock.patch.dict(os.environ, {}):
            self.assertTrue(await bridge.initialize({
                "text_chat": True,
                "resume": session,
                "workspace_id": "fixture-workspace",
                "tools": [spec(read), spec(list_files)],
            }))
        settings = options.call_args.kwargs
        self.assertTrue(settings["verbatim_prompts"])
        self.assertTrue(settings["strict_mcp_config"])
        self.assertEqual(settings["resume"], session)
        self.assertEqual(settings["tools"], [])
        self.assertEqual(settings["setting_sources"], [])
        self.assertEqual(settings["mcp_servers"], {"berserker": "project server"})
        self.assertEqual(
            settings["allowed_tools"],
            [f"mcp__berserker__{read}", f"mcp__berserker__{list_files}", read, list_files],
        )
        self.assertTrue(sdk.ToolAnnotations.call_args.kwargs["readOnlyHint"])
        await bridge.close()

    async def test_resume_rejects_non_project_tools_and_run_sessions(self):
        sdk = SimpleNamespace(ClaudeAgentOptions=mock.Mock(), ClaudeSDKClient=mock.Mock())
        bridge = runner.Bridge(mock.AsyncMock())
        with mock.patch.dict(sys.modules, {"claude_agent_sdk": sdk}):
            for request in (
                {"text_chat": True, "tools": [spec("read_project_file"), spec("shell")]},
                {"resume": "fixture-session"},
            ):
                with self.assertRaises(runner.BridgeError):
                    await bridge.initialize(request)
        sdk.ClaudeSDKClient.assert_not_called()

    async def test_interrupt_waits_for_the_prompt_to_reach_the_sdk(self):
        client = SimpleNamespace(interrupt=mock.AsyncMock())
        bridge = runner.Bridge(mock.AsyncMock())
        bridge._client = client
        bridge.text_chat = True
        bridge.query_sent.clear()
        interrupt = asyncio.create_task(bridge.interrupt())
        await asyncio.sleep(0)
        client.interrupt.assert_not_awaited()
        bridge.query_sent.set()
        await interrupt
        client.interrupt.assert_awaited_once()


class ToolBatchTests(unittest.IsolatedAsyncioTestCase):
    async def test_concurrent_handlers_emit_one_exact_batch(self):
        events = []
        batches = asyncio.Queue()

        async def emit(message):
            events.append(message)
            if message["type"] == "tools_pending":
                batches.put_nowait(message)

        bridge = runner.Bridge(emit)
        shell = asyncio.create_task(
            bridge._tool_handler("shell")({"command": "echo hi"})
        )
        read = asyncio.create_task(
            bridge._tool_handler("read_file")({"path": "README.md"})
        )

        boundary = await asyncio.wait_for(batches.get(), timeout=1)
        self.assertEqual(boundary, {"type": "tools_pending", "count": 2})
        calls = [event for event in events if event["type"] == "tool_call"]
        self.assertEqual([event["name"] for event in calls], ["shell", "read_file"])
        self.assertEqual(
            [event["type"] for event in events],
            ["diagnostic", "tool_call", "tool_call", "tools_pending"],
        )
        self.assertEqual(events[0]["event"], "tool_batch")
        self.assertEqual(events[0]["tool_names"], ["shell", "read_file"])
        self.assertEqual(events[0]["pending_count"], 2)

        await bridge.deliver_tool_result(
            {
                "type": "tool_result",
                "call_id": calls[0]["call_id"],
                "content": "shell output",
                "is_error": False,
            }
        )
        await bridge.deliver_tool_result(
            {
                "type": "tool_result",
                "call_id": calls[1]["call_id"],
                "content": "read output",
                "is_error": True,
            }
        )
        shell_result, read_result = await asyncio.gather(shell, read)
        self.assertEqual(shell_result["content"][0]["text"], "shell output")
        self.assertFalse(shell_result["is_error"])
        self.assertEqual(read_result["content"][0]["text"], "read output")
        self.assertTrue(read_result["is_error"])
        self.assertEqual(bridge._pending, {})
        self.assertEqual(bridge._unannounced, {})

    async def test_late_serialized_handler_forms_a_new_batch(self):
        events = []
        batches = asyncio.Queue()

        async def emit(message):
            events.append(message)
            if message["type"] == "tools_pending":
                batches.put_nowait(message)

        bridge = runner.Bridge(emit)
        first = asyncio.create_task(
            bridge._tool_handler("shell")({"command": "slow command"})
        )
        self.assertEqual(
            await asyncio.wait_for(batches.get(), timeout=1),
            {"type": "tools_pending", "count": 1},
        )
        first_call = next(event for event in events if event["type"] == "tool_call")
        await bridge.deliver_tool_result(
            {
                "type": "tool_result",
                "call_id": first_call["call_id"],
                "content": "slow result",
                "is_error": False,
            }
        )
        await first

        # This callback represents the SDK dispatching a second model tool use
        # only after the first slow handler returned. It must not be tied to an
        # earlier AssistantMessage or a fixed deadline.
        second = asyncio.create_task(
            bridge._tool_handler("shell")({"command": "second command"})
        )
        self.assertEqual(
            await asyncio.wait_for(batches.get(), timeout=1),
            {"type": "tools_pending", "count": 1},
        )
        second_call = [
            event for event in events if event["type"] == "tool_call"
        ][1]
        await bridge.deliver_tool_result(
            {
                "type": "tool_result",
                "call_id": second_call["call_id"],
                "content": "second result",
                "is_error": False,
            }
        )
        await second
        self.assertEqual(
            [
                event["type"]
                for event in events
                if not (
                    event["type"] == "diagnostic"
                    and event["event"] == "tool_result_received"
                )
            ],
            [
                "diagnostic",
                "tool_call",
                "tools_pending",
                "diagnostic",
                "tool_call",
                "tools_pending",
            ],
        )
        self.assertNotEqual(first_call["call_id"], second_call["call_id"])

    async def test_cancelled_queued_handler_is_never_announced(self):
        events = []

        async def emit(message):
            events.append(message)

        bridge = runner.Bridge(emit)
        await bridge._batch_lock.acquire()
        task = asyncio.create_task(
            bridge._tool_handler("shell")({"command": "never run"})
        )
        await asyncio.sleep(0)
        self.assertEqual(len(bridge._unannounced), 1)

        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await task
        bridge._batch_lock.release()
        await asyncio.sleep(0)

        self.assertEqual(events, [])
        self.assertEqual(bridge._pending, {})
        self.assertEqual(bridge._unannounced, {})

    async def test_close_releases_announced_handler_state(self):
        events = []
        batch = asyncio.Event()

        async def emit(message):
            events.append(message)
            if message["type"] == "tools_pending":
                batch.set()

        bridge = runner.Bridge(emit)
        task = asyncio.create_task(
            bridge._tool_handler("shell")({"command": "still running"})
        )
        await asyncio.wait_for(batch.wait(), timeout=1)
        await bridge.close()
        with self.assertRaises(asyncio.CancelledError):
            await task

        self.assertEqual(
            [event["type"] for event in events],
            ["diagnostic", "tool_call", "tools_pending"],
        )
        self.assertEqual(bridge._pending, {})
        self.assertEqual(bridge._unannounced, {})

    async def test_late_result_for_cancelled_announced_handler_is_consumed(self):
        events = []
        batch = asyncio.Event()

        async def emit(message):
            events.append(message)
            if message["type"] == "tools_pending":
                batch.set()

        bridge = runner.Bridge(emit)
        task = asyncio.create_task(
            bridge._tool_handler("shell")({"command": "already running"})
        )
        await asyncio.wait_for(batch.wait(), timeout=1)
        call_id = next(
            event["call_id"] for event in events if event["type"] == "tool_call"
        )

        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await task
        self.assertIn(call_id, bridge._pending)

        await bridge.deliver_tool_result(
            {
                "type": "tool_result",
                "call_id": call_id,
                "content": "late output",
                "is_error": False,
            }
        )
        self.assertEqual(bridge._pending, {})
        self.assertFalse(any(event["type"] == "error" for event in events))


class _AssistantMessage:
    def __init__(
        self,
        content,
        usage=None,
        parent_tool_use_id=None,
        message_id=None,
        uuid=None,
    ):
        self.content = content
        self.parent_tool_use_id = parent_tool_use_id
        self.usage = usage
        self.message_id = message_id
        self.uuid = uuid


class _ResultMessage:
    def __init__(
        self,
        *,
        is_error=False,
        result=None,
        errors=None,
        subtype="success",
        terminal_reason=None,
        stop_reason="end_turn",
        total_cost_usd=0.01,
        usage=None,
        session_id="fixture-session",
    ):
        self.is_error = is_error
        self.result = result
        self.errors = errors or []
        self.subtype = subtype
        self.terminal_reason = terminal_reason
        self.stop_reason = stop_reason
        self.total_cost_usd = total_cost_usd
        self.usage = usage
        self.session_id = session_id


class _StreamEvent:
    def __init__(self, event=None, parent_tool_use_id=None):
        self.event = event
        self.parent_tool_use_id = parent_tool_use_id


class _TextBlock:
    pass


class _ThinkingBlock:
    pass


class _ToolUseBlock:
    def __init__(self, name):
        self.name = name


class TurnTests(unittest.IsolatedAsyncioTestCase):
    async def result_events(self, result):
        events = []

        async def emit(message):
            events.append(message)

        async def messages():
            yield result

        client = SimpleNamespace(
            query=mock.AsyncMock(),
            receive_response=mock.Mock(side_effect=messages),
        )
        sdk = SimpleNamespace(
            AssistantMessage=_AssistantMessage,
            ResultMessage=_ResultMessage,
            StreamEvent=_StreamEvent,
            TextBlock=_TextBlock,
            ThinkingBlock=_ThinkingBlock,
        )
        bridge = runner.Bridge(emit)
        bridge._client = client
        bridge._sensitive_values = ["wrkspc_private"]
        with mock.patch.dict(sys.modules, {"claude_agent_sdk": sdk}):
            await bridge.turn("test result")
        return events

    async def test_logged_out_result_is_canonical_auth_required(self):
        for usage, cost in (
            (None, 0.0),
            ({"input_tokens": 13, "output_tokens": 2}, 0.25),
        ):
            with self.subTest(usage=usage, cost=cost):
                events = await self.result_events(
                    _ResultMessage(
                        is_error=True,
                        result=(
                            "Not logged in · Please run /login "
                            "wrkspc_private sk-ant-api03-supersecret"
                        ),
                        subtype="error_during_execution",
                        total_cost_usd=cost,
                        usage=usage,
                    )
                )
                done = events[-1]
                self.assertEqual(done["type"], "turn_done")
                self.assertEqual(done["error_kind"], "auth_required")
                self.assertEqual(done["error"], runner.AUTH_REQUIRED_MESSAGE)
                self.assertEqual(done["cost_usd"], cost)
                self.assertIn("bsk-mythos-auth", done["error"])
                self.assertNotIn("/login", done["error"])
                self.assertNotIn("wrkspc_private", done["error"])
                self.assertNotIn("supersecret", done["error"])
                expected_total = 15 if usage else 0
                self.assertEqual(done["usage"]["total_tokens"], expected_total)

    async def test_non_auth_error_is_not_reclassified(self):
        events = await self.result_events(
            _ResultMessage(
                is_error=True,
                result="workspace wrkspc_private rejected the request",
                subtype="error_during_execution",
            )
        )
        done = events[-1]
        self.assertIsNone(done["error_kind"])
        self.assertIn("<redacted>", done["error"])
        self.assertNotIn("wrkspc_private", done["error"])

    def test_auth_classifier_requires_both_vendor_phrases(self):
        self.assertTrue(
            runner._is_auth_required("Not logged in · Please run /login")
        )
        self.assertFalse(runner._is_auth_required("Not logged in"))
        self.assertFalse(runner._is_auth_required("Please run /login"))
        self.assertFalse(runner._is_auth_required("unrelated provider failure"))

    async def test_top_level_assistant_emits_context_and_response_usage(self):
        events = []

        async def emit(message):
            events.append(message)

        usage = {
            "input_tokens": 10,
            "output_tokens": 7,
            "cache_read_input_tokens": 100,
            "cache_creation_input_tokens": 50,
            "cache_creation": {
                "ephemeral_5m_input_tokens": 30,
                "ephemeral_1h_input_tokens": 20,
            },
        }

        async def messages():
            yield _AssistantMessage([], usage=usage)
            yield _ResultMessage()

        client = SimpleNamespace(
            query=mock.AsyncMock(),
            receive_response=mock.Mock(side_effect=messages),
        )
        sdk = SimpleNamespace(
            AssistantMessage=_AssistantMessage,
            ResultMessage=_ResultMessage,
            StreamEvent=_StreamEvent,
            TextBlock=_TextBlock,
            ThinkingBlock=_ThinkingBlock,
        )
        bridge = runner.Bridge(emit)
        bridge._client = client
        bridge.context_window = 1_000_000

        with mock.patch.dict(sys.modules, {"claude_agent_sdk": sdk}):
            await bridge.turn("measure this response")

        self.assertEqual(
            [event["type"] for event in events],
            [
                "diagnostic",
                "context",
                "response_usage",
                "diagnostic",
                "turn_done",
            ],
        )
        self.assertEqual(events[1]["used"], 167)
        self.assertEqual(events[1]["input_tokens"], 160)
        self.assertEqual(events[1]["output_tokens"], 7)
        self.assertEqual(events[2]["usage"]["cache_creation_1h_input_tokens"], 20)

    async def test_duplicate_response_identity_is_emitted_once(self):
        events = []

        async def emit(message):
            events.append(message)

        usage = {"input_tokens": 10, "output_tokens": 7}

        async def messages():
            # message_id wins over a changing SDK-envelope uuid.
            yield _AssistantMessage(
                [], usage=usage, message_id="msg-1", uuid="envelope-1"
            )
            yield _AssistantMessage(
                [], usage=usage, message_id="msg-1", uuid="envelope-2"
            )
            # Equal numeric usage on another response is real traffic.
            yield _AssistantMessage([], usage=usage, message_id="msg-2")
            # uuid is the fallback when the provider id is absent.
            yield _AssistantMessage([], usage=usage, uuid="envelope-3")
            yield _AssistantMessage([], usage=usage, uuid="envelope-3")
            # A shell with no usage does not consume the identity; a later
            # populated envelope for that response still emits once.
            yield _AssistantMessage([], message_id="late-usage")
            yield _AssistantMessage([], usage=usage, message_id="late-usage")
            yield _ResultMessage(usage={"input_tokens": 40, "output_tokens": 28})

        client = SimpleNamespace(
            query=mock.AsyncMock(),
            receive_response=mock.Mock(side_effect=messages),
        )
        sdk = SimpleNamespace(
            AssistantMessage=_AssistantMessage,
            ResultMessage=_ResultMessage,
            StreamEvent=_StreamEvent,
            TextBlock=_TextBlock,
            ThinkingBlock=_ThinkingBlock,
        )
        bridge = runner.Bridge(emit)
        bridge._client = client
        bridge.context_window = 1_000_000

        with mock.patch.dict(sys.modules, {"claude_agent_sdk": sdk}):
            await bridge.turn("deduplicate responses")

        contexts = [event for event in events if event["type"] == "context"]
        response_usages = [
            event for event in events if event["type"] == "response_usage"
        ]
        self.assertEqual(len(contexts), 4)
        self.assertEqual(len(response_usages), 4)
        self.assertEqual(
            sum(event["usage"]["output_tokens"] for event in response_usages),
            28,
        )
        encoded = "\n".join(str(event) for event in events)
        for private_identity in (
            "msg-1",
            "msg-2",
            "envelope-1",
            "envelope-3",
            "late-usage",
        ):
            self.assertNotIn(private_identity, encoded)

    async def test_message_delta_updates_context_and_emits_incremental_output_usage(
        self,
    ):
        events = []

        async def emit(message):
            events.append(message)

        async def messages():
            # Top-level response starts with small Block-1 output_tokens=2.
            yield _StreamEvent(
                {
                    "type": "message_start",
                    "message": {
                        "id": "msg-live",
                        "usage": {
                            "input_tokens": 100,
                            "cache_read_input_tokens": 144_383,
                            "output_tokens": 2,
                        },
                    },
                }
            )
            yield _AssistantMessage(
                [],
                usage={
                    "input_tokens": 100,
                    "cache_read_input_tokens": 144_383,
                    "output_tokens": 2,
                },
                message_id="msg-live",
            )
            # Subagent stream event must be ignored.
            sub_ev = _StreamEvent(
                {"type": "message_delta", "usage": {"output_tokens": 99_999}}
            )
            sub_ev.parent_tool_use_id = "toolu_sub"
            yield sub_ev
            # Final message_delta delivers the real cumulative output_tokens=3420.
            yield _StreamEvent(
                {
                    "type": "message_delta",
                    "delta": {"stop_reason": "end_turn"},
                    "usage": {"output_tokens": 3_420},
                }
            )
            # Duplicate trailing AssistantMessage with same final count emits nothing.
            yield _AssistantMessage(
                [],
                usage={
                    "input_tokens": 100,
                    "cache_read_input_tokens": 144_383,
                    "output_tokens": 3_420,
                },
                message_id="msg-live",
            )
            yield _ResultMessage(
                usage={
                    "input_tokens": 100,
                    "cache_read_input_tokens": 144_383,
                    "output_tokens": 3_420,
                }
            )

        client = SimpleNamespace(
            query=mock.AsyncMock(),
            receive_response=mock.Mock(side_effect=messages),
        )
        sdk = SimpleNamespace(
            AssistantMessage=_AssistantMessage,
            ResultMessage=_ResultMessage,
            StreamEvent=_StreamEvent,
            TextBlock=_TextBlock,
            ThinkingBlock=_ThinkingBlock,
        )
        bridge = runner.Bridge(emit)
        bridge._client = client
        bridge.context_window = 1_000_000

        with mock.patch.dict(sys.modules, {"claude_agent_sdk": sdk}):
            await bridge.turn("streamed response")

        contexts = [event for event in events if event["type"] == "context"]
        response_usages = [
            event for event in events if event["type"] == "response_usage"
        ]
        self.assertEqual(len(contexts), 2)
        self.assertEqual(contexts[-1]["used"], 147_903)
        self.assertEqual(contexts[-1]["input_tokens"], 144_483)
        self.assertEqual(contexts[-1]["output_tokens"], 3_420)
        # Prompt/cache tokens counted once; output tokens sum to exact 3420.
        self.assertEqual(
            sum(e["usage"]["uncached_input_tokens"] for e in response_usages), 100
        )
        self.assertEqual(
            sum(e["usage"]["cache_read_input_tokens"] for e in response_usages),
            144_383,
        )
        self.assertEqual(
            sum(e["usage"]["output_tokens"] for e in response_usages), 3_420
        )

    async def test_response_identity_scope_resets_for_the_next_sdk_turn(self):
        events = []

        async def emit(message):
            events.append(message)

        async def first_messages():
            yield _AssistantMessage(
                [], usage={"input_tokens": 3}, message_id="reused-id"
            )
            yield _ResultMessage()

        async def second_messages():
            yield _AssistantMessage(
                [], usage={"input_tokens": 4}, message_id="reused-id"
            )
            yield _ResultMessage()

        client = SimpleNamespace(
            query=mock.AsyncMock(),
            receive_response=mock.Mock(
                side_effect=[first_messages(), second_messages()]
            ),
        )
        sdk = SimpleNamespace(
            AssistantMessage=_AssistantMessage,
            ResultMessage=_ResultMessage,
            StreamEvent=_StreamEvent,
            TextBlock=_TextBlock,
            ThinkingBlock=_ThinkingBlock,
        )
        bridge = runner.Bridge(emit)
        bridge._client = client
        bridge.context_window = 1_000_000

        with mock.patch.dict(sys.modules, {"claude_agent_sdk": sdk}):
            await bridge.turn("first")
            await bridge.turn("second")

        response_usages = [
            event for event in events if event["type"] == "response_usage"
        ]
        self.assertEqual(len(response_usages), 2)
        self.assertEqual(
            [event["usage"]["uncached_input_tokens"] for event in response_usages],
            [3, 4],
        )

    def test_response_identity_prefers_message_id_then_uuid(self):
        message = _AssistantMessage([], message_id="provider", uuid="sdk")
        self.assertEqual(
            runner._assistant_response_identity(message),
            ("message_id", "provider"),
        )
        message.message_id = None
        self.assertEqual(
            runner._assistant_response_identity(message), ("uuid", "sdk")
        )

    def test_response_identity_cache_is_bounded(self):
        seen = {}
        with mock.patch.object(runner, "MAX_RESPONSE_IDENTITIES", 2):
            for message_id in ("one", "two", "three"):
                identity = runner._assistant_response_identity(
                    _AssistantMessage([], message_id=message_id)
                )
                runner._record_response_output(seen, identity, 1)
        self.assertEqual(list(seen), [("message_id", "two"), ("message_id", "three")])

    async def test_sdk_owned_tool_block_without_handler_completes(self):
        events = []

        async def emit(message):
            events.append(message)

        async def messages():
            yield _AssistantMessage([_ToolUseBlock("mcp__berserker__shell")])
            yield _ResultMessage()

        client = SimpleNamespace(
            query=mock.AsyncMock(),
            receive_response=mock.Mock(side_effect=messages),
        )
        sdk = SimpleNamespace(
            AssistantMessage=_AssistantMessage,
            ResultMessage=_ResultMessage,
            StreamEvent=_StreamEvent,
            TextBlock=_TextBlock,
            ThinkingBlock=_ThinkingBlock,
            ToolUseBlock=_ToolUseBlock,
        )
        bridge = runner.Bridge(emit)
        bridge._client = client
        # Model a configured bridge tool even though the repaired turn parser
        # deliberately no longer keeps or consults an installed-name set.
        bridge._tool_names = {"shell"}

        with mock.patch.dict(sys.modules, {"claude_agent_sdk": sdk}):
            await bridge.turn("invalid SDK-owned call")

        client.query.assert_awaited_once_with("invalid SDK-owned call")
        self.assertEqual(
            [event["type"] for event in events],
            ["diagnostic", "diagnostic", "turn_done"],
        )
        self.assertEqual(events[-1]["stop_reason"], "stop")

    async def test_dropped_sdk_stream_releases_handler_state(self):
        events = []
        announced = asyncio.Event()

        async def emit(message):
            events.append(message)
            if message["type"] == "tools_pending":
                announced.set()

        async def messages():
            if False:
                yield None

        client = SimpleNamespace(
            query=mock.AsyncMock(),
            receive_response=mock.Mock(side_effect=messages),
        )
        sdk = SimpleNamespace(
            AssistantMessage=_AssistantMessage,
            ResultMessage=_ResultMessage,
            StreamEvent=_StreamEvent,
            TextBlock=_TextBlock,
            ThinkingBlock=_ThinkingBlock,
        )
        bridge = runner.Bridge(emit)
        bridge._client = client
        handler = asyncio.create_task(
            bridge._tool_handler("shell")({"command": "unfinished"})
        )
        await asyncio.wait_for(announced.wait(), timeout=1)

        with mock.patch.dict(sys.modules, {"claude_agent_sdk": sdk}):
            with self.assertRaisesRegex(runner.BridgeError, "without a result"):
                await bridge.turn("dropped stream")
        with self.assertRaises(asyncio.CancelledError):
            await handler

        self.assertEqual(
            [event["type"] for event in events],
            ["diagnostic", "tool_call", "tools_pending", "diagnostic"],
        )
        self.assertEqual(bridge._pending, {})
        self.assertEqual(bridge._unannounced, {})


if __name__ == "__main__":
    unittest.main()
