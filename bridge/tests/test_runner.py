import asyncio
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


class ToolNameTests(unittest.TestCase):
    def test_only_this_bridge_and_installed_tools_count(self):
        bridge = runner.Bridge(lambda _message: None)
        bridge._tool_names = {"shell"}
        self.assertTrue(bridge._our_tool("mcp__berserker__shell"))
        self.assertTrue(bridge._our_tool("shell"))
        self.assertFalse(bridge._our_tool("mcp__berserker__read_file"))
        self.assertFalse(bridge._our_tool("mcp__other__shell"))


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


if __name__ == "__main__":
    unittest.main()
