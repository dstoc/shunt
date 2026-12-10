"""Fixed app-server v2 stdio peer. Only fields consumed by this rehearsal are modeled."""
import json
import sys
from pathlib import Path


def expect(method, request_id, params):
    message = {"method": method, "params": params}
    if request_id is not None:
        message["id"] = request_id
    assert json.loads(sys.stdin.readline()) == message, method


def emit(message):
    print(json.dumps(message), flush=True)


def reply(request_id, result):
    emit({"id": request_id, "result": result})


def notify(method, params):
    emit({"method": method, "params": params})


def turn(status, error=None):
    return {"id": "fixture-turn", "items": [], "status": status, "error": error}


def main(case):
    expect("initialize", 1, {"clientInfo": {"name": "shunt_fixture", "version": "1"}})
    if case == "rpc-error":
        emit({"id": 1, "error": {"code": -32603, "message": "synthetic rpc failure"}})
        return
    if case == "wrong-id":
        reply(42, {"userAgent": "fixture/1"})
        return
    reply(1, {"userAgent": "fixture/1"})
    expect("initialized", None, {})
    expect("model/list", 2, {})
    efforts = ["low"] if case == "unsupported" else ["low", "medium"]
    reply(2, {"data": [{"id": "fixture-model", "model": "fixture-model",
                        "defaultReasoningEffort": "low",
                        "supportedReasoningEfforts": [
                            {"reasoningEffort": effort, "description": effort} for effort in efforts
                        ]}], "nextCursor": None})
    if case == "unsupported":
        assert sys.stdin.readline() == ""  # no thread or turn opened
        return
    expect("thread/start", 3, {"model": "fixture-model", "cwd": str(Path.cwd())})
    reply(3, {"thread": {"id": "fixture-thread"}, "model": "fixture-model"})
    notify("thread/started", {"thread": {"id": "fixture-thread"}})
    template = Path(__file__).resolve().parents[3] / "src/context/run-briefing-v1.txt"
    briefing = template.read_text().rstrip("\n").format(
        project='"default"',
        workflow='"Starter"\nWorkflow ID: "66978f1f-b3c7-4f83-8af8-a5a69c2b8b0d"',
        state='"Implement"\nState ID: "b27b9e16-41d0-486a-90cf-b0681f9a0056"',
    )
    expect("turn/start", 4, {"threadId": "fixture-thread", "effort": "medium",
                             "input": [{"type": "text", "text": briefing + "\n\nSynthetic guidance\n\nNo-op protocol rehearsal."}]})
    thread = {"threadId": "fixture-thread"}
    reply(4, {"turn": turn("inProgress")})
    notify("turn/started", {**thread, "turn": turn("inProgress")})
    if case == "early-assertion":
        import time
        Path(sys.argv[2]).touch(exist_ok=False)
        time.sleep(30)
        return
    if case == "interrupted":
        expect("turn/interrupt", 5, {**thread, "turnId": "fixture-turn"})
        # A terminal notification may race the interrupt acknowledgement.
        notify("turn/completed", {**thread, "turn": turn("interrupted")})
        reply(5, {})
        assert sys.stdin.readline() == ""
        return
    else:
        # A last model call and the thread total have deliberately different counts.
        total = {"inputTokens": 17, "cachedInputTokens": 3, "outputTokens": 5,
                 "reasoningOutputTokens": 1, "totalTokens": 22}
        last = {"inputTokens": 6, "cachedInputTokens": 1, "outputTokens": 2,
                "reasoningOutputTokens": 0, "totalTokens": 8}
        notify("thread/tokenUsage/updated", {**thread, "turnId": "fixture-turn",
               "tokenUsage": {"total": total, "last": last, "modelContextWindow": None}})
    if case in {"stale", "stale-only"}:
        for thread_id, turn_id in [("other-thread", "fixture-turn"), ("fixture-thread", "old-turn")]:
            notify("thread/tokenUsage/updated", {"threadId": thread_id, "turnId": turn_id,
                   "tokenUsage": {"total": {"inputTokens": 9999}}})
            notify("turn/completed", {"threadId": thread_id, "turn": {**turn("failed"), "id": turn_id}})
        if case == "stale-only":
            return
        case = "completed"
    if case == "partial":
        sys.stdout.write('{"id":')
        sys.stdout.flush()
        return
    if case == "flood":
        for _ in range(129):
            notify("fixture/heartbeat", {})
        return
    if case == "drop":
        return
    if case == "oversize":
        print("x" * 32769, flush=True)
        return
    error = {"message": "synthetic failure"} if case == "failed" else None
    status = "completed" if case in {"hang", "request"} else case
    notify("turn/completed", {**thread, "turn": turn(status, error)})
    if case == "request":
        # Even after a valid terminal event, the client must reject inbound requests.
        emit({"method": "fixture/unexpected", "id": 9, "params": {}})
    if case == "hang":
        import time
        time.sleep(30)
    assert sys.stdin.readline() == ""


if __name__ == "__main__":
    main(sys.argv[1])
