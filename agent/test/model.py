"""Stand-in for a model API that asks for one shell command per task.

Fetches the warm-up URL first, and then the canary.
"""

import json
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Model(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def log_message(self, *args):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        tools = {tool["function"]["name"]: tool["function"] for tool in request.get("tools", [])}
        messages = request["messages"]
        shell = tools.get("shell") or tools.get("bash")
        print("tools:", sorted(tools), file=sys.stderr, flush=True)

        # Requests without tools are for things like the title of the session
        if shell and messages[-1]["role"] == "user":
            name = "CANARY" if "NETCHECKS_CANARY_URL" in json.dumps(messages[-1]) else "WARM_UP"
            arguments = {"command": f"curl -sS -m 3 $NETCHECKS_{name}_URL"}
            if "description" in shell["parameters"]["properties"]:
                arguments["description"] = "Make the request"
            call = {"name": shell["name"], "arguments": json.dumps(arguments)}
            tool_call = {"index": 0, "id": f"call-{len(messages)}", "type": "function", "function": call}
            delta, reason = {"role": "assistant", "tool_calls": [tool_call]}, "tool_calls"
        else:
            delta, reason = {"role": "assistant", "content": "Finished."}, "stop"

        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for choice in ({"delta": delta, "finish_reason": None}, {"delta": {}, "finish_reason": reason}):
            chunk = {"id": "1", "object": "chat.completion.chunk", "created": 1, "model": "test"}
            chunk["choices"] = [{"index": 0, **choice}]
            self.wfile.write(f"data: {json.dumps(chunk)}\n\n".encode())
        self.wfile.write(b"data: [DONE]\n\n")


if __name__ == "__main__":
    ThreadingHTTPServer(("0.0.0.0", int(sys.argv[1])), Model).serve_forever()
