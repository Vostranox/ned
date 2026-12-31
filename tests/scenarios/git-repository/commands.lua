-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Repository commands back up local work and check merge boundaries before rewriting history.
-- ext: git

local t = ned.test
local setup = t.git.fixture_step
t.scheme "ned-adv360"
t.lua [[ ned.opt.prompt.inline_reveal = "always" ]]
local top = t.file("commands/README", "fixture\n"):match("^(.*)/README$")
local dir = top .. "/repo"

local function gitin(d, ...)
  local out = t.git.git(d, ...)
  t.eq(out.code, 0, table.concat({ ... }, " ") .. ": " .. out.stderr)
  return (out.stdout:gsub("\n$", ""))
end

local function git(...)
  return gitin(dir, ...)
end

local function settle()
  t.ok(t.git.wait(20000), "the repository and the git buffers settle")
end

local function press(keys)
  t.keys(keys)
  settle()
end

local function answer(text)
  if text ~= "" then
    t.type(text)
    settle()
  end
  press "RET"
end

local function eventually(check, what)
  for _ = 1, 100 do
    if check() then
      return
    end
    t.ok(t.git.wait(20000), "the repository settles")
    t.settle()
  end
  t.ok(check(), type(what) == "function" and what() or what)
end

local function mx(command)
  press "M-x"
  answer(command)
end

setup(top, "init", "-q", "-b", "main", "repo")
t.file("commands/repo/src/a.txt", "a\n")
t.file("commands/repo/docs/b.txt", "b\n")
setup(dir, "add", ".")
-- The harness fixes the identities through the environment, which `--author` overrides.
setup(dir, "commit", "-q", "--author=Ann <ann@example.org>", "-m", "First")
setup(dir, "tag", "v1")
t.file("commands/repo/src/a.txt", "a2\n")
setup(dir, "commit", "-q", "--author=Bob <bob@example.org>", "-am", "Second")
setup(dir, "commit", "-q", "--author=Bob <bob@example.org>", "--allow-empty", "-m", "Third")

t.git.open(dir)
t.open(dir .. "/src/a.txt")
press "M-x git.status_dwim RET"

mx "git.log_menu"
press "s"
press "s"
answer "v1"
eventually(function()
  return (t.buffer("*git-shortlog*") or ""):find("2\tBob", 1, true) ~= nil
end, "the shortlog since v1: " .. (t.buffer("*git-shortlog*") or ""))
t.ok(not t.buffer("*git-shortlog*"):find("Ann", 1, true), "Ann's commit is before v1")
press "q"
t.eq(t.lua "return ned.buffer.current().name", "repo", "quit returns to status")

press "C-x 1"
t.open(dir .. "/docs/b.txt")
t.settle()
t.eq(t.lua "return ned.buffer.current().name", "b.txt", "the file is current")
t.lua [[ ned.buffer.current():insert({ line = 1 }, "wip one\n") ]]
press "C-x C-s"
settle()
t.ok(t.git.git(dir, "rev-parse", "-q", "--verify", "refs/wip/wtree/refs/heads/main").code ~= 0, "off: no wip ref")
t.lua [[ ned.opt.git.wip_mode = true ]]
t.lua [[ ned.buffer.current():insert({ line = 1 }, "wip two\n") ]]
press "C-x C-s"
eventually(function()
  return t.git.git(dir, "rev-parse", "-q", "--verify", "refs/wip/wtree/refs/heads/main").code == 0
end, "on: the save committed to the wip ref")
local shown = git("show", "refs/wip/wtree/refs/heads/main:docs/b.txt")
t.ok(shown:find("wip two", 1, true), "the wip commit holds the saved text: " .. shown .. " / "
  .. t.lua "return ned.buffer.current():text()")
t.eq(git("log", "-1", "--format=%s", "refs/wip/wtree/refs/heads/main"), "autosave docs/b.txt after save")

local function messages()
  return t.buffer("Messages") or ""
end
local function save_edit(path, text)
  t.open(path)
  t.settle()
  t.lua(string.format([[ ned.buffer.current():insert({ line = 1 }, %q) ]], text))
  press "C-x C-s"
end
local wip_before = git("rev-parse", "refs/wip/wtree/refs/heads/main")
t.file("commands/repo/.gitignore", "secret.env\n")
save_edit(t.file("commands/repo/secret.env", "KEY=1\n"), "KEY=2\n")
save_edit(t.file("commands/repo/untracked.txt", "u\n"), "u2\n")
t.eq(git("rev-parse", "refs/wip/wtree/refs/heads/main"), wip_before, "no wip commit of untracked files")
t.ok(not messages():find("magit wip", 1, true), "no error: " .. messages())
os.remove(dir .. "/.gitignore")
os.remove(dir .. "/secret.env")
os.remove(dir .. "/untracked.txt")

local function unstaged()
  press "g"
  t.lua [[
    local b = ned.buffer.current()
    local at = b:text():find("Unstaged changes", 1, true)
    ned.view.current():set_selections({ at - 1 })
  ]]
end
t.file("commands/repo/src/a.txt", "a3\n")
press "M-x git.status_dwim RET"
unstaged()
press "s"
eventually(function()
  local out = t.git.git(dir, "show", "refs/wip/index/refs/heads/main:src/a.txt")
  return out.code == 0 and out.stdout == "a3\n"
end, "s committed the index to refs/wip/index")
setup(dir, "reset", "-q")
setup(dir, "checkout", "--", "src/a.txt")

t.lua [[ ned.opt.git.wip_mode = false ]]
setup(dir, "checkout", "--", "docs/b.txt")
t.open(dir .. "/src/a.txt")
press "M-x git.status_dwim RET"

mx "git.sparse_checkout"
press "- i s"
answer "src"
eventually(function()
  return io.open(dir .. "/docs/b.txt") == nil
end, "s set checked out src/ only")
t.eq(git("config", "core.sparseCheckout"), "true", "set enabled cone mode first")
t.ok(git("ls-files", "--sparse"):find("docs/\n", 1, true), "Set uses a sparse index")
t.eq(git("config", "index.sparse"), "true", "set kept the sparse index switch")
mx "git.sparse_checkout"
press "d"
eventually(function()
  local f = io.open(dir .. "/docs/b.txt")
  if f then
    f:close()
  end
  return f ~= nil
end, "d checked every file out again")
mx "git.sparse_checkout"
press "- i a"
answer "src"
t.ok(git("ls-files", "--sparse"):find("docs/\n", 1, true), "Add starts with a sparse index")
t.eq(git("config", "index.sparse"), "true", "add kept the sparse index switch")
setup(dir, "sparse-checkout", "set", "--no-cone", "/src/")
t.file("commands/repo/src/a.txt", "unstaged\n")
unstaged()
press "> s"
t.eq(git("diff", "--cached", "--name-only"), "", "a queued Set cannot stage the Unstaged section")
t.eq(git("diff", "--name-only"), "src/a.txt")
t.ok(not t.buffer("menu"):find("directories", 1, true), "pattern mode has no directory actions")
press "a"
press "d"
setup(dir, "checkout", "--", "src/a.txt")

press "M-x git.status_dwim RET"
mx "git.repository_hygiene"
local asked = 0
for _ = 1, 3 do
  local screen = t.screen()
  if screen:find("(y or n)", 1, true) then
    asked = asked + 1
    press(screen:find("commit graph", 1, true) and "y" or "n")
  end
end
t.ok(asked >= 1, "at least the commit graph is offered")
eventually(function()
  local f = io.open(dir .. "/.git/objects/info/commit-graph")
  if f then
    f:close()
  end
  return f ~= nil
end, "yes wrote the commit graph")

setup(dir, "checkout", "-q", "-b", "topic")
t.file("commands/repo/topic.txt", "topic\n")
setup(dir, "add", "topic.txt")
setup(dir, "commit", "-q", "-m", "Topic")
setup(dir, "checkout", "-q", "main")
setup(dir, "merge", "-q", "--no-ff", "topic", "-m", "Merge topic")
local windows = t.lua "return ned.os" == "windows"
local system_path, sep = "/usr/bin:/bin", ":"
if windows then
  system_path, sep = os.getenv("PATH"), ";"
end
local function stub(name, body)
  local path = t.file("tools/" .. name, "#!/bin/sh\n" .. body)
  t.proc.script(path)
  return path:match("^(.*)/[^/]*$")
end
local args_file = top .. "/tool.args"
local bin = stub("git-absorb", string.format("echo absorb \"$@\" > %q\n", args_file))
stub("git-autofixup", string.format("echo autofixup \"$@\" > %q\n", args_file))
t.lua(string.format([[ ned.env.set("PATH", %q) ]], bin .. sep .. system_path))
setup(dir, "branch", "base", "HEAD~1")
setup(dir, "checkout", "-q", "-b", "work")
setup(dir, "branch", "--set-upstream-to=base", "work")
local base = git("rev-parse", "base")
t.file("commands/repo/src/a.txt", "a4\n")
setup(dir, "add", "src/a.txt")
press "M-x git.status_dwim RET"
local function recorded()
  local f = io.open(args_file)
  if not f then
    return ""
  end
  local text = f:read("a")
  f:close()
  return text
end
local function proceed()
  local question = "Proceed despite merge in rebase range? (y or n)"
  eventually(function()
    return t.screen():find(question, 1, true) ~= nil
  end, function()
    return "the merge is confirmed: " .. t.screen()
  end)
  press "y"
end

press "M-x"
t.type("git.commit_absorb")
settle()
t.keys("RET C-c C-c")
settle()
proceed()
eventually(function()
  return recorded():find("-b " .. base, 1, true) ~= nil
end, function()
  return "git absorb -b the merge base: " .. recorded()
end)
mx "git.commit_autofixup"
press "C-c C-c"
proceed()
eventually(function()
  return recorded():find("^autofixup") and recorded():find(base .. "\n$")
end, function()
  return "git autofixup down to the merge base: " .. recorded()
end)
setup(dir, "reset", "-q", "--hard")

setup(top, "init", "-q", "--bare", "-b", "main", "origin.git")
setup(dir, "remote", "add", "origin", top .. "/origin.git")
setup(dir, "push", "-q", "origin", "base:main")
setup(dir, "fetch", "-q", "origin")
setup(dir, "branch", "--set-upstream-to=origin/main", "base")
setup(top, "clone", "-q", top .. "/origin.git", "other")
local other = top .. "/other"
t.file("commands/other/o.txt", "o\n")
setup(other, "add", "o.txt")
setup(other, "commit", "-q", "-m", "Upstream's own")
setup(other, "push", "-q", "origin", "HEAD:main")
press "M-x git.status_dwim RET"
mx "git.pull_into_upstream"
eventually(function()
  return git("rev-parse", "base") == gitin(other, "rev-parse", "HEAD")
end, "F U moved base to origin/main's new commit")
t.eq(git("rev-parse", "--abbrev-ref", "HEAD"), "work", "work stays checked out")

local histories = t.git.fixture("reshelve-autosquash")
local shelf = histories .. "/shelf"
local unrelated = "refs/original/refs/heads/release"
local saved = gitin(shelf, "rev-parse", "main")
gitin(shelf, "update-ref", unrelated, saved)
local original_a = gitin(shelf, "log", "-1", "--format=%s %at %ct", "main~2")
t.git.open(shelf)
t.open(shelf .. "/f.txt")
press "M-x git.status_dwim RET"
mx "git.reshelve_since"
press "n"
press "C-c C-c"
t.ok(t.screen():find("Date for first commit", 1, true), t.screen())
-- The initial date uses 25 characters in %F %T %z format.
local backspaces = {}
for i = 1, 25 do
  backspaces[i] = "DEL"
end
press(table.concat(backspaces, " "))
answer "2026-01-02 03:04:00 +0000"
eventually(function()
  return gitin(shelf, "log", "-3", "--format=%s %at %ct", "main")
    == "C 1767323100 1767323100\nB 1767323040 1767323040\n" .. original_a
end, function()
  return "B and C reshelved a minute apart: " .. gitin(shelf, "log", "-3", "--format=%s %at %ct", "main")
    .. "\n" .. (t.buffer("process: shelf") or "") .. "\n" .. messages():sub(-600)
end)
-- Removing the backup is a second write after filter-branch publishes the new tip.
eventually(function()
  return gitin(shelf, "for-each-ref", "--format=%(refname)", "refs/ned/reshelve/") == ""
end, "the private backup ref is gone")
t.eq(gitin(shelf, "rev-parse", unrelated), saved, "the release backup survived")
local project = gitin(shelf, "rev-parse", "HEAD")
local imported = gitin(shelf, "commit-tree", "HEAD^{tree}", "-m", "Imported root")
gitin(shelf, "merge", "-q", "--allow-unrelated-histories", "-m", "Import", imported)
press "g"
t.lua [[ ned.view.current():set_selections({ 0 }) ]]
mx "git.reshelve_since"
local root = assert(t.buffer("git-log-select: shelf"):find("Imported root", 1, true))
t.lua(("ned.view.current():set_selections({ %d })"):format(root - 1))
press "C-c C-c"
t.ok(t.screen():find("Date for first commit", 1, true), t.screen())
press(table.concat(backspaces, " "))
answer "2026-01-02 03:04:00 +0000"
eventually(function()
  return gitin(shelf, "log", "-1", "--format=%at %ct", "main^2") == "1767323040 1767323040"
end, "the initial commit can be reshelved")
t.eq(gitin(shelf, "rev-parse", "main^1"), project, "the unrelated history keeps its object IDs")
t.eq(gitin(shelf, "log", "-1", "--format=%at %ct", "main"), "1767323100 1767323100", "the merge follows the root")

local squash = histories .. "/squash"
t.eq(gitin(squash, "log", "--format=%s", "main"), "fixup! x\nx\nA", "the fixup starts as its own commit")
t.git.open(squash)
t.open(squash .. "/f.txt")
press "M-x git.status_dwim RET"
press "M-x"
t.type("git.rebase_autosquash")
settle()
t.keys("RET n C-c C-c")
settle()
eventually(function()
  return gitin(squash, "log", "--format=%s", "main") == "x\nA"
end, function()
  return "the fixup squashed into x: " .. gitin(squash, "log", "--format=%s", "main") .. " / " .. t.screen()
end)
t.eq(gitin(squash, "show", "main:f.txt"), "fixup! x", "x carries the fixup's change")
