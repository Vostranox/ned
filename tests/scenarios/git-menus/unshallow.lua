-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
local git, press = h.git, h.press
local wrapper = t.file("change-refspec", [[
case " $* " in
  *" --unshallow "*)
    if test -f .git/change-refspec; then git remote set-branches origin feature/x; fi ;;
esac
]])
t.lua(("ned.opt.git.program = %q"):format(t.proc.script(wrapper, "after_git")))
t.lua [[ require("ned.git.menus")["git.remote"].detail = 7 ]]

local root = h.dir:gsub("\\", "/"):match("^(.*)/demo$")
for _, name in ipairs({ "expand", "changed" }) do
  git("clone", "-q", "--no-local", "--depth=1", "../origin.git", "../" .. name)
  h.dir = root .. "/" .. name
  git("commit", "-qm", "Private", "--allow-empty")
  git("branch", "archive")
  local private = git("rev-parse", "archive")
  git("-C", "../other", "commit", "-qm", "Advance", "--allow-empty")
  git("-C", "../other", "push", "-q")
  git("config", "remote.origin.fetch", "+refs/heads/main:refs/heads/archive")
  if name == "changed" then t.file(h.dir .. "/.git/change-refspec", "") end
  h.status()
  press "M"
  press "z"
  press "y"
  if name == "changed" then
    h.eventually(function() return tostring(t.echo()):find("remote.origin.fetch changed meanwhile", 1, true) end,
      "the config write checks the fetch mapping after the transfer")
  end
  local branch = name == "changed" and "feature/x" or "*"
  local expected = "+refs/heads/" .. branch .. ":refs/remotes/origin/" .. branch
  h.eventually(function() return git("config", "--get-all", "remote.origin.fetch") == expected end, t.screen())
  t.eq(git("rev-parse", "--is-shallow-repository"), "false")
  t.eq(git("rev-parse", "archive"), private)
  t.eq(git("rev-parse", "origin/feature/x"), git("-C", "../origin.git", "rev-parse", "feature/x"))
end
