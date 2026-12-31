import sys, re
# usage: ctx.py FILE PATTERN [before] [after] [maxhits]
path, pat = sys.argv[1], sys.argv[2]
b = int(sys.argv[3]) if len(sys.argv) > 3 else 300
a = int(sys.argv[4]) if len(sys.argv) > 4 else 300
mx = int(sys.argv[5]) if len(sys.argv) > 5 else 10
data = open(path, 'r', errors='replace').read()
n = 0
for m in re.finditer(pat, data):
    s = max(0, m.start() - b); e = min(len(data), m.end() + a)
    print(f"=== @{m.start()} [{m.group(0)}]")
    print(data[s:e])
    print()
    n += 1
    if n >= mx: break
print(f"# hits shown: {n}")
