import json
from pathlib import Path
import re
import sys
import time

root = Path(sys.argv[1])
turn = 0
tools = sys.argv[sys.argv.index("--tools") + 1].split(",") if "--tools" in sys.argv else []
model = (root / "reported-model").read_text() if (root / "reported-model").exists() else "synthetic-model"


def sandbox_settings():
    """Returns whether a `--settings` on the command line turns the command sandbox on."""
    for at, arg in enumerate(sys.argv[:-1]):
        if arg == "--settings":
            try:
                if json.loads(sys.argv[at + 1]).get("sandbox", {}).get("enabled") is True:
                    return True
            except (ValueError, AttributeError):
                pass
    return False


def own_server():
    """The app's MCP server as `init` lists it, unless the command line names no server at all."""
    if "--mcp-config" in sys.argv:
        overlay = json.loads(Path(sys.argv[sys.argv.index("--mcp-config") + 1]).read_text())
        if overlay.get("mcpServers") == {}:
            return []
    return [{"name": "agent_terminal", "status": "connected"}]


servers = own_server()
sandbox = sandbox_settings()
with (root / "launches.ndjson").open("a") as launches:
    launches.write(json.dumps({"sandbox": sandbox}) + "\n")


def result_text():
    """The task's answer: a test's own (`task-result`), else the fixed one."""
    path = root / "task-result"
    return path.read_text(encoding="utf-8") if path.exists() else "Synthetic delegated result."


def record(direction, frame):
    with (root / "frames.ndjson").open("a") as log:
        log.write(json.dumps({"dir": direction, "frame": frame}) + "\n")


def emit(frame):
    record("out", frame)
    print(json.dumps(frame), flush=True)


for line in sys.stdin:
    frame = json.loads(line)
    record("in", frame)
    if frame.get("type") == "control_request":
        request = frame.get("request", {})
        emit({"type": "control_response", "response": {
            "subtype": "success", "request_id": frame["request_id"],
            "response": {"models": [{"value": "synthetic-model",
                                       "displayName": "Synthetic"}]}}})
        if request.get("subtype") == "interrupt" and not (root / "ignore-interrupt").exists():
            emit({"type": "result", "subtype": "error_during_execution",
                  "is_error": True, "result": "interrupted"})
    elif frame.get("type") == "user":
        turn += 1
        text = frame.get("message", {}).get("content", "")
        bootstrap = "startup check" in text
        if not bootstrap and (root / "silent-task").exists():
            continue
        if not bootstrap and (root / "task-edits").exists():
            for name, edited in json.loads((root / "task-edits").read_text()).items():
                Path(name).write_text(edited)
        init_tools = tools + (["Agent"] if (root / "bad-init").exists() else [])
        if (root / "bridge-tool").exists():
            init_tools = init_tools + ["mcp__agent_terminal__cross_agent_capabilities"]
        emit({"type": "system", "subtype": "init", "session_id": "synthetic-session",
              "model": model, "cwd": str(root), "tools": init_tools,
              "sandbox_enabled": sandbox,
              "mcp_servers": servers})
        emit({"type": "user", "isReplay": True, "message": {"role": "user", "content": text}})
        if bootstrap and (root / "bootstrap-tool").exists():
            emit({"type": "assistant", "message": {"id": f"a-{turn}", "role": "assistant",
                  "model": model, "content": [{"type": "tool_use", "id": "illegal",
                  "name": "Read", "input": {"file_path": "file"}}]}})
        else:
            answer = {"type": "assistant", "message": {"id": f"a-{turn}", "role": "assistant",
                      "model": model, "content": [{"type": "text",
                      "text": "OK" if bootstrap else result_text()}]}}
            if (root / "task-result").exists():
                answer["uuid"] = f"u-{turn}"
            emit(answer)
        failure = re.search(r"\[fail: (.*?)\]", text)
        if failure and not bootstrap:
            emit({"type": "result", "subtype": "error_during_execution", "is_error": True,
                  "session_id": "synthetic-session", "errors": [failure.group(1)]})
            continue
        if "[die]" in text and not bootstrap:
            sys.exit(3)
        while bootstrap and (root / "hold-bootstrap").exists():
            time.sleep(0.01)
        while "[until go]" in text and not bootstrap and not (root / "go").exists():
            time.sleep(0.01)
        if bootstrap or not re.search(r"\bhold\b", text):
            done = {"type": "result", "subtype": "success", "is_error": False,
                    "session_id": "synthetic-session",
                    "result": "OK" if bootstrap else result_text()}
            if not bootstrap and (root / "turn-usage").exists():
                done.update(json.loads((root / "turn-usage").read_text()))
            emit(done)
