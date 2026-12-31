-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("switch", "-q", "-c", "topic")
local clash = r.commit("Clash", { ["a.txt"] = "topic\n" })
local later = r.commit("Later", { later = "later\n" })
r.git("switch", "-q", "main")
local script = r.wrap [[
case " $* " in
  *" config -z --file "*" --get-regexp "*)
    if test -f "$0.fail"; then echo 'error: cannot read options' >&2; exit 1; fi ;;
esac
]]
r.open()

local function decline()
  local stages = r.git("ls-files", "--stage")
  t.eq(r.git("show", ":2:a.txt"), "mine")
  for _, action in ipairs { "skip", "abort" } do
    r.run("git.sequencer_" .. action)
    r.shows('"a.txt" — ' .. (action == "skip" and "Skip and discard changes?" or "Abort this cherry-pick?"))
    t.keys "n"
    r.idle()
    t.eq(r.git("ls-files", "--stage"), stages)
    t.ok(r.read(".git/sequencer/todo"))
  end
end

-- The conflict is untouched, but ours came from the index, not HEAD.
r.write("a.txt", "mine\n")
r.git("add", "a.txt")
t.eq(t.git.git(r.dir, "cherry-pick", "--no-commit", clash, later).code, 1)
decline()
r.git("cherry-pick", "--abort")

-- Saving the starting state must not depend on rereading Git's options.
r.write("a.txt", "mine\n")
r.git("add", "a.txt")
t.file(script .. ".fail", "")
r.run "git.cherry_apply"
r.answer("Apply changes", clash .. "^.." .. later)
r.idle()
t.ok(r.read(".git/sequencer/ned-staged"))
r.run "git.sequencer_abort"
r.echoes "cannot read options"
r.idle()
assert(os.remove(script .. ".fail"))
decline()
