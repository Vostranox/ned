-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git
-- The stash file picker preserves path spelling on reopen and stashes only the chosen file.

local t = ned.test
t.scheme "ned-adv360"
local path = t.file("files/base", "base\n")
local dir = path:match("^(.*)/base$")
local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, out.stderr)
  return out.stdout
end
local function press(keys)
  t.keys(keys)
  t.ok(t.git.wait(20000))
  t.settle()
end
local names = { ",", "a", "a,b", "b" }
git("init", "-q", "-b", "main")
for _, name in ipairs(names) do t.file("files/" .. name, "before\n") end
git("add", ".")
git("commit", "-qm", "Base")
for _, name in ipairs(names) do t.file("files/" .. name, "after\n") end
t.lua [[ned.opt.prompt.layout = "list"; require("ned.git.menus")["git.stash"].detail = 5]]
t.git.open(dir)
t.open(path)
press "M-x git.status_dwim RET"
for _, name in ipairs({ ",", "a,b" }) do
  t.lua [[ned.view.current():set_selections({0})]]
  press "z"
  press "P"
  press "- -"
  if name == "a,b" then press "C-n" end
  press "TAB"
  local inserted = t.lua "return ned.picker.session().input"
  t.eq(inserted, name == "," and [["\054"]] or [["a\054b"]], "one reversible file label")
  press "RET"
  t.eq(t.lua "return #ned.menu.args()", 2, "one file after --")
  press "- -"
  t.eq(t.lua "return ned.picker.session().input", inserted, "a path survives reopening")
  press "RET"
  press "P"
  t.eq(git("stash", "show", "--name-only", "-z"), name .. "\0")
  t.eq(git("diff", "--", name), "")
  for _, other in ipairs({ "a", "b" }) do
    t.ok(git("diff", "--", other) ~= "", other .. " stays modified")
  end
end
