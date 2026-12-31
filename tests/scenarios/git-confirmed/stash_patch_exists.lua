-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A stash written as a patch never replaces a file without asking, nor anything but a plain file.
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.write("a.txt", "stashed\n")
r.write("new.txt", "untracked\n")
r.git("stash", "push", "-u", "-q", "-m", "work")
r.open()
local name = "0001-On-main-work.patch"
local function export()
  r.run "git.stash_format_patch"
  r.answer("Format patch from stash", "")
end

export()
r.eventually(function() return r.read(name) ~= nil end, "the patch is written")
local patch = r.read(name)
t.ok(patch:find("+stashed", 1, true), patch)
t.ok(patch:find("+untracked", 1, true), patch)

r.write(name, "edited by hand\n")
export()
r.shows(name .. " exists; replace it?")
t.eq(r.read(name), "edited by hand\n")
t.keys "n"
r.idle()
t.eq(r.read(name), "edited by hand\n", "`n` keeps the file")
export()
r.shows(name .. " exists; replace it?")
r.write(name, "edited once more\n")
t.keys "y"
r.echoes(name .. " changed meanwhile")
t.eq(r.read(name), "edited once more\n", "an edit made while the question was open stays")
export()
r.shows(name .. " exists; replace it?")
t.keys "y"
r.eventually(function() return r.read(name) == patch end, "`y` replaces it")

r.run "git.compare_stash"
r.answer("Show stash", "")
r.answer("File (default", "new.txt")
r.eventually(function()
  return t.lua "return ned.buffer.current():text()" == "untracked\n"
end, "the third parent supplies the untracked file")
t.eq(t.buffer("new.txt @ empty"), "", "the untracked file is an addition")
t.keys "Q"
r.eventually(function() return t.lua "return ned.buffer.current().name" == "README" end, "comparison closed")

if not t.windows then
  assert(os.remove(r.dir .. "/" .. name))
  r.write("notes.txt", "my notes\n", r.top)
  t.symlink(r.top .. "/notes.txt", r.dir .. "/" .. name)
  export()
  r.echoes(name .. " exists and is not a regular file: nothing was written")
  t.eq(r.read("notes.txt", r.top), "my notes\n", "the file behind the link is as it was")
end

-- The third parent can also replace a name deleted from the tracked tree.
local deleted = r.git("rev-parse", "HEAD^{tree}")
local replacement = r.git("rev-parse", "stash@{0}^3")
r.write("new.txt", "tracked\n")
r.git("add", "new.txt")
r.git("commit", "-qm", "Track new.txt")
local index = r.git("commit-tree", deleted, "-p", "HEAD", "-m", "index")
local stash = r.git("commit-tree", deleted, "-p", "HEAD", "-p", index, "-p", replacement, "-m", "replace")
r.git("stash", "store", "-m", "replace", stash)
r.run "git.compare_stash"
r.answer("Show stash", "")
r.answer("File (default deleted", "untracked")
r.eventually(function()
  return t.lua "return ned.buffer.current():text()" == "untracked\n"
end, "selecting the replacement opens its own tree")
t.eq(t.buffer("new.txt @ empty"), "")
