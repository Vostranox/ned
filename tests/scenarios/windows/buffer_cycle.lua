-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Cycling visits hidden buffers that kill and quit skip (tests/data/oracles/keymap/prevbuf.txt).

local t = ned.test
t.area_keys()

local function shown()
  return t.lua [[
    local b = ned.window.current().buffer
    return b.mode == "dir" and "<dired>" or b.name
  ]]
end

local a = t.file("pb/a.txt", "a\n")
local c = t.file("pb/c.txt", "c\n")
local dir = a:match("^(.*)/[^/]*$")
t.open(a)
t.keys "C-f"
t.open(c)
t.keys "C-x <left>"
t.eq(shown(), "a.txt", "back to the previous file")
t.eq(t.lua "return ned.window.current():selections()[1].head", 1, "where its point was")
t.keys "C-x <left>"
t.eq(shown(), "scratch", "the hidden scratch counts")
t.keys "C-x <right>"
t.eq(shown(), "a.txt", "forward again")

t.lua [[ ned.opt.buffers.cycle_skip = "always" ]]
t.keys "C-x <left>"
t.eq(shown(), "c.txt", "always skips scratch and wraps")
t.keys "C-x <left>"
t.eq(shown(), "a.txt")
t.lua [[ ned.option.reset("buffers.cycle_skip") ]]

t.lua [[ ned.window.current():set_buffer(ned.buffer.create { name = "m", visibility = "hidden" }) ]]
t.lua(([[ ned.dir.open(%q) ]]):format(dir))
t.open(c)
t.eq(shown(), "c.txt")

t.keys "C-x <left>"
t.eq(shown(), "<dired>", "C-x <left> from c.txt (the window showed a.txt m <dired>)")
t.keys "C-x <left>"
t.eq(shown(), "m", "C-x <left> again")
t.keys "C-x <right>"
t.eq(shown(), "<dired>", "C-x <right>")

t.open(c)
t.keys "C-x k RET"
t.eq(shown(), "a.txt", "kill c.txt")
t.lua [[ ned.window.current():set_buffer(ned.buffer.get("m")) ]]
t.lua [[ ned.window.quit() ]]
t.eq(shown(), "a.txt", "quit-window in m")
t.keys "C-x k RET"
t.eq(shown(), "<dired>", "kill a.txt, the last buffer that is not hidden")

-- In a split, ned uses the window's own history. The oracle uses the global buffer list.
local e = t.file("pb/e.txt", "e\n")
t.keys "C-x 2"
t.lua [[ ned.window.current():set_buffer(ned.buffer.get("m")) ]]
t.open(e)
t.keys "C-x o"
t.lua [[ ned.window.current():set_buffer(ned.buffer.create { name = "n", visibility = "hidden" }) ]]
t.lua [[ ned.window.current():set_buffer(ned.buffer.create { name = "k", visibility = "hidden" }) ]]
t.keys "C-x o"
t.eq(shown(), "e.txt", "the first window")
t.keys "C-x k RET"
t.eq(shown(), "m", "two windows: kill e.txt in the first (Emacs: k)")
t.keys "C-x o"
t.eq(shown(), "k", "the second window keeps its buffer")
