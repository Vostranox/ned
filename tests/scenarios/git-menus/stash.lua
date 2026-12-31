-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The stash menu saves and restores the chosen parts of the index and worktree byte for byte.
-- ext: git

local t = ned.test
local setup = t.git.fixture_step
t.scheme "ned-adv360"
-- Show candidates before typing so the initial selection is observable.
t.lua [[ ned.opt.prompt.inline_reveal = "always" ]]
local dir = t.file("stash/repo/README", "repo\n"):match("^(.*)/README$")

local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, table.concat({ ... }, " ") .. ": " .. out.stderr)
  return out.stdout
end

local function settle()
  t.ok(t.git.wait(20000), "the repository and the git buffers settle")
end

local function press(keys)
  t.keys(keys)
  settle()
end

local function eventually(check, what)
  for _ = 1, 100 do
    if check() then
      return
    end
    t.ok(t.git.wait(20000), "the repository settles")
    t.settle()
  end
  t.ok(check(), what)
end

local function answer(text)
  if text ~= "" then
    t.type(text)
    settle()
  end
  press "RET"
end

local function read(name)
  local file = io.open(dir .. "/" .. name, "rb")
  if not file then
    return nil
  end
  local text = file:read("a")
  file:close()
  return text
end

local function write(name, bytes)
  local file = assert(io.open(dir .. "/" .. name, "wb"))
  assert(file:write(bytes))
  assert(file:close())
end

setup(dir, "init", "-q", "-b", "main")
write("a.txt", "a1\na2\na3\n")
write("b.txt", "b1\nb2\nb3\n")
write(" lead.txt", "lead\n")
write("l1.txt", "caf\xe9\n")
setup(dir, "add", ".")
setup(dir, "commit", "-q", "-m", "Create")
write("a.txt", "A1\na2\na3\n")
setup(dir, "add", "a.txt")
write("b.txt", "b1\nb2\nB3\n")
write("c.txt", "untracked\n")

local repo = t.git.open(dir)
t.open(dir .. "/README")
press "M-x git.status_dwim RET"

press "z"
press "i"
t.ok(t.screen():find("\nOn main:", 1, true) and t.screen():find("Stash message", 1, true), t.screen())
t.keys(string.rep("DEL ", #"On main: "))
answer "staged only"
eventually(function()
  return git("stash", "list", "--format=%gs") == "staged only\n" and read("a.txt") == "a1\na2\na3\n"
end, "z i made the stash and cleaned a.txt")
t.eq(git("diff", "--cached", "--name-only"), "", "the index is clean")
t.eq(read("a.txt"), "a1\na2\na3\n", "and so is a.txt")
t.eq(read("b.txt"), "b1\nb2\nB3\n", "the unstaged change stays")
t.eq(git("diff", "stash@{0}^1", "stash@{0}^2", "--name-only"), "a.txt\n", "the stash's index holds a.txt")

press "z"
press "w"
answer ""
local subject = git("log", "-1", "--format=%h %s")
eventually(function()
  return git("stash", "list", "-1", "--format=%gs") == "On main: " .. subject and read("b.txt") == "b1\nb2\nb3\n"
end, "z w made the stash and cleaned b.txt")
t.eq(read("b.txt"), "b1\nb2\nb3\n", "b.txt is clean")
t.eq(git("diff", "stash@{0}^1", "stash@{0}", "--name-only"), "b.txt\n", "the stash holds b.txt only")

press "z"
press "l"
local list = t.buffer("stashes: repo")
t.ok(list:find("Stashes (2)", 1, true) and list:find("stash@{1} staged only", 1, true), list)
press "q"
press "z"
press "v"
press "<down>"
press "RET"
eventually(function()
  return (t.buffer("stash: repo") or ""):find("modified   a.txt", 1, true)
end, "the staged patch")
local shown = t.buffer("stash: repo")
t.ok(shown:find("stash@{1} staged only", 1, true), shown)
t.ok(shown:find("Staged changes (1)", 1, true) and shown:find("modified   a.txt", 1, true), shown)

t.file("stash/repo/README", "newer change\n")
setup(dir, "stash", "push", "-qm", "newer")
eventually(function()
  return t.buffer("stash: repo"):find("stash@{2} staged only", 1, true) ~= nil
end, "the pinned patch shows its current number")
press "< C-w"
t.eq(t.echo(), "stash@{2}", "copy the current selector of the pinned patch")
press "M-x"
t.type "git.stash_apply"
press "RET"
answer ""
eventually(function() return read("a.txt") == "A1\na2\na3\n" end, "Apply uses the displayed patch")
t.eq(read("README"), "repo\n", "the newer stash was left alone")
setup(dir, "restore", "--staged", "--worktree", "a.txt")
setup(dir, "stash", "drop", "-q")
press "q"

press "z"
press "v"
press "RET"
eventually(function()
  local body = t.buffer("stash: repo") or ""
  return body:find("stash@{0}", 1, true) and body:find("modified   b.txt", 1, true)
end, "reusing the stash window shows the new selection")
t.ok(not t.buffer("stash: repo"):find("modified   a.txt", 1, true), "the previous patch is gone")
press "q"

press "z"
press "a"
answer ""
eventually(function()
  return read("b.txt") == "b1\nb2\nB3\n"
end, "z a applied the work-tree stash")
t.eq(git("stash", "list", "--format=%gd"), "stash@{0}\nstash@{1}\n", "and kept it")
press "z"
press "k"
answer ""
t.eq(git("stash", "list", "--format=%gs"), "staged only\n", "z k dropped it")
setup(dir, "checkout", "--", "b.txt")

local function pop_last()
  press "z"
  press "p"
  answer ""
  eventually(function()
    return git("stash", "list") == ""
  end, "z p dropped the stash")
end

pop_last()
t.eq(git("diff", "--cached", "--name-only"), "a.txt\n", "with its index")

t.git.lock(dir)
press "z"
press "Z"
eventually(function()
  return git("stash", "list", "-1", "--format=%gs"):find("^WIP on main: ") ~= nil
end, "Z names its snapshot")
t.eq(read(".git/index.lock"), "", "the other writer still owns the lock")
t.git.unlock(dir)
t.eq(git("show", "stash@{0}^2:a.txt"), "A1\na2\na3\n")
t.eq(git("diff", "--cached", "--name-only"), "a.txt\n", "the index is untouched")
setup(dir, "stash", "drop", "-q")

press "z"
press "- u"
press "z"
answer "everything"
eventually(function()
  return git("status", "--porcelain") == ""
end, "the work tree is clean")
t.eq(read("c.txt"), nil, "the untracked file went into the stash")
t.eq(git("show", "stash@{0}^3:c.txt"), "untracked\n")

local function parents(rev)
  local count = 0
  for _ in git("log", "-1", "--format=%P", rev):gmatch("%S+") do
    count = count + 1
  end
  return count
end

setup(dir, "stash", "drop", "-q")
write("a.txt", "A1 again\na2\na3\n")
t.git.stage(repo, "a.txt")
write("new.txt", "new\n")
press "z"
press "- u"
press "i"
answer ""
eventually(function()
  return git("diff", "--cached", "--name-only") == ""
end, "z i took the staged change")
t.eq(read("new.txt"), "new\n", "the untracked file stays")
t.eq(parents("stash@{0}"), 2, "the stash has no untracked files' commit")
setup(dir, "stash", "drop", "-q")

write(" lead.txt", "lead changed\n")
press "z"
press "z"
answer "lead"
eventually(function()
  return git("status", "--porcelain", "--untracked-files=no") == ""
end, "z z cleaned the work tree")
t.eq(git("show", "stash@{0}: lead.txt"), "lead changed\n", "the stash holds the change")
pop_last()
t.eq(read(" lead.txt"), "lead changed\n", "and gives it back")
t.eq(git("diff", "--cached", "--name-only"), "", "the restored change stays unstaged")
setup(dir, "checkout", "--", " lead.txt")

local edited = "caf\xe9 cr\xe8me\n"
write("l1.txt", edited)
t.eq(read("l1.txt"), edited, "the Latin-1 bytes before staging")
local expected = git("hash-object", "--no-filters", "l1.txt")
t.git.stage(repo, "l1.txt")
press "z"
press "i"
answer "latin"
eventually(function()
  return git("diff", "--cached", "--name-only") == ""
end, "z i took the staged Latin-1 change")
t.eq(read("l1.txt"), "caf\xe9\n", "the work tree is back at the commit")
t.eq(git("rev-parse", "stash@{0}^2:l1.txt"), expected, "the stash holds the change")
setup(dir, "stash", "drop", "-q")

write("tmp-a.txt", "a\n")
t.file("stash/repo/dir/sub/tmp-b.txt", "b\n")
write("a.txt", "a1 changed\na2\na3\n")
press "z"
press "- u"
press "z"
answer "with untracked"
eventually(function()
  return git("status", "--porcelain") == ""
end, "the work tree is clean")
t.eq(read("tmp-a.txt"), nil, "the untracked file went into the stash")
t.eq(io.open(dir .. "/dir"), nil, "and the directory that held only stashed files")
t.eq(git("show", "stash@{0}^3:dir/sub/tmp-b.txt"), "b\n")

-- The new copy occupies the original line numbers of the staged hunk.
setup(dir, "stash", "drop", "-q")
local function block(word)
  return "a\nb\nc\n" .. word .. "\nd\ne\nf\n"
end
local first = "first\n" .. block("old")
local extra = "typed\n" .. block("changed")
write("two", first .. "second\n" .. block("old"))
setup(dir, "add", "two")
setup(dir, "commit", "-qm", "Two functions")
for _, hidden in ipairs { false, true } do
  write("two", first .. "second\n" .. block("changed"))
  t.git.stage(repo, "two")
  if hidden then git("update-index", "--assume-unchanged", "two") end
  write("two", first .. extra .. "second\n" .. block("changed"))
  press "z i"
  answer "second function"
  eventually(function()
    return read("two") == first .. extra .. "second\n" .. block("old")
  end, "the change comes out of the second function, leaving the typed copy intact")
  t.eq(git("show", "stash@{0}:two"), first .. "second\n" .. block("changed"))
  t.eq(git("diff", "--cached"), "")
  if hidden then git("update-index", "--no-assume-unchanged", "two") end
  setup(dir, "stash", "drop", "-q")
end

write("two", first .. "second\n" .. block("changed"))
t.git.stage(repo, "two")
local overlap = first .. "second\n" .. block("changed"):gsub("e\n", "edit\n")
write("two", overlap)
local index = git("ls-files", "-s")
press "z i"
t.ok((t.echo() or ""):find("overlap", 1, true), t.screen())
t.eq(git("stash", "list"), "")
t.eq(git("ls-files", "-s"), index)
t.eq(read("two"), overlap)
