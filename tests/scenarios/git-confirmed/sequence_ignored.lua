-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("switch", "-q", "-c", "topic")
local clash = r.commit("Clash", { ["a.txt"] = "topic\n" })
local add = r.commit("Later", { ["private.log"] = "public\n" })
r.git("rm", "-q", "private.log")
local remove = r.commit("Remove")
r.git("switch", "-q", "main")
local head = r.commit("Main", { ["a.txt"] = "main\n" })
r.write(".git/info/exclude", "*.log\n")
r.open()
for command, later in pairs { ["cherry-pick"] = add, revert = remove } do
  t.eq(t.git.git(r.dir, command, "--no-edit", clash, later).code, 1)
  r.write("private.log", "mine\n")
  r.run "git.sequencer_continue"
  r.echoes "Cannot continue due to unresolved conflicts"
  r.idle()
  for _, action in ipairs { "skip", "continue" } do
    if action == "continue" then
      r.write("a.txt", "resolved\n")
      r.git("add", "a.txt")
    end
    r.run("git.sequencer_" .. action)
    r.echoes '"private.log" would be overwritten'
    r.idle()
    t.eq(r.read("private.log"), "mine\n")
    t.eq(r.git("rev-parse", "HEAD"), head)
    t.ok(r.read(".git/sequencer/todo"))
  end
  r.git(command, "--abort")
end
