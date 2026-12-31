-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- An exact keymap name in the full search selects its row and opens the same page as describe.
local t = ned.test
t.area_keys()
t.resize(180, 44)
t.keys "C-h C-h"
t.type "actions:file"
t.settle()
local card = t.buffer "picker" or ""
t.eq(t.lua "return ned.picker.session().current", "actions:file", card)
t.ok(card:find(" keymap +actions:file +After C%-%. on a file; actions:dir adds to it%."), card)
t.keys "RET"
t.settle()
local page = t.buffer "Help" or ""
t.ok(page:find("The keymap actions:file:", 1, true), page)

t.keys "M-x help.quit RET"
t.keys "M-x help.describe_keymap RET"
t.type "actions:file"
t.settle()
t.keys "RET"
t.settle()
t.eq(t.buffer "Help", page)

t.lua [[ ned.spawn(function() ned.command.run("help.search", { "keymaps" }) end) ]]
t.settle()
local maps = t.buffer "picker" or ""
t.ok(maps:match(" Keymaps %d+ ") and not maps:match(" Commands %d+ "), maps)
t.keys "C-g"
