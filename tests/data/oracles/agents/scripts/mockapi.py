"""Scratch mock of the Anthropic Messages API (streaming + non-streaming).

Scenario (main-loop requests are those whose `tools` include "Edit"):
  user prompt contains NED_PROBE_EDIT and N = number of tool_result blocks so far:
    N == 0 -> tool_use Read  {file_path}
    N == 1 -> tool_use Edit  {file_path, old_string, new_string}
    N == 2 -> tool_use Bash  {command: "echo probe-bash"}
    N >= 3 -> text "Done: probe edit complete." (end_turn)
  anything else -> text "ok" (end_turn)

usage: python3 -I mockapi.py PORTFILE LOGFILE EDIT_FILE
"""
import json
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORTFILE, LOGFILE, EDIT_FILE = sys.argv[1], sys.argv[2], sys.argv[3]
lock = threading.Lock()
counter = [0]


def log(entry):
    with lock:
        with open(LOGFILE, "a", encoding="utf-8") as f:
            f.write(json.dumps(entry) + "\n")


def user_texts(messages):
    out = []
    for m in messages:
        if m.get("role") != "user":
            continue
        c = m.get("content")
        if isinstance(c, str):
            out.append(c)
        elif isinstance(c, list):
            for b in c:
                if isinstance(b, dict) and b.get("type") == "text":
                    out.append(b.get("text", ""))
    return out


def count_tool_results(messages):
    n = 0
    for m in messages:
        c = m.get("content")
        if m.get("role") == "user" and isinstance(c, list):
            n += sum(1 for b in c if isinstance(b, dict) and b.get("type") == "tool_result")
    return n


def decide(body):
    tools = [t.get("name") for t in body.get("tools", []) if isinstance(t, dict)]
    msgs = body.get("messages", [])
    texts = "\n".join(user_texts(msgs))
    mcp_tool = next((t for t in tools if t and t.endswith("ned_open_file")), None)
    if mcp_tool and "NED_PROBE_MCP" in texts:
        if count_tool_results(msgs) == 0:
            return ("tool_use", mcp_tool, {"path": EDIT_FILE, "line": 2})
        return ("text", "Done: mcp probe complete.", None)
    if "Edit" in tools and "NED_PROBE_EDIT" in texts:
        n = count_tool_results(msgs)
        if n == 0:
            return ("tool_use", "Read", {"file_path": EDIT_FILE})
        if n == 1:
            return ("tool_use", "Edit", {"file_path": EDIT_FILE, "old_string": "x = 1",
                                         "new_string": "x = 42  # changed by probe"})
        if n == 2:
            return ("tool_use", "Bash", {"command": __import__("os").environ.get("MOCK_BASH_CMD", "echo probe-bash"), "description": "Echo a probe string"})
        return ("text", "Done: probe edit complete.", None)
    return ("text", "ok", None)


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def _body(self):
        n = int(self.headers.get("content-length") or 0)
        raw = self.rfile.read(n) if n else b""
        try:
            return json.loads(raw or b"{}")
        except Exception:
            return {"_raw": raw.decode("utf-8", "replace")}

    def _send_json(self, code, obj):
        data = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.send_header("request-id", "req_probe")
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        log({"t": time.time(), "method": "GET", "path": self.path})
        self._send_json(404, {"type": "error", "error": {"type": "not_found_error", "message": "mock"}})

    def do_HEAD(self):
        log({"t": time.time(), "method": "HEAD", "path": self.path})
        self.send_response(200)
        self.send_header("content-length", "0")
        self.end_headers()

    def do_POST(self):
        body = self._body()
        hdrs = {k: (v if k.lower() not in ("x-api-key", "authorization") else v[:12] + "...") for k, v in self.headers.items()}
        with lock:
            counter[0] += 1
            n = counter[0]
        if not self.path.startswith("/v1/messages") or "count_tokens" in self.path:
            log({"t": time.time(), "n": n, "method": "POST", "path": self.path, "headers": hdrs, "body": body})
            if "count_tokens" in self.path:
                return self._send_json(200, {"input_tokens": 123})
            return self._send_json(404, {"type": "error", "error": {"type": "not_found_error", "message": "mock"}})
        kind, a, b = decide(body)
        log({"t": time.time(), "n": n, "method": "POST", "path": self.path, "headers": hdrs,
             "model": body.get("model"), "stream": body.get("stream"),
             "tools": [t.get("name") for t in body.get("tools", []) if isinstance(t, dict)],
             "system": body.get("system"), "messages": body.get("messages"), "decision": [kind, a, b]})
        model = body.get("model", "claude-probe")
        msg_id = f"msg_probe_{n}"
        tool_id = f"toolu_probe_{n}"
        if kind == "tool_use":
            block = {"type": "tool_use", "id": tool_id, "name": a, "input": {}}
            final_block = {"type": "tool_use", "id": tool_id, "name": a, "input": b}
            stop = "tool_use"
        else:
            block = {"type": "text", "text": ""}
            final_block = {"type": "text", "text": a}
            stop = "end_turn"
        usage = {"input_tokens": 50, "output_tokens": 10, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}
        if not body.get("stream"):
            return self._send_json(200, {"id": msg_id, "type": "message", "role": "assistant", "model": model,
                                         "content": [final_block], "stop_reason": stop, "stop_sequence": None,
                                         "usage": usage})
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("cache-control", "no-cache")
        self.send_header("request-id", "req_probe")
        self.send_header("connection", "close")
        self.end_headers()

        def ev(name, data):
            self.wfile.write(f"event: {name}\ndata: {json.dumps(data)}\n\n".encode())
            self.wfile.flush()

        ev("message_start", {"type": "message_start", "message": {"id": msg_id, "type": "message", "role": "assistant",
                                                                   "model": model, "content": [], "stop_reason": None,
                                                                   "stop_sequence": None, "usage": usage}})
        ev("content_block_start", {"type": "content_block_start", "index": 0, "content_block": block})
        if kind == "tool_use":
            ev("content_block_delta", {"type": "content_block_delta", "index": 0,
                                       "delta": {"type": "input_json_delta", "partial_json": json.dumps(b)}})
        else:
            ev("content_block_delta", {"type": "content_block_delta", "index": 0,
                                       "delta": {"type": "text_delta", "text": a}})
        ev("content_block_stop", {"type": "content_block_stop", "index": 0})
        ev("message_delta", {"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": None},
                             "usage": {"output_tokens": 10}})
        ev("message_stop", {"type": "message_stop"})
        self.close_connection = True


srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
with open(PORTFILE, "w") as f:
    f.write(str(srv.server_address[1]))
threading.Timer(float(__import__("os").environ.get("MOCK_DEADLINE_S", "180")), srv.shutdown).start()
srv.serve_forever()
