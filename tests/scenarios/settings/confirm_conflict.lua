-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "emacs"
local config = t.lua "return ned.dirs.config"
local path = config .. "/settings.toml"
local function change(name, value)
  t.keys("M-x settings.change RET " .. name .. " RET <home> C-k")
  t.type(value)
  t.keys "RET"
  t.settle()
end

-- Save establishes the TOML baseline. Reload only reads the Lua files.
change("frame.opacity", "70")
change("env.path_append", '["first"]')
t.keys "M-x settings.save RET y"
t.settle()
t.expect_echo_match "^Saved 2 settings"
local original = '[frame]\nopacity = 70\n[env]\npath_append = ["first"]\n'
t.file(config .. "/init.lua", "ned.opt.frame.opacity = 68\n")
t.keys "M-x settings.reload RET"
t.settle()
t.eq(t.lua "return ned.opt.frame.opacity", 68)
change("frame.opacity", "73")
change("env.path_append", '["first", "menu"]')
t.keys "M-x settings.save RET"
t.settle()
local manual = '[frame]\nopacity = 80\n[env]\npath_append = ["first", "hand"]\n'
t.file(path, manual)
t.keys "y"
t.settle()
local file = assert(io.open(path, "rb"))
t.eq(file:read "a", manual)
file:close()
t.expect_echo_match "changed on disk"

-- The saved opacity is still 70 even though init.lua supplied 68.
t.file(path, original)
t.keys "M-x settings.save RET y"
t.settle()
t.expect_echo_match "^Saved 2 settings"

-- A deletion also conflicts, but a different option can still be saved.
change("env.path_append", '["first", "menu", "more"]')
change("frame.opacity", "74")
t.keys "M-x settings.save RET"
t.settle()
t.file(path, "[frame]\nopacity = 73\n")
t.keys "y"
t.settle()
t.expect_echo_match "^Saved 1 setting .*changed on disk"
file = assert(io.open(path, "rb"))
local saved = file:read "a"
file:close()
t.ok(saved:find("opacity = 74", 1, true) and not saved:find("path_append", 1, true), saved)

t.keys "M-x settings.save RET"
t.settle()
assert(os.remove(path))
t.keys "y"
t.settle()
t.expect_echo_match "changed on disk"
t.eq(io.open(path, "rb"), nil)
