-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Stopping stash application must suppress the usual retry without the index.
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local script = r.wrap [[
case " $* " in
  *" stash apply "*)
    echo apply >>"$0.log"
    trap 'exit 130' INT TERM
    while [ -f "$0.hold" ]; do sleep 0.05; done ;;
esac
]]
r.write("a.txt", "stashed\n")
r.git("stash", "push", "-q", "-m", "work")
r.open()
local function applies()
  local file = io.open(script .. ".log")
  local text = file and file:read "a" or ""
  if file then file:close() end
  return select(2, text:gsub("apply\n", ""))
end

for n, command in ipairs { "git.stash_apply", "git.stash_pop" } do
  t.file("wrapped-git.hold", "")
  r.run(command)
  r.answer("stash (default stash@{0})", "")
  r.eventually(function() return applies() == n end, "Git was asked to apply the stash")
  r.run "git.process_kill"
  r.shows "Kill git stash apply"
  t.keys "y"
  t.settle()
  t.advance(6000)
  r.echoes "stash apply stopped"
  assert(os.remove(script .. ".hold"))
  r.idle()
  t.advance(1000)
  r.idle()
  t.eq(applies(), n, "it is not applied again")
  t.eq(r.read "a.txt", "a\n", "the work tree is as it was")
  t.eq(r.git("stash", "list", "--format=%gs"), "On main: work", "and the stash is kept")
end
