-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
local git, press = h.git, h.press
local top = h.dir:gsub("[/\\]demo$", "")
git("worktree", "add", "-q", "../linked", "feature/x")
git("worktree", "add", "-qb", "nested", "nested")
git("worktree", "lock", "nested")
git("worktree", "add", "-qb", "replacement", "../replacement")
git("worktree", "add", "-qb", "away", "../away")
git("worktree", "lock", "../away")
assert(os.rename(top .. "/away", top .. "/moved"))
h.status()
press "y"
press "y"
local pos = assert(t.buffer("refs: demo"):find("away", 1, true)) - 1
t.lua(("ned.view.current():set_selections({%d})"):format(pos))
local function prompt()
  press "Z"
  press "- s"
  press "g"
  h.eventually(function() return t.lua "return ned.picker.session() ~= nil" end, "worktree prompt")
end
local function visit(target, name)
  prompt()
  local default = t.lua "return ned.picker.session().current"
  t.ok(not default:find("away", 1, true), t.screen())
  h.answer(target)
  h.eventually(function() return t.lua("return ned.buffer.current().name") == name end, t.screen())
end
local function refused(target, source)
  h.answer(target)
  h.eventually(function()
    return tostring(t.echo()):find("No applicable worktree", 1, true)
  end, "refuse the replacement of " .. target)
  t.eq(t.lua("return ned.buffer.current().name"), source)
end
visit("linked", "linked")

-- Discovery in the empty directory would find the parent checkout.
local nested = h.dir .. "/nested"
prompt()
assert(os.rename(nested, top .. "/saved"))
assert(os.remove(t.file(nested .. "/empty", "")))
refused("nested", "linked")

-- A different linked checkout can have the same common directory and commit.
assert(os.rename(nested, top .. "/empty"))
assert(os.rename(top .. "/saved", nested))
prompt()
assert(os.rename(nested, top .. "/saved"))
assert(os.rename(top .. "/replacement", nested))
refused("nested", "linked")

visit("demo", "demo")
t.ok(t.lua [[
  for _, w in ipairs(ned.window.list()) do
    if w.buffer.name == "refs: demo" then return true end
  end
  return false
]], t.screen())

-- Another repository can reuse the locked worktree's path while the prompt is open.
assert(os.rename(top .. "/moved", top .. "/away"))
prompt()
assert(os.rename(top .. "/away", top .. "/moved"))
git("-C", "../other", "worktree", "add", "-qb", "unrelated", "../away")
refused("away", "demo")
