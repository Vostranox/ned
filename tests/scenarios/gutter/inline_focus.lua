-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

-- A preview can finish in a visible window after focus moved to its neighbour.
local t = ned.test
t.area_keys()
local h = dofile(t.root() .. "/tests/scenarios/gutter/support/line_ends.lua")
local dir, path = h.repository("preview", h.numbered("\n"))
h.edit(path, h.numbered("\n", { [3] = "three" }))
t.open(path)
h.expect_bars(dir, "3", "one edit")
h.go(3)
t.lua [[
  original = ned.window.current()
  original:split("right"):select()
  ned.spawn(function() ned.command.run("git.hunk_show", {}, { view = original }) end)
]]
local function shown()
  return t.lua [[ return #ned.decor.namespace("git-gutter-inline"):get(original.buffer, { view = original }) > 0 ]]
end
h.wait_until(shown)
t.ok(shown(), "the original window has its preview")
t.ok(t.lua [[ return ned.keymap.lookup("r").cmd ~= "git.peek_revert" ]], "the neighbour keeps its keys")

t.keys "C-x v *"
h.wait_until(function() return t.lua [[ return ned.keymap.lookup("r").cmd == "git.peek_revert" ]] end)
t.lua [[ ned.spawn(function() ned.command.run("git.hunk_show", {}, { view = original }) end) ]]
h.wait_until(function() return not shown() end)
t.ok(not shown(), "the original window hid its preview")
t.eq(t.lua [[ return ned.keymap.lookup("r").cmd ]], "git.peek_revert", "the selected preview still has its keys")
