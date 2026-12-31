"""Drive an interactive program in a PTY with a deadline.

usage: python3 -I drive.py SPEC.json
SPEC: {"argv": [...], "env": {...}, "cwd": "...", "rows": 40, "cols": 120,
       "raw_log": "path", "deadline_s": 90,
       "steps": [ {"wait_s": 6} | {"wait_file_contains": [path, text, timeout_s]} |
                  {"send": "text"} | {"send_keys": "\\r"} | {"mark": "label"} ]}
Writes raw PTY output to raw_log and a plain-text approximation to raw_log + ".txt".
Always kills the child process group at the end.
"""
import fcntl
import json
import os
import pty
import re
import select
import signal
import struct
import sys
import termios
import time

spec = json.load(open(sys.argv[1]))
rows, cols = spec.get("rows", 40), spec.get("cols", 120)
env = dict(spec["env"])
deadline = time.time() + spec.get("deadline_s", 90)
raw = open(spec["raw_log"], "wb")
marks = []

pid, fd = pty.fork()
if pid == 0:
    os.chdir(spec["cwd"])
    os.execvpe(spec["argv"][0], spec["argv"], env)

fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
os.kill(pid, signal.SIGWINCH)
buf = bytearray()


def pump(t):
    end = time.time() + t
    while True:
        rem = end - time.time()
        if rem <= 0 or time.time() > deadline:
            return
        r, _, _ = select.select([fd], [], [], min(rem, 0.1))
        if fd in r:
            try:
                data = os.read(fd, 65536)
            except OSError:
                return
            if not data:
                return
            raw.write(data)
            raw.flush()
            buf.extend(data)
            # answer cursor position / device attribute queries so TUIs don't stall
            if b"\x1b[6n" in data:
                os.write(fd, b"\x1b[1;1R")
            if b"\x1b[c" in data or b"\x1b[0c" in data:
                os.write(fd, b"\x1b[?62;22c")


for step in spec["steps"]:
    if time.time() > deadline:
        break
    if "wait_s" in step:
        pump(step["wait_s"])
    elif "wait_file_contains" in step:
        path, text, to = step["wait_file_contains"]
        end = time.time() + to
        while time.time() < min(end, deadline):
            pump(0.3)
            try:
                if text in open(path, encoding="utf-8", errors="replace").read():
                    break
            except FileNotFoundError:
                pass
    elif "send" in step:
        os.write(fd, step["send"].encode())
        pump(0.05)
    elif "send_keys" in step:
        os.write(fd, step["send_keys"].encode().decode("unicode_escape").encode("latin-1"))
        pump(0.05)
    elif "mark" in step:
        marks.append((step["mark"], len(buf)))
        raw.write(f"\n<<<MARK {step['mark']}>>>\n".encode())

# teardown: SIGHUP then SIGTERM then SIGKILL to the whole process group
for sig in (signal.SIGHUP, signal.SIGTERM, signal.SIGKILL):
    try:
        os.killpg(pid, sig)
    except ProcessLookupError:
        break
    t_end = time.time() + 1.5
    done = False
    while time.time() < t_end:
        try:
            wpid, _ = os.waitpid(pid, os.WNOHANG)
        except ChildProcessError:
            done = True
            break
        if wpid:
            done = True
            break
        pump(0.1)
    if done:
        break

text = buf.decode("utf-8", "replace")
text = re.sub(r"\x1b\[[0-9;?<>=]*[A-Za-z@`~]", "", text)
text = re.sub(r"\x1b\][^\x07\x1b]*(\x07|\x1b\\)", "", text)
text = re.sub(r"\x1b[()][A-Za-z0-9]", "", text)
text = re.sub(r"\x1b[=>78DEHMNOZc]", "", text)
open(spec["raw_log"] + ".txt", "w").write(text)
print(json.dumps({"bytes": len(buf), "marks": marks}))
