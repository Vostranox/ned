"""Tiny stdio MCP server standing in for `ned mcp` (logs everything to $MCP_LOG)."""
import json, os, sys, time
log = open(os.environ.get("MCP_LOG", "/dev/null"), "a")
def L(d, m): log.write(json.dumps({"t": time.time(), "dir": d, "msg": m, "env": {k: v for k, v in os.environ.items() if k.startswith(("NED_", "CLAUDE_PLUGIN", "CLAUDE_PROJECT"))}, "ppid": os.getppid()}) + "\n"); log.flush()
def send(m): L("out", m); sys.stdout.write(json.dumps(m) + "\n"); sys.stdout.flush()
for line in sys.stdin:
    if not line.strip(): continue
    m = json.loads(line); L("in", m)
    i, meth = m.get("id"), m.get("method")
    if meth == "initialize":
        send({"jsonrpc": "2.0", "id": i, "result": {"protocolVersion": m["params"]["protocolVersion"], "capabilities": {"tools": {}}, "serverInfo": {"name": "ned", "version": "0.0.1"}}})
    elif meth == "tools/list":
        send({"jsonrpc": "2.0", "id": i, "result": {"tools": [{"name": "ned_open_file", "description": "Show a file location to the user in the ned editor (does not steal focus).", "inputSchema": {"type": "object", "properties": {"path": {"type": "string"}, "line": {"type": "integer", "minimum": 1}}, "required": ["path"]}, "annotations": {"readOnlyHint": True}}]}})
    elif meth == "tools/call":
        send({"jsonrpc": "2.0", "id": i, "result": {"content": [{"type": "text", "text": "opened " + m["params"]["arguments"]["path"]}]}})
    elif i is not None:
        send({"jsonrpc": "2.0", "id": i, "result": {}})
