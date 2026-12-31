-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
local press = h.press
local function current()
  return t.lua "return ned.buffer.current().name"
end
t.lua [[ ned.opt.git.side_by_side = "never" ]]
h.status()
press "d t"
h.answer("stash@{0}")
local totals = h.git("diff", "--shortstat", "stash@{0}^2..stash@{0}"):gsub("^%s+", "")
t.ok(totals ~= "" and t.buffer(current()):find(totals, 1, true), t.buffer(current()))
press "d -s t"
h.answer("stash@{0}")
t.ok(not t.buffer(current()):find(totals, 1, true), t.buffer(current()))
h.status()
press "C-x 1 d r"
h.answer("HEAD~2..HEAD")
local diff = current()
local at = assert(t.buffer(diff):find("+more", 1, true)) - 1
t.lua(("ned.view.current():set_selections({%d})"):format(at))
local function visit_other()
  press "RET"
  t.ok(current():find("README.md @", 1, true), current())
  press "q"
  t.eq(current(), diff)
  t.eq(t.lua("return ned.view.current():selections()[1].head"), at)
  press "C-x o"
  t.eq(current(), "demo", "the other window returns to status")
  press "C-x o"
end
visit_other()
press "<backspace>"
t.eq(current(), diff)
t.ok(t.lua [[
  for _, w in ipairs(ned.window.list()) do
    if w.buffer.name:find("README.md @", 1, true) then return true end
  end
]], "the historical file is already in the other window")
visit_other()

-- A same-window visit must leave a later split and its selection alone.
t.scheme "emacs"
press "C-x 1 RET"
t.ok(current():find("README.md @", 1, true), current())
press "C-x 2 C-x o"
t.open(h.dir .. "/a.txt")
t.lua [[ ned.view.current():set_selections({17}) ]]
press "C-x o q"
t.eq(current(), diff)
t.eq(t.lua("return ned.view.current():selections()[1].head"), at)
t.eq(t.lua("return #ned.window.list()"), 2)
press "C-x o"
t.eq(current(), "a.txt")
t.eq(t.lua("return ned.view.current():selections()[1].head"), 17)
press "C-x o"

t.scheme "ned-adv360"
press "D -U 0 RET b"
local locked = current()
press "D"
t.ok(t.lua [[ return table.concat(ned.menu.args()):find("--unified=0", 1, true) ~= nil ]], h.menu())
press "f"
t.ok(current() ~= locked, current())
press "d r"
h.answer("HEAD~2..HEAD")
press "D b"
t.ok(t.buffer(current()):find("+more", 1, true), t.buffer(current()))
press "D -b C-x C-s C-q"
press "D"
t.ok(t.lua [[ return table.concat(ned.menu.args()):find("--ignore-space-change", 1, true) ~= nil ]], h.menu())
