-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: git

local t = ned.test
t.lua [[ ned.opt.language.cc_program = "no-grammar-compiler" ]]
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("switch", "-qc", "topic")
r.commit("Topic", { topic = "one\n" })
r.git("switch", "-q", "main")
local tip = r.commit("Mine", { mine = "two\n" })
r.open()
r.run "git.status_dwim"
r.idle()
local function plan()
  t.keys "r - i u"
  r.answer("Change upstream of main to", "topic")
  r.eventually(function() return t.lua("return ned.buffer.current().name") == "git-rebase-todo" end, "plan")
end
local function untracked()
  t.eq(t.git.git(r.dir, "config", "--get", "branch.main.merge").code, 1)
  t.eq(t.git.git(r.dir, "config", "--get", "branch.main.remote").code, 1)
end

plan()
t.keys "C-c C-k"
r.idle()
t.eq(r.git("rev-parse", "main"), tip)
untracked()

-- An edit stop exits successfully with the rebase still open.
plan()
t.keys "m C-c C-c"
r.idle()
t.ok(r.read(".git/rebase-merge/head-name"))
untracked()
r.run "git.rebase_abort"
r.idle()
t.eq(r.git("rev-parse", "HEAD"), tip)
untracked()

t.keys "r u"
r.answer("Change upstream of main to", "topic")
r.idle()
t.eq(r.git("rev-parse", "main^"), r.git("rev-parse", "topic"))
t.eq(r.git("config", "branch.main.merge"), "refs/heads/topic")

-- A conflict exits unsuccessfully and the user finishes the same rebase later.
r.git("branch", "--unset-upstream", "main")
r.git("switch", "-qc", "clash")
r.commit("Other", { ["a.txt"] = "other\n" })
r.git("switch", "-q", "main")
local mine = r.commit("Mine", { ["a.txt"] = "mine\n" })
-- The repository can be idle between checking revisions, running rebase
-- and installing the upstream. Wait for the command to finish all three.
local function resume(command, changed)
  t.lua(([[
    resumed = nil
    ned.spawn(function()
      resumed, reason = pcall(ned.command.run, %q)
    end)
  ]]):format(command))
  r.eventually(function() return t.lua "return resumed ~= nil" end, command .. " finishes")
  local message = t.lua "return tostring(reason)"
  t.eq(t.lua "return resumed", not changed, message)
  if changed then t.ok(message:find("rebase target changed meanwhile", 1, true), message) end
  r.idle()
end
for _, action in ipairs { "continue", "skip", "changed" } do
  t.keys "g"
  r.idle()
  t.keys "r u"
  r.answer("Change upstream of main to", "clash")
  r.idle()
  t.eq(r.git("rev-parse", "REBASE_HEAD"), mine)
  untracked()
  if action == "continue" then
    r.write("a.txt", "resolved\n")
    r.git("add", "a.txt")
  elseif action == "changed" then
    r.git("branch", "--set-upstream-to=topic", "main")
  end
  resume(action == "continue" and "git.rebase_continue" or "git.rebase_skip", action == "changed")
  t.eq(r.git("branch", "--show-current"), "main")
  local target = action == "changed" and "topic" or "clash"
  t.eq(r.git("config", "branch.main.merge"), "refs/heads/" .. target)
  if action == "continue" then t.eq(r.read("a.txt"), "resolved\n") end
  if action ~= "changed" then
    r.git("branch", "--unset-upstream", "main")
    r.git("reset", "--hard", mine)
  end
end
