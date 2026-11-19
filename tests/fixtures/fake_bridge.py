"""Deterministic fake sidecar for the Rust bridge tests (no network, no SDK).

Protocol lines are read from stdin. Replies are fixed by the user text so the
tests can assert the Rust side's history and tool handling:
- "fail..."             -> an error event, then exit
- "Replay..." or a replayed transcript -> "replayed" (a restarted session)
- "use-tool"            -> one tool_call + tools_pending, then echoes the result
- "use-two-tools"       -> two tool_calls + tools_pending, then echoes both
- first plain turn      -> thinking "plan" + text "hel"+"lo" + usage total 12
- later plain turns     -> text "second"
"""

from __future__ import annotations

import json
import sys

TOOLS: set[str] = set()
MODE = "idle"
RESULTS: dict[str, str] = {}
TEXT_SESSION = "42f89cee-0c10-478e-8968-e3f3900642e3"


def emit(kind: str, **fields: object) -> None:
    sys.stdout.write(json.dumps({"type": kind, **fields}) + "\n")
    sys.stdout.flush()


def turn_done(
    stop: str = "end_turn",
    cost: float = 0.0001,
    error: str | None = None,
    error_kind: str | None = None,
) -> None:
    emit(
        "turn_done",
        usage={
            "prompt_tokens": 7,
            "completion_tokens": 5,
            "total_tokens": 12,
            "prompt_cache_hit_tokens": 0,
            "prompt_cache_miss_tokens": 7,
        },
        cost_usd=cost,
        stop_reason={"end_turn": "stop"}.get(stop, stop),
        session_id=TEXT_SESSION,
        error=error,
        error_kind=error_kind,
    )


def tool_call(call_id: str, name: str, arguments: dict[str, object]) -> None:
    emit("tool_call", call_id=call_id, name=name, arguments=arguments)


def finish_tool_turn(ids: list[str]) -> None:
    joined = "|".join(RESULTS.get(call_id, "<missing>") for call_id in ids)
    emit("text_delta", text=f"got:{joined}")
    turn_done()


def main() -> int:
    global MODE, RESULTS
    turns = 0
    resumed = False
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        request = json.loads(line)
        kind = request.get("type")

        if kind == "init":
            TOOLS.clear()
            for spec in request.get("tools") or []:
                TOOLS.add(spec["function"]["name"])
            if request.get("text_chat"):
                if TOOLS:
                    emit("error", message="text chat unexpectedly has tools", fatal=True)
                    return 1
                resumed = request.get("resume") == TEXT_SESSION
                emit("ready", resumed=resumed)
            continue
        if kind in {"shutdown", "eof"}:
            return 0
        if kind == "interrupt" and MODE == "waiting-for-interrupt":
            MODE = "idle"
            turn_done(stop="interrupted", cost=0.02)
            continue
        if kind == "tool_result":
            call_id = request.get("call_id")
            if MODE == "await-tool":
                RESULTS[str(call_id)] = str(request.get("content", ""))
                if all(key in RESULTS for key in ("c1",)):
                    MODE = "idle"
                    finish_tool_turn(["c1"])
            elif MODE == "await-two":
                RESULTS[str(call_id)] = str(request.get("content", ""))
                if all(key in RESULTS for key in ("c1", "c2")):
                    MODE = "idle"
                    finish_tool_turn(["c1", "c2"])
            else:
                emit("error", message="unexpected tool_result", fatal=False)
            continue
        if kind != "user":
            emit("error", message=f"unexpected request: {kind}", fatal=False)
            continue

        text = request.get("text", "")
        if text.startswith("fail"):
            emit("error", message="fake failure", fatal=False)
            return 1
        turns += 1
        if text == "wait for interrupt":
            MODE = "waiting-for-interrupt"
            emit("text_delta", text="partial answer")
        elif text.startswith("Replay") or text.startswith("The conversation so far"):
            emit("text_delta", text="replayed")
            turn_done()
        elif resumed:
            emit("text_delta", text=f"resumed:{text}")
            turn_done(cost=0.0001 * (1 + turns))
        elif text.startswith("use-tool"):
            if "shell" not in TOOLS:
                emit("error", message="no shell tool installed", fatal=True)
                return 1
            MODE = "await-tool"
            RESULTS = {}
            tool_call("c1", "shell", {"command": "echo hi"})
            emit("tools_pending", count=1)
        elif text.startswith("use-two-tools"):
            if "shell" not in TOOLS or "read_file" not in TOOLS:
                emit("error", message="tools not installed", fatal=True)
                return 1
            MODE = "await-two"
            RESULTS = {}
            tool_call("c1", "shell", {"command": "echo hi"})
            tool_call("c2", "read_file", {"path": "README.md"})
            emit("tools_pending", count=2)
        elif text.startswith("cost-cap"):
            emit("text_delta", text="spent")
            turn_done(
                stop="error_max_budget_usd",
                cost=0.05,
                error="Error: Exceeded USD budget ($0.05)",
                error_kind="cost_cap",
            )
        elif text.startswith("refuse"):
            emit("refusal", category="cyber")
            emit("text_delta", text="I cannot help with that.")
            turn_done(stop="content_filter")
        elif text.startswith("spend"):
            costs = {1: 5.0, 2: 6.0, 3: 9.0}
            emit("text_delta", text=f"spend{turns}")
            turn_done(cost=costs.get(turns, 9.0))
        elif turns == 1:
            emit("thinking_delta", text="plan")
            emit("text_delta", text="hel")
            emit("text_delta", text="lo")
            turn_done()
        else:
            emit("text_delta", text="second")
            turn_done()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
