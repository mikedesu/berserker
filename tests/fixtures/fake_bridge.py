"""Deterministic fake sidecar for the Rust bridge tests (no network, no SDK).

Protocol lines are read from stdin. The replies are fixed by the user text so
the tests can assert the Rust side's history handling:
- "fail..."      -> an error event, then exit
- "Replay..." or a replayed transcript -> "replayed" (a restarted session)
- first turn     -> thinking "plan" + text "hel"+"lo" + usage total 12
- later turns    -> text "second"
"""

from __future__ import annotations

import json
import sys


def emit(kind: str, **fields: object) -> None:
    sys.stdout.write(json.dumps({"type": kind, **fields}) + "\n")
    sys.stdout.flush()


def turn_done(stop: str = "end_turn") -> None:
    emit(
        "turn_done",
        usage={
            "prompt_tokens": 7,
            "completion_tokens": 5,
            "total_tokens": 12,
            "prompt_cache_hit_tokens": 0,
            "prompt_cache_miss_tokens": 7,
        },
        cost_usd=0.0001,
        stop_reason={"end_turn": "stop"}.get(stop, stop),
        session_id="fake-session",
        error=None,
    )


def main() -> int:
    turns = 0
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        request = json.loads(line)
        kind = request.get("type")
        if kind == "init":
            continue
        if kind in {"shutdown", "eof"}:
            return 0
        if kind != "user":
            emit("error", message=f"unexpected request: {kind}", fatal=False)
            continue
        text = request.get("text", "")
        if text.startswith("fail"):
            emit("error", message="fake failure", fatal=False)
            return 1
        turns += 1
        if turns == 1 and not text.startswith(
            ("Replay", "The conversation so far")
        ):
            emit("thinking_delta", text="plan")
            emit("text_delta", text="hel")
            emit("text_delta", text="lo")
            turn_done()
        elif turns == 1:
            emit("text_delta", text="replayed")
            turn_done()
        else:
            emit("text_delta", text="second")
            turn_done()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
