"""Probe Claude Code's SDK stream-json control protocol (stdin/stdout NDJSON).
usage: python3 -I sdkprobe.py SPEC.json   (same env/cwd fields as acpclient.py)"""
import json
import os
import select
import subprocess
import sys
import time

spec = json.load(open(sys.argv[1]))
log = open(spec["log"], "w")
t0 = time.time()


def L(d, m):
    log.write(json.dumps({"t": round(time.time() - t0, 3), "dir": d, "msg": m}) + "\n")
    log.flush()


p = subprocess.Popen(spec["argv"], cwd=spec["cwd"], env=spec["env"], stdin=subprocess.PIPE,
                     stdout=subprocess.PIPE, stderr=open(spec["log"] + ".stderr", "w"), start_new_session=True)


def send(m):
    L("out", m)
    p.stdin.write((json.dumps(m) + "\n").encode())
    p.stdin.flush()


send({"type": "control_request", "request_id": "init_1",
      "request": {"subtype": "initialize",
                  "hooks": {"Stop": [{"matcher": None, "hookCallbackIds": ["cb_stop"]}],
                            "PreToolUse": [{"matcher": "Edit", "hookCallbackIds": ["cb_pre_edit"]}]}}})
sent_prompt = False
buf = b""
deadline = t0 + spec.get("deadline_s", 60)
done = False
while time.time() < deadline and not done:
    r, _, _ = select.select([p.stdout], [], [], 0.2)
    if not r:
        if p.poll() is not None:
            break
        continue
    data = os.read(p.stdout.fileno(), 65536)
    if not data:
        break
    buf += data
    while b"\n" in buf:
        line, buf = buf.split(b"\n", 1)
        if not line.strip():
            continue
        try:
            m = json.loads(line)
        except Exception:
            L("in-raw", line.decode("utf-8", "replace"))
            continue
        L("in", m)
        if m.get("type") == "control_response" and not sent_prompt:
            sent_prompt = True
            send({"type": "user", "message": {"role": "user", "content": "NED_PROBE_EDIT please change x"},
                  "parent_tool_use_id": None})
        elif m.get("type") == "control_request":
            req = m["request"]
            rid = m["request_id"]
            if req.get("subtype") == "can_use_tool":
                send({"type": "control_response", "response": {"subtype": "success", "request_id": rid,
                      "response": {"behavior": "allow", "updatedInput": req.get("input", {})}}})
            elif req.get("subtype") == "hook_callback":
                send({"type": "control_response", "response": {"subtype": "success", "request_id": rid,
                      "response": {}}})
            else:
                send({"type": "control_response", "response": {"subtype": "error", "request_id": rid,
                      "error": "unsupported"}})
        elif m.get("type") == "result":
            done = True
try:
    p.stdin.close()
    p.wait(timeout=5)
except Exception:
    try:
        os.killpg(p.pid, 9)
    except Exception:
        pass
L("exit", {"rc": p.poll()})
