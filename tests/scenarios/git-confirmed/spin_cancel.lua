-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
t.lua [[ ned.opt.language.cc_program = "no-grammar-compiler" ]]
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
t.lua(("ned.opt.project.trusted_dirs = { %q }"):format(r.top))
r.git("branch", "base")
r.git("rm", "b.txt")
local head = r.commit("Selected", { selected = "tip\n" })
r.open()
r.run "git.status_dwim"
r.idle()
local function spin(name)
  t.keys "A - e n"
  r.answer("Move cherry", "HEAD")
  r.answer("Create branch from 1 cherry", name)
  r.answer("starting at", "base")
  r.eventually(function() return t.lua("return ned.buffer.current().name") == "COMMIT_EDITMSG" end, "message")
end

spin("spun")
t.keys "C-c C-k"
r.idle()
t.eq(r.git("branch", "--show-current"), "main")
t.eq(r.git("rev-parse", "main"), head)
t.ok(not r.has("refs/heads/spun") and not r.has("CHERRY_PICK_HEAD"))
t.eq(r.git("status", "--porcelain"), "")

spin("tracked")
r.git("branch", "--set-upstream-to=main", "tracked")
t.keys "C-c C-k"
r.idle()
t.eq(r.git("branch", "--show-current"), "main")
t.eq(r.git("rev-parse", "tracked"), r.git("rev-parse", "base"))
t.eq(r.git("config", "branch.tracked.merge"), "refs/heads/main")

spin("moved")
r.git("update-ref", "-m", "moved elsewhere", "refs/heads/moved", "main")
r.git("update-ref", "-m", "moved back", "refs/heads/moved", "base")
t.keys "C-c C-k"
r.idle()
t.eq(r.git("branch", "--show-current"), "main")
t.ok(r.git("reflog", "show", "moved"):find("moved elsewhere", 1, true))

spin("spun")
r.write("a.txt", "staged meanwhile\n")
r.git("add", "a.txt")
t.keys "C-c C-k"
r.idle()
t.eq(r.git("show", ":a.txt"), "staged meanwhile")
t.eq(r.git("branch", "--show-current"), "spun")
t.ok(r.has("CHERRY_PICK_HEAD"))

r.git("cherry-pick", "--abort")
r.git("switch", "-q", "main")
r.write(".git/info/attributes", "selected filter=fold\n")
r.git("config", "filter.fold.clean", "sed 's/T/t/g'")
t.keys "g"
r.idle()
spin("filtered")
r.write("selected", "Tip\n")
r.git("add", "selected")
t.eq(r.git("show", ":selected"), "tip")
t.eq(r.git("diff", "--name-only"), "")
t.keys "C-c C-k"
r.idle()
t.eq(r.read("selected"), "Tip\n")
t.eq(r.git("branch", "--show-current"), "filtered")
t.ok(r.has("CHERRY_PICK_HEAD"))
