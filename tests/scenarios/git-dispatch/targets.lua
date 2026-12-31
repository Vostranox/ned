-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

-- Dispatch uses the originating window even when the command picker opens it.
local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
t.resize(160, 50)
t.lua [[ ned.opt.git.side_by_side = "never"; ned.opt.prompt.layout = "list" ]]
t.git.open(h.dir)

local function point(row, after)
  local text = t.lua "return ned.buffer.current():text()"
  local from = after and assert(text:find(after, 1, true)) or 1
  local pos = assert(text:find(row, from, true), row .. "\n" .. text) - 1
  t.lua(("ned.view.current():set_selections({%d})"):format(pos))
end

local function check(key, expected)
  for _, via in ipairs { key, "M-x", "click" } do
    if via == "click" then
      t.keys "M-x"
      t.type "git.dispatch"
      t.settle()
      t.click { buffer = "completions", row = 0, col = 3 }
      h.settle()
    elseif via == "M-x" then
      h.press "M-x git.dispatch RET"
    else
      h.press(key)
    end
    local menu = h.menu()
    t.ok(menu:find("^Dispatch\n"), t.screen())
    t.eq(menu:find("Applying changes", 1, true) ~= nil, expected, via .. "\n" .. menu)
    for letter in ("3Naksuv"):gmatch(".") do
      local found = t.lua(("return ned.keymap.lookup(%q)"):format(letter))
      t.eq(found.map, "menu:git.dispatch", via .. " " .. letter)
      if expected then
        t.eq(found.cmd, "menu.dispatch", letter)
      else
        t.ok(found.undefined, letter)
      end
    end
    h.press "C-g"
  end
end

for _, scheme in ipairs { "ned-adv360", "emacs" } do
  t.scheme(scheme)
  t.open(h.dir .. "/a.txt")
  h.settle()
  check(scheme == "emacs" and "M-m g m" or "SPC m h", false)
  h.press "M-x git.status_dwim RET"
  h.press "M-4"
  point("Add helper")
  check("h", false)
  point("Add helper", "Unmerged into")
  check("h", false)
  for _, row in ipairs {
    "Untracked files", "new.txt", "Unstaged changes", "modified   a.txt", "+line 3 changed", "Staged changes",
  } do
    point(row)
    check("h", true)
  end
  h.press "M-x git.diff_unstaged RET"
  point("+line 3 changed")
  check("h", true)
  h.press "q"
end
