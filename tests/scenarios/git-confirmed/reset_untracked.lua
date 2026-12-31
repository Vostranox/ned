-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Ask before a reset overwrites untracked or ignored files, even with `git.confirm_rewrite` off.
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local base = r.git("rev-parse", "HEAD")
r.git("switch", "-q", "-c", "ahead")
r.write("made/x.txt", "committed\n")
r.commit("More files", { ["new.txt"] = "committed\n", ["plain"] = "committed\n", ["quiet.log"] = "committed\n" })
local target = r.git("rev-parse", "HEAD")
local short = r.git("rev-parse", "--short", "HEAD")
r.git("switch", "-q", "main")
r.write(".git/info/exclude", "*.log\n")
r.open()

local function takes(files)
  for name, bytes in pairs(files) do
    r.write(name, bytes)
  end
end
local function check(command, first, files, question)
  takes(files)
  r.run(command)
  if first then r.answer(first, "main") end
  r.answer(command == "git.reset_hard" and "Hard reset main to" or "Reset main to", "ahead")
  r.shows(question)
  t.keys "n"
  r.idle()
  t.eq(r.git("rev-parse", "main"), base, "`n` resets nothing")
  for name, bytes in pairs(files) do
    t.eq(r.read(name), bytes, name .. " is still there")
  end
end

local one = ("Reset main hard to %s \"More files\", overwriting 1 untracked file?"):format(short)
check("git.reset_hard", nil, { ["new.txt"] = "mine\n" }, one)
check("git.branch_reset", "Reset branch", { ["new.txt"] = "mine\n" }, one)
assert(os.remove(r.dir .. "/new.txt"))
local ignored = { ["quiet.log"] = "ignored, and mine\n" }
check("git.reset_hard", nil, ignored, one)
check("git.reset_keep", nil, ignored, "overwriting 1 untracked file?")
assert(os.remove(r.dir .. "/quiet.log"))
check("git.reset_hard", nil, { ["made"] = "a file\n", ["other.txt"] = "not in the way\n" }, one)
assert(os.remove(r.dir .. "/made"))
r.write("a.txt", "changed\n")
check("git.reset_hard", nil, { ["plain/one"] = "1\n", ["plain/two"] = "2\n" },
  ("Reset main hard to %s \"More files\", discarding uncommitted changes in 1 file and overwriting 2 untracked files?"):format(short))
r.git("restore", "a.txt")
assert(os.remove(r.dir .. "/a.txt"))
r.write("a.txt/inner", "mine\n")
r.git("clean", "-qfd", "plain")
check("git.reset_hard", nil, { ["a.txt/inner"] = "mine\n" },
  ("Reset main hard to %s \"More files\", discarding uncommitted changes in 1 file and overwriting 1 untracked file?"):format(short))
r.write("plain/one", "1\n")
r.run "git.reset_worktree"
r.answer("Reset worktree to", "main")
r.shows "discarding unstaged changes in 1 file and overwriting 1 untracked file?"
t.keys "n"
r.idle()
t.eq(r.read("a.txt/inner"), "mine\n")
r.git("restore", "a.txt")

t.lua [[ ned.opt.git.confirm_rewrite = false ]]
check("git.reset_hard", nil, {}, "Uncommitted changes will be lost.  Proceed?")
r.run "git.reset_hard"
r.answer("Hard reset main to", "ahead")
r.shows "Uncommitted changes will be lost.  Proceed?"
t.keys "y"
r.eventually(function() return r.git("rev-parse", "main") == target end, "`y` resets")
t.eq(r.read("plain"), "committed\n")
t.eq(r.read("other.txt"), "not in the way\n")
