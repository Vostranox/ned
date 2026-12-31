-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

local t = ned.test
t.scheme "emacs"
local dir = t.lua "return ned.dirs.config" .. "/pkgs/ini-mode"
t.copy_dir("examples/mode-lua", dir)
assert(t.config(('ned.pkg.add { "ini-mode", dir = %q }'):format(dir)))
t.settle()
t.open(t.file("one.ini", "[section]\n"))
t.settle()
local function asks()
  return t.screen():gsub("%s", ""):find("Trustit?", 1, true) ~= nil
end
t.ok(asks(), t.screen())
t.keys "C-g"
t.settle()
t.keys "M-x pkg.reload RET ini-mode RET"
t.settle()
t.ok(not asks(), t.screen())
t.ok(not (t.buffer("Messages") or ""):find("Cannot install the INI grammar", 1, true))
t.keys "M-x language.install RET ini RET"
t.settle()
t.ok(asks(), "an explicit retry still asks")
t.advance(600)
t.keys "n"
t.settle()
local function failures()
  return select(2, (t.buffer("Messages") or ""):gsub("Cannot install the INI grammar", ""))
end
local before = failures()
t.keys "M-x settings.reload RET"
t.settle()
t.ok(not asks(), t.screen())
t.eq(failures(), before, "a reload must not report another failed install")
