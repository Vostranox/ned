-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Saving or staging work during confirmation blocks a merge or cherry-pick abort.
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("switch", "-q", "-c", "topic")
local topic = r.commit("On topic", { ["a.txt"] = "topic\n" })
r.git("switch", "-q", "main")
local main = r.commit("On main", { ["a.txt"] = "main\n" })
r.open()

for command, stopped in pairs {
  ["git.merge_abort"] = { question = "Abort merge?", args = { "merge", "-q", "topic" }, ref = "MERGE_HEAD" },
  ["git.sequencer_abort"] = {
    question = '"a.txt" — Abort this cherry-pick?',
    args = { "cherry-pick", topic },
    ref = "CHERRY_PICK_HEAD",
  },
} do
  t.eq(t.git.git(r.dir, table.unpack(stopped.args)).code, 1, "it stops on its conflict")
  if stopped.ref == "CHERRY_PICK_HEAD" then
    -- Without an automatic tree Git cannot tell whether an unresolved file was edited.
    r.git("update-ref", "-d", "AUTO_MERGE")
  end
  r.idle()
  r.run(command)
  r.shows(stopped.question)
  r.write("a.txt", "resolved\n")
  t.keys "y"
  r.echoes "a.txt changed meanwhile: nothing was aborted"
  r.idle()
  t.eq(r.read "a.txt", "resolved\n", "the resolution is still there")
  t.ok(r.has(stopped.ref))
  r.run(command)
  r.shows(stopped.question)
  t.keys "y"
  r.eventually(function() return not r.has(stopped.ref) end, "an unchanged one is aborted")
  r.idle()
  t.eq(r.git("rev-parse", "HEAD"), main)
  t.eq(r.read "a.txt", "main\n")
end
