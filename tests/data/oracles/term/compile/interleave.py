import sys, time
for i in range(4):
    print(f"stdout line {i}")
    print(f"stderr line {i}", file=sys.stderr)
    time.sleep(0.15)
