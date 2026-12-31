-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
t.scheme "emacs"
local original = t.buffer("a.txt")
t.type "extra"
local edited = t.buffer("a.txt")
t.ok(edited ~= original)
g.command("git.commit")
g.wait(function() return (t.buffer("menu") or ""):find("^Commit\n") end, "Commit opens over the edit")
t.keys "C-n C-x u"
t.eq(t.buffer("a.txt"), edited, "the menu prefix does not reach Undo")
t.eq(t.lua [[ return ned.keymap.lookup("C-x s").cmd ]], "menu.set")
t.eq(t.lua [[ return ned.keymap.lookup("C-x C-f").cmd ]], "file.find")
t.eq(t.lua [[ return ned.keymap.lookup("RET").cmd ]], "menu.push_item")
t.keys "RET"
t.eq(t.lua [[ return table.concat(ned.menu.args()) ]], "--all")
t.keys "C-g C-x u"
t.eq(t.buffer("a.txt"), original, "Undo works after quitting the menu")
