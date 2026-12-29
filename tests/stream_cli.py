"""Deterministic stand-ins for the two long-lived CLI protocols in remote.py."""
import json
import os
from pathlib import Path
import sys
import time

root = Path(os.environ["ROOT"])
agent = Path(sys.argv[0]).name
pid = str(os.getpid())


def emit(**v):
    print(json.dumps(v), flush=True)


def log(event):
    with (root / f"{agent}.events").open("a") as out:
        print(event, pid, file=out)


def record(text):
    with (root / f"{agent}.prompts").open("a") as out:
        print(json.dumps(text), file=out)


def notify(method, **params):
    emit(method=method, params=dict(threadId=session, turnId=turn, **params))


if agent == "agy":
    assert "--input-format" in sys.argv and "plan" in sys.argv
    session = sys.argv[sys.argv.index("--resume") + 1] if "--resume" in sys.argv else pid
    emit(event="init", conversation_id=session)
    for line in sys.stdin:
        msg = json.loads(line)
        assert msg["event"] == "user" and msg["message"]["content"]
        record(msg["message"]["content"])
        log("prompt")
        emit(event="step_update", step_update=dict(step_type="agent_response", text_delta="part"))
        while (root / "hold-agy").exists():
            time.sleep(0.02)
        emit(event="result", result=dict(status="SUCCESS", response="agy done", conversation_id=session))
else:
    assert sys.argv[1] == "app-server"
    for line in sys.stdin:
        request = json.loads(line)
        method = request["method"]
        if method == "initialized":
            continue
        params = request["params"]
        num = request["id"]
        log(method)
        if method == "initialize":
            emit(id=num, result={})
        elif method in ("thread/start", "thread/resume"):
            assert params["approvalPolicy"] == "never" and params["sandbox"] == "read-only"
            session = params.get("threadId", pid)
            emit(id=num, result=dict(thread=dict(id=session)))
        elif method == "turn/start":
            assert params["threadId"] == session and params["input"][0]["text"]
            record(params["input"][0]["text"])
            turn = str(num)
            notify("turn/completed", turn=dict(id="old", status="completed"))
            notify("item/agentMessage/delta", itemId="m", delta="part")
            emit(id=num, result=dict(turn=dict(id=turn)))
            if (root / "crash").exists():
                sys.exit(2)
            if not (root / "pause-codex").exists():
                notify("item/completed", item=dict(type="agentMessage", id="m", text="codex done"))
                notify("turn/completed", turn=dict(id=turn, status="completed"))
        elif method == "turn/interrupt":
            assert params == dict(threadId=session, turnId=turn)
            emit(id=num, result={})
        else:
            raise AssertionError(method)

log("eof")
if (root / "ignore-eof").exists():
    time.sleep(15)
