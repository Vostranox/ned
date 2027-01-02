-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2027 Vostranox

-- The INI package's commands work without installing the grammar.
local t = ned.test
t.scheme "emacs"
local dir = t.lua "return ned.dirs.config" .. "/pkgs/ini-mode"
t.copy_dir("examples/mode-lua", dir)
assert(t.config(('ned.pkg.add { "ini-mode", dir = %q }'):format(dir)))
t.settle()

local first = "[café]\n\n[unfinished\n[ ]\n[key] = value\n"
t.open(t.file("settings.ini", first .. "  [server] ; comment"))
t.settle()
t.keys "C-g"  -- dismiss the grammar offer
t.settle()
t.eq(t.lua "return ned.mode.current()", "ini")
for _, cmd in ipairs { "ini.sections", "ini.next_section", "ini.previous_section" } do
  t.eq(t.lua(("return ned.command.describe(%q).modes[1]"):format(cmd)), "ini", cmd)
end

t.keys "S-<f9>"
t.expect_echo "2 sections"
t.keys "C-S-<next>"
t.eq(t.lua "return ned.view.current():selections()[1].head", #first)
t.keys "M-x ini.next_section RET"
t.expect_echo "No section after point"
t.keys "C-S-<prior>"
t.eq(t.lua "return ned.view.current():selections()[1].head", 0)
