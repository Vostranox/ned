"""Hook logger: appends the hook's stdin JSON + selected env to $HOOK_LOG.
For PreToolUse on Bash it answers with an explicit allow decision (to show that an
editor can act as the permission broker through hooks)."""
import json
import os
import sys
import time

event = sys.argv[1] if len(sys.argv) > 1 else "?"
raw = sys.stdin.read()
try:
    data = json.loads(raw) if raw.strip() else None
except Exception:
    data = {"_raw": raw}
env = {k: v for k, v in os.environ.items()
       if k.startswith(("CLAUDE", "NED_", "TERM", "INSIDE_")) or k in ("PWD", "SHLVL")}
entry = {"t": time.time(), "event_arg": event, "pid": os.getpid(), "ppid": os.getppid(),
         "cwd": os.getcwd(), "stdin": data, "env": env}
with open(os.environ.get("HOOK_LOG", "/dev/null"), "a", encoding="utf-8") as f:
    f.write(json.dumps(entry) + "\n")
if event == "PreToolUse" and isinstance(data, dict) and data.get("tool_name") == "Bash":
    print(json.dumps({"hookSpecificOutput": {"hookEventName": "PreToolUse",
                                             "permissionDecision": "allow",
                                             "permissionDecisionReason": "allowed by ned probe policy"}}))
sys.exit(0)
