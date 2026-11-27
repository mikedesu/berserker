import json
import unittest

from berserker_bridge import protocol


class ParseRequestTests(unittest.TestCase):
    def test_accepts_every_documented_request(self):
        for kind in protocol.REQUEST_TYPES:
            message = protocol.parse_request(json.dumps({"type": kind}))
            self.assertEqual(message["type"], kind)

    def test_rejects_unknown_type(self):
        with self.assertRaises(protocol.ProtocolError):
            protocol.parse_request('{"type":"launch_missiles"}')

    def test_rejects_non_object_and_bad_json(self):
        with self.assertRaises(protocol.ProtocolError):
            protocol.parse_request("[]")
        with self.assertRaises(protocol.ProtocolError):
            protocol.parse_request("{not json")

    def test_rejects_missing_type(self):
        with self.assertRaises(protocol.ProtocolError):
            protocol.parse_request('{"text":"hi"}')


class EncodeTests(unittest.TestCase):
    def test_round_trips_unicode_without_escaping(self):
        line = protocol.encode(protocol.text_delta("héllo — 世界"))
        self.assertTrue(line.endswith("\n"))
        self.assertIn("héllo — 世界", line)
        self.assertEqual(
            json.loads(line), {"type": "text_delta", "text": "héllo — 世界"}
        )

    def test_every_event_has_documented_shape(self):
        events = [
            protocol.text_delta("x"),
            protocol.thinking_delta("y"),
            protocol.context(
                350_000,
                1_000_000,
                input_tokens=300_000,
                output_tokens=50_000,
            ),
            protocol.response_usage_from_sdk(
                {"input_tokens": 3, "output_tokens": 2}
            ),
            protocol.tool_call("c1", "shell", {"cmd": "id"}),
            protocol.tools_pending(1),
            protocol.diagnostic(
                "tool_batch",
                tool_names=["shell"],
                call_ids=["c1"],
                pending_count=1,
            ),
            protocol.refusal("cyber"),
            protocol.turn_done(),
            protocol.error("boom", fatal=True),
        ]
        for event in events:
            self.assertIn(event["type"], protocol.EVENT_TYPES)
            self.assertEqual(json.loads(protocol.encode(event)), event)

    def test_diagnostic_shape_cannot_carry_payload_text(self):
        event = protocol.diagnostic(
            "error", pending_count=2, fatal=False, error_kind="BridgeError: secret"
        )
        self.assertEqual(event["error_kind"], "BridgeErrorsecret")
        self.assertNotIn("message", event)
        self.assertNotIn("prompt", event)
        self.assertNotIn("arguments", event)
        self.assertNotIn("result", event)
        with self.assertRaises(protocol.ProtocolError):
            protocol.diagnostic("arbitrary_payload_event")

    def test_error_event_carries_only_a_sanitized_kind(self):
        event = protocol.error(
            "authenticate externally", fatal=True, error_kind="auth required: secret"
        )
        self.assertEqual(
            event,
            {
                "type": "error",
                "message": "authenticate externally",
                "fatal": True,
                "error_kind": "authrequiredsecret",
            },
        )


class TurnDoneTests(unittest.TestCase):
    def test_defaults_are_complete_usage(self):
        event = protocol.turn_done()
        self.assertEqual(event["usage"]["total_tokens"], 0)
        for key in (
            "prompt_tokens",
            "completion_tokens",
            "prompt_cache_hit_tokens",
            "prompt_cache_miss_tokens",
        ):
            self.assertEqual(event["usage"][key], 0)
        self.assertIsNone(event["error"])
        self.assertIsNone(event["error_kind"])

    def test_stop_reason_is_normalized(self):
        cases = {
            "end_turn": "stop",
            "stop_sequence": "stop",
            "max_tokens": "length",
            "tool_use": "tool_calls",
            "refusal": "content_filter",
            "aborted_streaming": "interrupted",
            "something_new": "something_new",
            None: None,
        }
        for raw, want in cases.items():
            self.assertEqual(protocol.normalize_stop_reason(raw), want)


class UsageTests(unittest.TestCase):
    def test_sums_anthropic_input_counters(self):
        usage = protocol.usage_from_sdk(
            {
                "input_tokens": 10,
                "cache_read_input_tokens": 100,
                "cache_creation_input_tokens": 5,
                "output_tokens": 7,
            }
        )
        self.assertEqual(usage["prompt_tokens"], 115)
        self.assertEqual(usage["completion_tokens"], 7)
        self.assertEqual(usage["total_tokens"], 122)
        self.assertEqual(usage["prompt_cache_hit_tokens"], 100)
        self.assertEqual(usage["prompt_cache_miss_tokens"], 15)

    def test_missing_and_bogus_values_are_zero(self):
        self.assertEqual(protocol.usage_from_sdk(None)["total_tokens"], 0)
        usage = protocol.usage_from_sdk(
            {"input_tokens": True, "output_tokens": "9", "cache_read_input_tokens": -1}
        )
        self.assertEqual(usage["prompt_tokens"], 0)
        self.assertEqual(usage["completion_tokens"], 0)

    def test_response_usage_preserves_pricing_buckets(self):
        event = protocol.response_usage_from_sdk(
            {
                "input_tokens": 10,
                "output_tokens": 7,
                "cache_read_input_tokens": 100,
                "cache_creation_input_tokens": 50,
                "cache_creation": {
                    "ephemeral_5m_input_tokens": 30,
                    "ephemeral_1h_input_tokens": 20,
                },
            }
        )
        self.assertEqual(
            event,
            {
                "type": "response_usage",
                "usage": {
                    "uncached_input_tokens": 10,
                    "output_tokens": 7,
                    "cache_read_input_tokens": 100,
                    "cache_creation_input_tokens": 50,
                    "cache_creation_5m_input_tokens": 30,
                    "cache_creation_1h_input_tokens": 20,
                },
            },
        )

    def test_response_usage_ignores_empty_or_malformed_readings(self):
        for raw in (None, [], "usage", {}, {"input_tokens": True}):
            self.assertIsNone(protocol.response_usage_from_sdk(raw))

    def test_context_uses_latest_response_including_cache_and_output(self):
        event = protocol.context_from_sdk(
            {
                "input_tokens": 10,
                "cache_read_input_tokens": 340_000,
                "cache_creation_input_tokens": 5_000,
                "output_tokens": 20,
            },
            1_000_000,
        )
        self.assertEqual(
            event,
            {
                "type": "context",
                "used": 345_030,
                "window": 1_000_000,
                "input_tokens": 345_010,
                "output_tokens": 20,
            },
        )

    def test_context_split_is_all_or_nothing_and_must_sum_to_used(self):
        legacy = protocol.context(12, 1_000_000)
        partial = protocol.context(12, 1_000_000, input_tokens=7)
        mismatched = protocol.context(
            12, 1_000_000, input_tokens=7, output_tokens=4
        )
        for event in (legacy, partial, mismatched):
            self.assertNotIn("input_tokens", event)
            self.assertNotIn("output_tokens", event)

    def test_context_ignores_unknown_or_malformed_readings(self):
        usage = {"input_tokens": 10}
        for window in (None, 0, -1, 1.5, True, "1000000"):
            self.assertIsNone(protocol.context_from_sdk(usage, window))
        for raw in (None, [], "usage", {"input_tokens": -1}):
            self.assertIsNone(protocol.context_from_sdk(raw, 1_000_000))


if __name__ == "__main__":
    unittest.main()
