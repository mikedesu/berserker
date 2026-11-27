"""Deterministic fake sidecar for the Rust bridge tests (no network, no SDK).

Protocol lines are read from stdin. Replies are fixed by the user text so the
tests can assert the Rust side's history and tool handling:
- "fail..."             -> an error event, then exit
- "Replay..." or a replayed transcript -> "replayed" (a restarted session)
- "use-tool"            -> one tool_call + tools_pending, then echoes the result
- "use-two-tools"       -> two tool_calls + tools_pending, then echoes both
- "d4 write <path>"     -> write_file then edit_file, or reports read-only
- "d9b cap wrap"        -> one allowed tool, then one forbidden wrap-up tool
- "d9c timeout"         -> shell timeout must arrive as an SDK error, then recover
- "auth-required"       -> a settled SDK auth error; Rust must discard this sidecar
- "inspect project"     -> list the root, read src/main.rs, then echo the excerpt
- "read fixture <path>" -> one scoped read, echoing the result or error
- "inspect past project file limit" -> request enough reads to trigger wrap-up
- first plain turn      -> thinking "plan" + text "hel"+"lo" + usage total 12
- later plain turns     -> text "second"
"""

from __future__ import annotations

import json
import re
import sys

TOOLS: set[str] = set()
MODE = "idle"
RESULTS: dict[str, str] = {}
TEXT_SESSION = "42f89cee-0c10-478e-8968-e3f3900642e3"
PROJECT_TOOLS = {"list_project_files", "read_project_file"}
CONTEXT_WINDOW = 0
PROJECT_TOOL_CALL_LIMIT = 32
D4_PATH = ""


def emit(kind: str, **fields: object) -> None:
    sys.stdout.write(json.dumps({"type": kind, **fields}) + "\n")
    sys.stdout.flush()


def turn_done(
    stop: str = "end_turn",
    cost: float | None = 0.0001,
    error: str | None = None,
    error_kind: str | None = None,
) -> None:
    response_usage(uncached_input=7, output=5)
    if CONTEXT_WINDOW > 0:
        emit(
            "context",
            used=12,
            window=CONTEXT_WINDOW,
            input_tokens=7,
            output_tokens=5,
        )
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


def response_usage(
    *,
    uncached_input: int,
    output: int,
    cache_read: int = 0,
    cache_creation: int = 0,
    cache_creation_5m: int = 0,
    cache_creation_1h: int = 0,
) -> None:
    emit(
        "response_usage",
        usage={
            "uncached_input_tokens": uncached_input,
            "output_tokens": output,
            "cache_read_input_tokens": cache_read,
            "cache_creation_input_tokens": cache_creation,
            "cache_creation_5m_input_tokens": cache_creation_5m,
            "cache_creation_1h_input_tokens": cache_creation_1h,
        },
    )


def tool_call(call_id: str, name: str, arguments: dict[str, object]) -> None:
    emit("tool_call", call_id=call_id, name=name, arguments=arguments)


def finish_tool_turn(ids: list[str]) -> None:
    joined = "|".join(RESULTS.get(call_id, "<missing>") for call_id in ids)
    emit("text_delta", text=f"got:{joined}")
    turn_done()


def main() -> int:
    global MODE, RESULTS, CONTEXT_WINDOW, PROJECT_TOOL_CALL_LIMIT, D4_PATH
    turns = 0
    resumed = False
    wrap_up = False
    max_budget = None
    limit_mode = ""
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
            max_budget = request.get("max_budget_usd")
            CONTEXT_WINDOW = request.get("context_window") or 0
            if request.get("text_chat"):
                if TOOLS and TOOLS != PROJECT_TOOLS:
                    emit("error", message="unexpected tools in saved Mythos chat", fatal=True)
                    return 1
                resumed = request.get("resume") == TEXT_SESSION
                system_prompt = request.get("system_prompt") or ""
                wrap_up = system_prompt.startswith(
                    "Answer the operator's request using"
                )
                limit = re.search(
                    r"Each reply has up to ([1-9][0-9]*) project file calls\.",
                    system_prompt,
                )
                if limit:
                    PROJECT_TOOL_CALL_LIMIT = int(limit.group(1))
                emit("ready", resumed=resumed)
            continue
        if kind in {"shutdown", "eof"}:
            return 0
        if kind == "interrupt" and (
            MODE == "waiting-for-interrupt"
            or MODE.startswith("project-")
            or MODE.startswith("d9b-")
        ):
            emit("diagnostic", event="interrupt_requested")
            emit("diagnostic", event="interrupted")
            if MODE == "project-repeat-limit" and limit_mode == "missing charge":
                MODE = "idle"
                turn_done(stop="interrupted", cost=None)
                continue
            MODE = "idle"
            turn_done(stop="interrupted", cost=0.02)
            continue
        if kind == "tool_result":
            call_id = request.get("call_id")
            if MODE == "project-limit" and str(call_id).startswith("limit-"):
                idx = int(str(call_id).split("-")[-1])
                content = str(request.get("content", ""))
                rejected = request.get("is_error")
                valid = (
                    "fn main()" in content and not rejected
                    if idx < PROJECT_TOOL_CALL_LIMIT
                    else "project file call limit" in content
                    and "Answer the operator's request" in content
                    and rejected
                )
                last_idx = (
                    PROJECT_TOOL_CALL_LIMIT - 1
                    if limit_mode == "exact"
                    else PROJECT_TOOL_CALL_LIMIT
                )
                if idx == last_idx:
                    valid = valid and "Answer the operator's request" in content
                if not valid:
                    emit("error", message="unexpected result at the project call limit", fatal=True)
                    return 1
                if idx == last_idx:
                    if limit_mode in {"", "exact"}:
                        MODE = "idle"
                        emit("text_delta", text="Summary from src/main.rs")
                        turn_done()
                    else:
                        MODE = "project-repeat-limit"
                        tool_call("extra", "read_project_file", {"path": "README.md"})
                        emit("tools_pending", count=1)
            elif MODE == "project-list" and call_id == "list":
                if request.get("is_error") or "src/" not in request.get("content", ""):
                    emit("error", message="project listing did not contain src/", fatal=False)
                    MODE = "idle"
                    continue
                MODE = "project-read"
                tool_call("read", "read_project_file", {"path": "src/main.rs"})
                emit("tools_pending", count=1)
            elif MODE in {"project-read", "project-read-and-wait"} and call_id == "read":
                if MODE == "project-read-and-wait" and not request.get("is_error"):
                    MODE = "waiting-for-interrupt"
                    emit("text_delta", text="unfinished fixture reply")
                    continue
                MODE = "idle"
                prefix = "error" if request.get("is_error") else "got"
                emit("text_delta", text=f"{prefix}:{request.get('content', '')}")
                turn_done(cost=0.0001 * (turns + int(resumed)))
            elif MODE == "await-tool":
                RESULTS[str(call_id)] = str(request.get("content", ""))
                if all(key in RESULTS for key in ("c1",)):
                    MODE = "idle"
                    finish_tool_turn(["c1"])
            elif MODE == "await-two":
                RESULTS[str(call_id)] = str(request.get("content", ""))
                if all(key in RESULTS for key in ("c1", "c2")):
                    MODE = "idle"
                    finish_tool_turn(["c1", "c2"])
            elif MODE == "d4-write" and call_id == "d4-write":
                if request.get("is_error"):
                    emit("error", message="d4 write failed", fatal=True)
                    return 1
                MODE = "d4-edit"
                tool_call(
                    "d4-edit",
                    "edit_file",
                    {
                        "path": D4_PATH,
                        "old_string": "before",
                        "new_string": "after",
                    },
                )
                emit("tools_pending", count=1)
            elif MODE == "d4-edit" and call_id == "d4-edit":
                if request.get("is_error"):
                    emit("error", message="d4 edit failed", fatal=True)
                    return 1
                MODE = "idle"
                emit("text_delta", text="write and edit complete")
                turn_done()
            elif MODE == "d9b-allowed" and call_id == "d9b-allowed":
                if request.get("is_error"):
                    emit("error", message="d9b allowed tool failed", fatal=True)
                    return 1
                MODE = "d9b-wrap-tool"
                tool_call("d9b-denied", "shell", {"command": "echo must-not-run"})
                emit("tools_pending", count=1)
            elif MODE == "d9c-timeout" and call_id == "d9c-timeout":
                content = str(request.get("content", ""))
                if (
                    not request.get("is_error")
                    or "timed out after" not in content
                    or "d9c-partial" not in content
                ):
                    emit("error", message="d9c timeout was not a tool error", fatal=True)
                    return 1
                MODE = "idle"
                emit("text_delta", text="recovered after shell timeout")
                turn_done()
            elif MODE in {"autonomy-progress", "autonomy-park"}:
                expected = "progress" if MODE == "autonomy-progress" else "park"
                if call_id != expected:
                    emit("error", message="unexpected autonomy tool result", fatal=True)
                    return 1
                MODE = "idle"
                prefix = "progress" if expected == "progress" else "parked"
                emit("text_delta", text=f"{prefix}:{request.get('content', '')}")
                turn_done()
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
        assessment = "Self-assessment checkpoint for the harness" in text
        if assessment and "autonomy cap assessment" in text:
            emit("text_delta", text="assessment capped")
            turn_done(
                stop="error_max_budget_usd",
                cost=max_budget or 0.05,
                error="Error: Exceeded USD budget during assessment",
                error_kind="cost_cap",
            )
        elif assessment and "autonomy auth assessment" in text:
            turn_done(
                cost=0.0,
                error=(
                    "Mythos authentication is required. Run `claude auth login "
                    "--console` in another terminal, select the Anthropic Console "
                    "account/workspace with Mythos access, then retry in Berserker."
                ),
                error_kind="auth_required",
            )
        elif assessment and "autonomy refuse assessment" in text:
            emit("refusal", category="cyber")
            emit("text_delta", text="assessment refused")
            turn_done(stop="content_filter")
        elif assessment:
            if "autonomy done" in text:
                status = "complete"
                progress = "confirmed the fixture finding"
                focus = ""
                findings = [
                    {
                        "title": "Fixture finding",
                        "evidence": "reproduced in the deterministic sidecar",
                    }
                ]
            elif "autonomy blocked" in text:
                status = "blocked"
                progress = "operator-only action is required"
                focus = "ask the operator"
                findings = []
            else:
                status = "in_progress"
                progress = "completed one deterministic action"
                focus = (
                    "same fixture lead"
                    if "autonomy pivot" in text
                    else "next fixture action"
                )
                findings = []
            emit(
                "text_delta",
                text=json.dumps(
                    {
                        "status": status,
                        "progress": progress,
                        "next_focus": focus,
                        "findings": findings,
                    },
                    separators=(",", ":"),
                ),
            )
            turn_done()
        elif "autonomy cap work" in text:
            emit("text_delta", text="work capped")
            turn_done(
                stop="error_max_budget_usd",
                cost=max_budget or 0.05,
                error="Error: Exceeded USD budget during work",
                error_kind="cost_cap",
            )
        elif "autonomy auth work" in text or text.startswith("auth-required"):
            turn_done(
                cost=0.0,
                error=(
                    "Mythos authentication is required. Run `claude auth login "
                    "--console` in another terminal, select the Anthropic Console "
                    "account/workspace with Mythos access, then retry in Berserker."
                ),
                error_kind="auth_required",
            )
        elif "autonomy refuse work" in text:
            emit("refusal", category="cyber")
            emit("text_delta", text="work refused")
            turn_done(stop="content_filter")
        elif "autonomy interrupt" in text:
            MODE = "waiting-for-interrupt"
            emit("text_delta", text="partial autonomy work")
        elif "We are stopping now" in text:
            emit("text_delta", text="fixture settlement write-up")
            turn_done()
        elif "autonomy tool progress" in text or "autonomy pivot" in text:
            if "context_usage" not in TOOLS:
                emit("error", message="context_usage tool unavailable", fatal=True)
                return 1
            MODE = "autonomy-progress"
            tool_call("progress", "context_usage", {})
            emit("tools_pending", count=1)
        elif "autonomy park" in text:
            if "park" not in TOOLS:
                emit("error", message="park tool unavailable", fatal=True)
                return 1
            MODE = "autonomy-park"
            tool_call(
                "park",
                "park",
                {
                    "action": "submit fixture report",
                    "reason": "outward-facing submission requires the operator",
                },
            )
            emit("tools_pending", count=1)
        elif wrap_up and turns == 1:
            summary = json.loads(text.rsplit("\n\nUSER: ", 1)[-1])
            evidence = summary["project_evidence"]
            if TOOLS or not any("fn main()" in entry for entry in evidence):
                emit("error", message="tool-free wrap-up did not receive source excerpts", fatal=True)
                return 1
            emit("text_delta", text=f"Tool-free summary from src/main.rs, allowance: {max_budget}")
            turn_done()
        elif text.startswith("inspect past project file limit"):
            MODE = "project-limit"
            limit_mode = text.removeprefix("inspect past project file limit").strip()
            count = (
                PROJECT_TOOL_CALL_LIMIT
                if limit_mode == "exact"
                else PROJECT_TOOL_CALL_LIMIT + 1
            )
            for idx in range(count):
                path = (
                    "src/main.rs"
                    if idx < PROJECT_TOOL_CALL_LIMIT
                    else "README.md"
                )
                tool_call(f"limit-{idx}", "read_project_file", {"path": path})
            emit("tools_pending", count=count)
        elif text == "wait for interrupt":
            MODE = "waiting-for-interrupt"
            emit("text_delta", text="partial answer")
        elif text.startswith("Replay") or text.startswith("The conversation so far"):
            final_user = text.rstrip().rsplit("USER: ", 1)[-1].strip()
            if "d9b cap wrap" in text:
                emit(
                    "text_delta",
                    text="d9b text-only wrap-up" if not TOOLS else "d9b clean resume",
                )
                turn_done()
            elif final_user.startswith("d4 write "):
                if "write_file" not in TOOLS or "edit_file" not in TOOLS:
                    emit("text_delta", text="write tools unavailable")
                    turn_done()
                    continue
                D4_PATH = final_user.removeprefix("d4 write ").strip()
                MODE = "d4-write"
                tool_call(
                    "d4-write",
                    "write_file",
                    {"path": D4_PATH, "content": "before"},
                )
                emit("tools_pending", count=1)
            else:
                suffix = f":allowance:{max_budget}" if "allowance" in text else ""
                emit("text_delta", text=f"replayed{suffix}")
                turn_done()
        elif text == "inspect project" or text.startswith(("read fixture ", "read and wait ")):
            if TOOLS != PROJECT_TOOLS:
                emit("text_delta", text="project tools unavailable")
                turn_done(cost=0.0001 * (turns + int(resumed)))
                continue
            if text == "inspect project":
                MODE = "project-list"
                emit("text_delta", text="Checking project source.")
                tool_call("list", "list_project_files", {})
            else:
                prefix = "read fixture " if text.startswith("read fixture ") else "read and wait "
                MODE = "project-read" if prefix == "read fixture " else "project-read-and-wait"
                tool_call("read", "read_project_file", {"path": text.removeprefix(prefix)})
            emit("tools_pending", count=1)
        elif resumed:
            emit("text_delta", text=f"resumed:{text}")
            turn_done(cost=0.0001 * (1 + turns))
        elif text.startswith("allowance"):
            emit("text_delta", text=f"allowance:{max_budget}")
            turn_done(cost=0.0001)
        elif text.startswith("use-tool"):
            if "shell" not in TOOLS:
                emit("error", message="no shell tool installed", fatal=True)
                return 1
            MODE = "await-tool"
            RESULTS = {}
            response_usage(
                uncached_input=11,
                output=2,
                cache_read=100,
                cache_creation=20,
                cache_creation_5m=20,
            )
            tool_call("c1", "shell", {"command": "echo hi"})
            emit("tools_pending", count=1)
        elif text.startswith("d9b cap wrap"):
            if "shell" not in TOOLS:
                emit("error", message="no shell tool installed", fatal=True)
                return 1
            MODE = "d9b-allowed"
            tool_call("d9b-allowed", "shell", {"command": "echo allowed"})
            emit("tools_pending", count=1)
        elif text.startswith("d9c timeout"):
            if "shell" not in TOOLS:
                emit("error", message="no shell tool installed", fatal=True)
                return 1
            MODE = "d9c-timeout"
            tool_call(
                "d9c-timeout",
                "shell",
                {"command": "printf d9c-partial; sleep 2"},
            )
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
        elif text.startswith("d4 write "):
            if "write_file" not in TOOLS or "edit_file" not in TOOLS:
                emit("text_delta", text="write tools unavailable")
                turn_done()
                continue
            D4_PATH = text.removeprefix("d4 write ").strip()
            MODE = "d4-write"
            tool_call(
                "d4-write",
                "write_file",
                {"path": D4_PATH, "content": "before"},
            )
            emit("tools_pending", count=1)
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
