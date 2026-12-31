"""Summarize a git wrapper log: per phase, list git calls without magit's
constant global arguments, with durations and exit codes."""
import re
import sys

GLOBAL = ("--no-pager --literal-pathspecs -c core.preloadIndex=true "
          "-c log.showSignature=false -c color.ui=false -c color.diff=false "
          "-c diff.noPrefix=false ")
GLOBAL_NO_LIT = GLOBAL.replace("--literal-pathspecs ", "")

def clean(argv):
    if argv.startswith(GLOBAL):
        return "[G] " + argv[len(GLOBAL):]
    if argv.startswith(GLOBAL_NO_LIT):
        return "[G-lit] " + argv[len(GLOBAL_NO_LIT):]
    return argv

def main(path, phases=None, full=False):
    phase = "startup"
    rec = None
    out = []
    counts = {}
    totals = {}
    with open(path, encoding="utf-8", errors="replace") as fh:
        lines = fh.read().split("\n")
    i = 0
    in_dump = False
    while i < len(lines):
        line = lines[i]
        if line.startswith("--- ") and line.endswith("---") and "end" not in line:
            in_dump = True
            if phases is None or phase in phases:
                out.append(line)
            i += 1
            continue
        if in_dump:
            if phases is None or phase in phases:
                out.append("    | " + line)
            if line == "--- end ---":
                in_dump = False
            i += 1
            continue
        if line.startswith("=== PHASE "):
            phase = line[len("=== PHASE "):]
            if phases is None or phase in phases:
                out.append("")
                out.append(line)
        elif line.startswith("=== "):
            if phases is None or phase in phases:
                out.append(line)
        elif line.startswith("T="):
            m = re.match(r"T=(\d+) DUR_MS=(\d+) RC=(\d+) CWD=(.*)", line)
            rec = {"dur": int(m.group(2)), "rc": int(m.group(3)), "cwd": m.group(4), "env": []}
        elif line.startswith("  ARGV:") and rec is not None:
            rec["argv"] = clean(line[len("  ARGV: "):])
        elif line.startswith("  ENV ") and rec is not None:
            if not line.startswith("  ENV INSIDE_EMACS"):
                rec["env"].append(line.strip()[4:])
        elif line.startswith("  STDIN=") and rec is not None:
            rec["stdin"] = line.strip()
        # flush record when next record or marker starts
        nxt = lines[i + 1] if i + 1 < len(lines) else ""
        if rec is not None and "argv" in rec and not nxt.startswith("  "):
            counts[phase] = counts.get(phase, 0) + 1
            totals[phase] = totals.get(phase, 0) + rec["dur"]
            if phases is None or phase in phases:
                extra = ""
                if rec["env"]:
                    extra += "  {" + ", ".join(rec["env"]) + "}"
                if rec.get("stdin"):
                    extra += "  <" + rec["stdin"] + ">"
                cwd = rec["cwd"].split("/git-research/")[-1]
                out.append(f"  rc={rec['rc']:<3} {rec['dur']:>4}ms  {rec['argv']}{extra}"
                           + ("" if cwd.endswith("repos/demo") else f"   (cwd={cwd})"))
            rec = None
        i += 1
    print("\n".join(out))
    print("\n=== Calls per phase (count, summed wrapper ms)")
    for p in counts:
        print(f"  {p:<24} {counts[p]:>4} {totals[p]:>6}")

if __name__ == "__main__":
    args = sys.argv[1:]
    path = args[0]
    phases = set(args[1].split(",")) if len(args) > 1 and args[1] != "all" else None
    main(path, phases)
