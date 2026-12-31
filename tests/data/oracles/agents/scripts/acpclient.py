"""Probe a v1 agent client connection over stdio and log every message.

usage: python3 -I acpclient.py SPEC.json
SPEC: {"argv": [...], "env": {...}, "cwd": "...", "log": "path", "deadline_s": 90,
       "prompt": [ContentBlock...], "permission": "allow_once"|"reject_once",
       "client_caps": {...}}
Answers: session/request_permission (by option kind), fs/read_text_file (serves a
simulated *unsaved buffer*: file content + marker line), fs/write_text_file (logged,
written to <path>.acp-write), terminal/* (real subprocesses, output captured).
"""
import json
import os
import select
import subprocess
import sys
import threading
import time

spec = json.load(open(sys.argv[1]))
logf = open(spec["log"], "w")
t0 = time.time()
deadline = t0 + spec.get("deadline_s", 90)


def log(direction, obj):
    logf.write(json.dumps({"t": round(time.time() - t0, 3), "dir": direction, "msg": obj}) + "\n")
    logf.flush()


proc = subprocess.Popen(spec["argv"], cwd=spec["cwd"], env=spec["env"], stdin=subprocess.PIPE,
                        stdout=subprocess.PIPE, stderr=open(spec["log"] + ".stderr", "w"),
                        start_new_session=True)
next_id = [0]
pending = {}
terminals = {}


def send(obj):
    log("out", obj)
    proc.stdin.write((json.dumps(obj) + "\n").encode())
    proc.stdin.flush()


def request(method, params):
    i = next_id[0]
    next_id[0] += 1
    pending[i] = None
    send({"jsonrpc": "2.0", "id": i, "method": method, "params": params})
    return i


def respond(i, result=None, error=None):
    msg = {"jsonrpc": "2.0", "id": i}
    if error is not None:
        msg["error"] = error
    else:
        msg["result"] = result
    send(msg)


def handle_agent_request(msg):
    m, p, i = msg["method"], msg.get("params", {}), msg["id"]
    if m == "session/request_permission":
        want = spec.get("permission", "allow_once")
        opts = p.get("options", [])
        chosen = next((o for o in opts if o.get("kind") == want), opts[0] if opts else None)
        respond(i, {"outcome": {"outcome": "selected", "optionId": chosen["optionId"]}} if chosen
                else {"outcome": {"outcome": "cancelled"}})
    elif m == "fs/read_text_file":
        try:
            content = open(p["path"]).read() + "# <unsaved line served by ned buffer>\n"
            respond(i, {"content": content})
        except Exception as e:
            respond(i, error={"code": -32002, "message": f"resource not found: {e}"})
    elif m == "fs/write_text_file":
        open(p["path"] + ".acp-write", "w").write(p["content"])
        respond(i, {})
    elif m == "terminal/create":
        tid = f"term_{len(terminals) + 1}"
        envv = dict(os.environ)
        for kv in p.get("env", []):
            envv[kv["name"]] = kv["value"]
        tp = subprocess.Popen([p["command"], *p.get("args", [])], cwd=p.get("cwd") or spec["cwd"], env=envv,
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        terminals[tid] = {"proc": tp, "out": b""}

        def reader(t=terminals[tid]):
            for chunk in iter(lambda: t["proc"].stdout.read1(4096), b""):
                t["out"] += chunk
        threading.Thread(target=reader, daemon=True).start()
        respond(i, {"terminalId": tid})
    elif m == "terminal/output":
        t = terminals[p["terminalId"]]
        rc = t["proc"].poll()
        res = {"output": t["out"].decode("utf-8", "replace"), "truncated": False}
        if rc is not None:
            res["exitStatus"] = {"exitCode": rc, "signal": None}
        respond(i, res)
    elif m == "terminal/wait_for_exit":
        t = terminals[p["terminalId"]]
        rc = t["proc"].wait(timeout=30)
        respond(i, {"exitCode": rc, "signal": None})
    elif m in ("terminal/kill", "terminal/release"):
        t = terminals.get(p["terminalId"])
        if t and t["proc"].poll() is None:
            t["proc"].kill()
        respond(i, {})
    else:
        respond(i, error={"code": -32601, "message": f"method not found: {m}"})


buf = b""
state = {"phase": "init", "session": None, "prompt_id": None, "done": False}


def on_response(msg):
    i = msg.get("id")
    if state["phase"] == "init" and i == 0:
        state["phase"] = "new"
        request("session/new", {"cwd": spec["cwd"], "mcpServers": spec.get("mcp_servers", [])})
    elif state["phase"] == "new" and i == 1:
        if "error" in msg:
            state["done"] = True
            return
        state["session"] = msg["result"]["sessionId"]
        state["phase"] = "prompt"
        state["prompt_id"] = request("session/prompt", {"sessionId": state["session"], "prompt": spec["prompt"]})
    elif state["phase"] == "prompt" and i == state["prompt_id"]:
        state["done"] = True


request("initialize", {"protocolVersion": spec.get("protocol_version", 1),
                       "clientCapabilities": spec.get("client_caps", {"fs": {"readTextFile": True, "writeTextFile": True},
                                                                       "terminal": True}),
                       "clientInfo": {"name": "ned-probe", "title": "ned probe", "version": "0.1.0"}})
while time.time() < deadline and not state["done"]:
    r, _, _ = select.select([proc.stdout], [], [], 0.2)
    if not r:
        if proc.poll() is not None:
            break
        continue
    data = os.read(proc.stdout.fileno(), 65536)
    if not data:
        break
    buf += data
    while b"\n" in buf:
        line, buf = buf.split(b"\n", 1)
        if not line.strip():
            continue
        try:
            msg = json.loads(line)
        except Exception:
            log("in-raw", line.decode("utf-8", "replace"))
            continue
        log("in", msg)
        if "method" in msg and "id" in msg:
            handle_agent_request(msg)
        elif "method" in msg:
            pass
        else:
            on_response(msg)
time.sleep(1.0)
try:
    os.killpg(proc.pid, 15)
    proc.wait(timeout=5)
except Exception:
    try:
        os.killpg(proc.pid, 9)
    except Exception:
        pass
log("exit", {"returncode": proc.poll(), "done": state["done"]})
