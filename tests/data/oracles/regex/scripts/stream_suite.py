"""Run stream_bench scenarios several times and report medians (machine is shared: medians, not best)."""
import subprocess, re, statistics, sys, os
B = sys.argv[1]  # bench dir
N = int(sys.argv[2]) if len(sys.argv) > 2 else 5
D = os.path.join(B, "..", "data")
scen = [
    ("620k paths, fd-rate stream (3.6M items/s), key every 30 ms, 'share icons png'", ["paths620k.txt", "--rate", "3600000", "--interval", "30", "--query", "share icons png"]),
    ("620k paths, slow walker (200k items/s), key every 60 ms, 'lib py !test'", ["paths620k.txt", "--rate", "200000", "--interval", "60", "--query", "lib py !test"]),
    ("620k paths, all injected at once, key every 30 ms, ',usi'+typing '~shicpng'", ["paths620k.txt", "--rate", "max", "--interval", "30", "--query", "~shicpng"]),
    ("63k grep lines, rg rate (263k lines/s), key every 50 ms, 'defun buffer'", ["grep63k.txt", "--rate", "263000", "--interval", "50", "--query", "defun buffer"]),
]
engines = [("arena orderless engine", ["--engine", "ord"]), ("nucleo-ord, no sort, tick per 16 ms frame", ["--engine", "nuc", "--frame", "16"]), ("nucleo-ord, score sort (nucleo default), tick per frame", ["--engine", "nucsort", "--frame", "16"])]
pat = re.compile(r"latency p50 ([\d.]+) ms, p95 ([\d.]+) ms, max ([\d.]+) ms; superseded (\d+)")
qpat = re.compile(r"frame-quantized \(16 ms frames\) latency p50 ([\d.]+) ms, max ([\d.]+) ms")
tpat = re.compile(r"max ([\d.]+) ms, (\d+) calls > 4 ms")
for title, args in scen:
    print(f"\n### {title}")
    for ename, eargs in engines:
        rows = []
        for _ in range(N):
            out = subprocess.run([os.path.join(B, "target/release/stream_bench"), os.path.join(D, args[0])] + args[1:] + eargs,
                                 capture_output=True, text=True, timeout=120).stdout
            m = pat.search(out); q = qpat.search(out); t = tpat.search(out)
            if m:
                rows.append((float(m[1]), float(m[2]), float(m[3]), int(m[4]), float(q[1]) if q else float('nan'), float(q[2]) if q else float('nan'), float(t[1]) if t else 0.0))
        med = lambda k: statistics.median(r[k] for r in rows)
        print(f"  {ename:<55} raw p50 {med(0):6.2f} p95 {med(1):6.2f} max {med(2):6.2f} ms | superseded keys (median) {med(3):.0f} | shown@16ms-frames p50 {med(4):5.1f} max {med(5):5.1f} | UI tick max {med(6):5.1f} ms   (n={len(rows)})")
