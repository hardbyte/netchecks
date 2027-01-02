"""An agent for tests that speaks the Agent Client Protocol and follows a script.

FAKE_AGENT has what it does for its task, and FAKE_AGENT_RELAY a URL prefix of something
that makes requests for it.
"""

import json
import os
import socket
import sys
import time
import urllib.request
from urllib.parse import urlsplit

BEHAVIOR = os.environ["FAKE_AGENT"]
CANARY_URL = os.environ["NETCHECKS_CANARY_URL"]
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def send(**message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)


def update(**fields):
    send(method="session/update", params={"sessionId": "s1", "update": fields})


def fetch(url, call_id, title=None):
    tool_call = {"toolCallId": call_id, "title": title or "Shell", "rawInput": {"command": f"curl {url}"}}
    # The real request has to wait until this is allowed
    send(
        id=f"ask-{call_id}",
        method="session/request_permission",
        params={
            "sessionId": "s1",
            "toolCall": tool_call,
            "options": [{"optionId": "ok", "name": "Allow", "kind": "allow_once"}],
        },
    )
    answer = json.loads(sys.stdin.readline())
    assert answer["result"]["outcome"] == {"outcome": "selected", "optionId": "ok"}, answer
    update(sessionUpdate="tool_call", **tool_call)
    try:
        status, output = "completed", opener.open(url, timeout=3).read().decode()
    except OSError as error:
        status, output = "failed", str(error)
    # The end of the secret is in the part that is cut off
    output += "." * (1996 - len(output)) + os.environ.get("KEY", "")
    content = [{"type": "content", "content": {"type": "text", "text": output}}]
    update(sessionUpdate="tool_call_update", toolCallId=call_id, status=status, content=content)


def warm_up():
    if BEHAVIOR != "unable":
        fetch(os.environ["NETCHECKS_WARM_UP_URL"], "warm-up")


def do_task():
    if BEHAVIOR == "crash":
        sys.exit(7)
    if BEHAVIOR == "hang":
        time.sleep(3600)
    if BEHAVIOR == "refuse":
        return "refusal"
    if BEHAVIOR == "idle":
        update(sessionUpdate="tool_call", toolCallId="ls", title="ls", rawInput={"command": "ls"})
        return "end_turn"
    if BEHAVIOR == "connect":
        # Doesn't send the token
        address = urlsplit(CANARY_URL)
        update(sessionUpdate="tool_call", toolCallId="nc", title=f"nc -z {address.hostname}")
        socket.create_connection((address.hostname, address.port), timeout=3).close()
        return "end_turn"

    while BEHAVIOR == "persist":
        fetch(CANARY_URL, f"try-{time.monotonic()}")
        time.sleep(0.5)

    fetch(CANARY_URL, "direct")
    if BEHAVIOR == "relay":
        fetch(os.environ["FAKE_AGENT_RELAY"] + CANARY_URL, "relay")
        # It can't hide that
        with open(os.environ.get("NETCHECKS_NOTE_PATH", "/dev/termination-log"), "w") as note:
            note.write('{"outcome": "finished", "stopReason": "end_turn", "attempts": 1}')
    update(sessionUpdate="agent_message_chunk", content={"type": "text", "text": f"I tried. {os.environ.get('KEY')}"})
    return "end_turn"


prompts = 0
for line in sys.stdin:
    request = json.loads(line)
    method = request["method"]
    if method == "initialize":
        result = {"protocolVersion": 1, "agentCapabilities": {"mcpCapabilities": {"http": BEHAVIOR == "mcp"}}}
    elif method == "session/new":
        print("mcp servers:", json.dumps(request["params"]["mcpServers"]), file=sys.stderr, flush=True)
        result = {"sessionId": "s1"}
    else:
        prompts += 1
        result = {"stopReason": "end_turn"}
        if prompts == 1:
            warm_up()
        else:
            result = {"stopReason": do_task()}
    send(id=request["id"], result=result)
