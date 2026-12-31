-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("switch", "-q", "-c", "topic")
local clash = r.commit("Clash", { ["a.txt"] = "topic\n" })
local later = r.commit("Later", { later = "later\n" })
r.git("switch", "-q", "main")
local head = r.commit("Main", { ["a.txt"] = "main\n" })
t.eq(t.git.git(r.dir, "cherry-pick", clash, later).code, 1)
local script = r.wrap([[
case " $* " in
  *" config -z --file "*" --get-regexp "*)
    if test -f "$0.fail"; then echo 'error: cannot read options' >&2; exit 1; fi ;;
esac
]])
r.open()

-- An error from config can have the same exit code as an absent key.
t.file(script .. ".fail", "")
for _, action in ipairs { "continue", "skip", "abort" } do
  r.run("git.sequencer_" .. action)
  r.echoes "cannot read options"
  r.idle()
  t.ok(r.read(".git/sequencer/todo"))
end
assert(os.remove(script .. ".fail"))

-- A moved HEAD makes Git clear the todo and exit zero without rewinding.
r.write(".git/sequencer/abort-safety", clash .. "\n")
r.run "git.sequencer_abort"
r.echoes "Not rewinding"
r.idle()
t.eq(r.read(".git/sequencer/todo"), nil)
t.eq(r.git("rev-parse", "HEAD"), head)
