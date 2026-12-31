-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Same size, time and file id, different bytes. The question covered the earlier bytes only.
-- ext: git, proc

local t = ned.test
if t.windows then return end
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local function write(dir, file, bytes)
  r.write(file, bytes, dir)
  t.eq(t.proc.run("touch", "-t", "200101010000", dir .. "/" .. file).code, 0)
end
local function edit(dir, file, ask, refused)
  write(dir, file, "first\n")
  ask()
  write(dir, file, "later\n")
  t.keys "y"
  r.echoes(file .. " changed meanwhile: " .. refused)
  r.idle()
  t.eq(r.read(file, dir), "later\n")
end

r.write("a.txt", "stashed\n")
r.git("stash", "push", "-q", "-m", "work")
r.git("worktree", "add", "-q", "-b", "side", "../linked")
r.write(".git/info/exclude", ".env\n")
r.wrap [[
case " $* " in
  *" hash-object --no-filters --stdin-paths "*)
    if test -f "$0.unreadable"; then echo 'error: cannot read contents' >&2; exit 1; fi ;;
esac
]]
r.open()
local patch = "0001-On-main-work.patch"
local function export()
  r.run "git.stash_format_patch"
  r.answer("Format patch from stash", "")
  r.shows(patch .. " exists; replace it?")
end
edit(r.dir, patch, export, "nothing was written")
export()
local marker = t.file("wrapped-git.unreadable", "")
t.keys "y"
r.echoes "cannot read contents: nothing was written"
r.idle()
assert(os.remove(marker))
t.eq(r.read(patch), "later\n", "an unreadable part of the plan stops the write")

edit(r.dir, "a.txt", function()
  r.run "git.reset_hard"
  r.answer("Hard reset main to", "HEAD")
  r.shows "discarding uncommitted changes in 1 file"
end, "nothing was reset")
edit(r.top .. "/linked", ".env", function()
  r.run "git.worktree_delete"
  r.answer("Delete worktree", "")
  r.shows "linked and its 1 ignored file? (y or n)"
end, "nothing was deleted")

write(r.dir, "a.txt", "first\n")
t.open(r.dir .. "/a.txt")
t.lua [[ ned.buffer.current():insert(0, "draft ") ]]
r.run "git.file_stage"
r.shows "stage the saved file"
write(r.dir, "a.txt", "later\n")
t.keys "y"
r.idle()
t.eq(r.git("show", ":a.txt"), "a", "the replacement was not staged")

r.run "git.file_stage"
r.shows "stage the saved file"
t.eq(t.proc.run("touch", "-t", "200201010000", r.dir .. "/a.txt").code, 0)
t.keys "y"
r.idle()
t.eq(r.git("show", ":a.txt"), "later", "a timestamp change alone is harmless")
