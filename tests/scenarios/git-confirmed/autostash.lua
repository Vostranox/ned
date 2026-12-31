-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- An active autostash must never select a numbered stash for removal.
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("switch", "-q", "-c", "topic")
r.commit("On topic", { ["a.txt"] = "topic\n" })
r.git("switch", "-q", "main")
r.commit("On main", { ["a.txt"] = "main\n" })
r.write("b.txt", "yesterday\n")
r.git("stash", "push", "-q", "-m", "ordinary")
local ordinary = r.git("rev-parse", "stash@{0}")
r.write("b.txt", "today\n")
t.eq(t.git.git(r.dir, "rebase", "--autostash", "topic").code, 1)
r.open()
t.keys "C-x g"
r.idle()
t.keys "M-2"
r.idle()
local status = t.buffer "repo"
local at = assert(status:find("AUTOSTASH", 1, true), status)
t.lua(("ned.view.current():set_selections({%d})"):format(at - 1))
t.keys "k"
r.echoes "The rebase manages this autostash"
local next_row = assert(status:find("\nstash@{0}", at, true), status)
local select_row = "ned.view.current():set_selections({{head = %d, mark = %d}}, {region = 'active'})"
for _, command in ipairs { "git.stash_drop", "git.stash_apply", "git.stash_pop", "git.stash_branch", "git.stash_branch_here" } do
  for _, forward in ipairs { true, false } do
    local head, mark = at - 1, next_row
    if forward then head, mark = mark, head end
    t.lua(select_row:format(head, mark))
    r.run(command)
    r.echoes "The rebase manages this autostash"
  end
end
t.eq(r.git("rev-parse", "stash@{0}"), ordinary)
