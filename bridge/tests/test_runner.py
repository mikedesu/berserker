import os
import unittest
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


class HeaderTests(unittest.TestCase):
    def test_workspace_header_is_added_and_replaced(self):
        with mock.patch.dict(
            os.environ,
            {"ANTHROPIC_CUSTOM_HEADERS": "anthropic-workspace-id: old\nx-other: keep"},
            clear=False,
        ):
            headers = runner._custom_headers("wrkspc_new")
        lines = headers.splitlines()
        self.assertIn("x-other: keep", lines)
        self.assertIn("anthropic-workspace-id: wrkspc_new", lines)
        self.assertNotIn("anthropic-workspace-id: old", lines)
        self.assertEqual(len(lines), 2)

    def test_existing_headers_are_preserved(self):
        with mock.patch.dict(
            os.environ, {"ANTHROPIC_CUSTOM_HEADERS": "x-other: keep"}, clear=False
        ):
            headers = runner._custom_headers("wrkspc_new")
        self.assertIn("x-other: keep", headers)
        self.assertIn("anthropic-workspace-id: wrkspc_new", headers)


if __name__ == "__main__":
    unittest.main()
