# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
"""The final screen of a recording of tests/data/agents/claude, read from its bytes without a terminal.

The stand-in clears the screen before each of its screens and draws plain lines, so the text after the
last clear is the final screen. Escape sequences or more than ROWS lines there end this with an error.
usage: python3 -I last_screen.py ROWS < RAW > SCREEN
"""
import sys

rows = int(sys.argv[1])
text = sys.stdin.buffer.read().decode().rpartition("\x1b[2J\x1b[H")[2]
lines = [line.rstrip() for line in text.split("\r\n")]
if not text or "\x1b" in text or len(lines) > rows:
    sys.exit("not a recording of the stand-in agent")
lines += [""] * (rows - len(lines))
sys.stdout.buffer.write("".join(f"{y:>3}|{line}\n" for y, line in enumerate(lines)).encode())
