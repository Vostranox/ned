-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Worktree deletion rechecks the tip, index and files, including ignored files Git silently removes.
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.wrap [[
case " $* " in
  *" hash-object --no-filters --stdin-paths "*)
    if test -f "$0.armed"; then
      rm "$0.armed" && git update-ref -d refs/tags/saved || exit 1
    elif test -f "$0.commit"; then
      rm "$0.commit" && git -C ../linked commit -q --allow-empty -m "Made meanwhile" || exit 1
    fi ;;
esac
]]
r.git("worktree", "add", "-q", "-b", "side", "../linked")
local linked = r.top .. "/linked"
r.write("a.txt", "changed\n", linked)
r.open()

local function ask(ignored)
  r.run "git.worktree_delete"
  r.answer("Delete worktree", "")
  r.shows("linked" .. (ignored or "") .. "? (y or n)")
end
local function delete(ignored)
  ask(ignored)
  t.keys "y"
  r.shows "The worktree has changes: delete them too?"
end
for name, bytes in pairs { ["a.txt"] = "changed once more\n", ["later.txt"] = "new work\n" } do
  delete()
  r.write(name, bytes, linked)
  t.keys "y"
  r.echoes "changed meanwhile: nothing was deleted"
  r.idle()
  t.eq(r.read(name, linked), bytes, "the later work is still there")
end
for _, flag in ipairs { "assume-unchanged", "skip-worktree" } do
  r.git_in(linked, "update-index", "--" .. flag, "b.txt")
  delete()
  r.write("b.txt", "hidden edit\n", linked)
  t.keys "y"
  r.echoes "b.txt changed meanwhile: nothing was deleted"
  r.idle()
  t.eq(r.read("b.txt", linked), "hidden edit\n", flag)
  r.git_in(linked, "update-index", "--no-" .. flag, "b.txt")
  r.git_in(linked, "restore", "b.txt")
end
delete()
t.keys "y"
r.eventually(function() return r.read("a.txt", linked) == nil end, "an unchanged worktree goes")
r.idle()

r.git("worktree", "add", "-q", "--detach", "../linked")
r.git_in(linked, "commit", "-q", "--allow-empty", "-m", "Only here")
ask " and 1 commit on no branch"
t.keys "n"
r.idle()
r.git_in(linked, "tag", "saved")
r.write(".git/info/exclude", ".env\n")
r.write(".env", "ignored\n", linked)
ask " and its 1 ignored file"
t.file("wrapped-git.armed", "")
t.keys "y"
r.echoes "The number of commits on no branch changed meanwhile: nothing was deleted"
r.idle()
t.eq(r.read(".env", linked), "ignored\n", "losing the tag during hashing stopped deletion")
r.git_in(linked, "tag", "saved")
ask " and its 1 ignored file"
t.keys "y"
r.eventually(function() return r.read("a.txt", linked) == nil end, "the tag protects the commit")
r.idle()

r.git("worktree", "add", "-q", "../linked", "side")
r.write(".git/info/exclude", ".env\ntarget/\n")
r.write("target/debug/built", "built\n", linked)
local function stops(reason)
  r.echoes(reason)
  r.idle()
  t.ok(r.read("a.txt", linked) ~= nil, "the worktree is still there")
end
local one, two = " and its 1 ignored file", " and its 2 ignored files"
for _, change in ipairs { { ".env", "secret\n", one }, { "target/debug/built", "built again\n", two } } do
  local name, bytes, ignored = table.unpack(change)
  ask(ignored)
  r.write(name, bytes, linked)
  t.keys "y"
  stops(name .. " changed meanwhile: nothing was deleted")
  t.eq(r.read(name, linked), bytes)
end
assert(os.remove(linked .. "/.env"))
ask(one)
t.file("wrapped-git.commit", "")
t.keys "y"
stops "The commit checked out there changed meanwhile"

r.write("a.txt", "staged\n", linked)
r.git_in(linked, "add", "a.txt")
r.write("a.txt", "on disk\n", linked)
delete(one)
r.write(".env", "secret\n", linked)
t.keys "y"
stops ".env changed meanwhile: nothing was deleted"
t.eq(r.read(".env", linked), "secret\n")
delete(two)
r.write("later", "staged later\n", r.top)
r.git_in(linked, "update-index", "--cacheinfo", "100644," .. r.git("hash-object", "-w", "../later") .. ",a.txt")
t.keys "y"
stops "a.txt changed meanwhile: nothing was deleted"
t.eq(r.git_in(linked, "show", ":a.txt"), "staged later")
r.git("init", "-q", "../linked/nested")
r.write("nested/n.txt", "one\n", linked)
delete(two)
r.write("nested/n.txt", "changed\n", linked)
t.keys "y"
stops "nested/n.txt changed meanwhile: nothing was deleted"
delete(two)
t.keys "y"
r.eventually(function() return r.read("a.txt", linked) == nil end, "the worktree goes with all it had")

for _, name in ipairs { "one", "two" } do
  r.git("worktree", "add", "-q", "--detach", "../" .. name)
end
r.idle()
r.run "git.worktree"
r.shows "Prune stale entries"
assert(os.rename(r.top .. "/one", r.top .. "/one-away"))
t.keys "p"
r.shows "Prune all stale worktree entries now?"
assert(os.rename(r.top .. "/two", r.top .. "/two-away"))
t.keys "y"
r.echoes "The stale worktree entries changed meanwhile: nothing was pruned"
r.idle()
t.eq(select(2, r.git("worktree", "list", "--porcelain"):gsub("\nprunable", "")), 2)

-- Lists with the same title belong to different checkouts.
local function report(branch)
  local dir = t.git.fixture("linear")
  r.git_in(dir, "worktree", "add", "-qb", branch, "../" .. branch)
  t.open(dir .. "/a.txt")
  r.run "git.worktree_list"
  r.idle()
  local name = t.lua "return ned.buffer.current().name"
  t.ok(t.buffer(name):find(branch, 1, true), t.screen())
  return name, dir
end
local first = report("reviewOne")
local second, dir = report("reviewTwo")
t.ok(first ~= second, "each repository has its own list")
t.ok(t.buffer(first):find("reviewOne", 1, true))
r.run "git.worktree_list"
r.idle()
t.eq(t.lua("return ned.buffer.current().name"), second, "listing again reuses the same buffer")

-- Save As keeps the same buffer, but it now belongs to the file.
t.lua [[
  local b = ned.buffer.current()
  b.read_only = false
  b:insert(0, "My notes\n")
]]
local notes = t.buffer(second)
t.lua(([[ned.spawn(function() ned.command.run("file.write", { %q }) end)]]):format(dir .. "/notes.txt"))
r.eventually(function() return t.buffer("notes.txt") == notes end, "the annotated list becomes a file")
local saved = assert(r.read("notes.txt", dir))
t.open(dir .. "/a.txt")
r.run "git.worktree_list"
r.idle()
second = t.lua "return ned.buffer.current().name"
t.ok(t.buffer(second):find("reviewTwo", 1, true), t.screen())
r.run "git.worktree_delete"
r.answer("Delete worktree", "")
r.shows "reviewTwo? (y or n)"
t.keys "y"
r.eventually(function() return not t.buffer(second):find("reviewTwo", 1, true) end, "the deleted checkout disappears")
t.ok(t.buffer(first):find("reviewOne", 1, true), "the other repository keeps its checkout")
r.idle()
t.eq(t.buffer("notes.txt"), notes, "the saved notes stay in the buffer")
t.eq(r.read("notes.txt", dir), saved, "the saved notes stay on disk")
