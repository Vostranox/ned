-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Patch export and application distinguish commit series from plain worktree changes.
-- ext: git

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.prompt.inline_reveal = "always" ]]
local top = t.file("patches/README", "fixture\n"):match("^(.*)/README$")
local dir = top .. "/repo"

local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, table.concat({ ... }, " ") .. ": " .. out.stderr)
  return (out.stdout:gsub("\n$", ""))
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

local function current()
  return t.lua "return ned.buffer.current().name"
end

t.git.git(top, "init", "-q", "-b", "main", "repo")
t.file("patches/repo/a.txt", "a1\na2\na3\n")
t.file("patches/repo/b.txt", "b1\nb2\nb3\n")
git("add", ".")
git("commit", "-q", "-m", "Base")
git("checkout", "-q", "-b", "feature")
t.file("patches/repo/a.txt", "a1\nA2\na3\n")
git("commit", "-q", "-am", "Change a")
t.file("patches/repo/b.txt", "b1\nb2\nB3\n")
git("commit", "-q", "-am", "Change b")
git("checkout", "-q", "main")

t.git.open(dir)
t.open(dir .. "/a.txt")
press "M-x git.status_dwim RET"

press "h"
t.ok(not (t.buffer("menu") or ""):find("Applying changes", 1, true), "no changes on the head row")
press "C-q"
press "z"
t.ok(not (t.buffer("menu") or ""):find("Drop", 1, true), "no stashes")
press "C-q"

press "W c - -"
answer "b.txt"
press "c"
answer "main..feature"
eventually(function() return read("0001-Change-b.patch") ~= nil end, "Limit patches to b.txt")
t.ok(not read("0001-Change-a.patch"), "the other path was excluded")
os.remove(dir .. "/0001-Change-b.patch")

press "W c c"
answer "missing revision"
t.ok(tostring(t.echo()):find("missing revision", 1, true), tostring(t.echo()))

press "W"
local actions = t.buffer("menu") or ""
t.ok(actions:find("Create patches", 1, true), actions)
t.ok(not actions:find("Request pull", 1, true), "no remote")
t.ok(not actions:find("Save diff as patch", 1, true), "status has no patch source")
press "c"
t.ok((t.buffer("menu") or ""):find("Create patches", 1, true), "the create menu: " .. t.screen())
press "c"
answer "main..feature"
eventually(function()
  return read("0001-Change-a.patch") ~= nil and read("0002-Change-b.patch") ~= nil
end, "W c wrote two patches")
press "$"
t.ok(t.buffer("process: repo"):find("format-patch main..feature", 1, true), "run in the process buffer")
press "q"

press "W"
press "c"
press "c"
answer(git("rev-list", "--max-parents=0", "main"))
eventually(function()
  return read("0001-Base.patch") ~= nil
end, "W c wrote the root commit's patch")
os.remove(dir .. "/0001-Base.patch")

git("config", "format.suffix", ".mail")
press "W c C-m l c"
answer "HEAD..HEAD"
t.eq(current(), "repo", "an empty series has no letter to visit")
press "W c C-m l c"
answer "main..feature"
t.eq(current(), "0000-cover-letter.mail", "visit the file Git wrote")
git("config", "--unset", "format.suffix")
t.open(dir .. "/a.txt")
press "M-x git.status_dwim RET"

for _, patch in ipairs({ "0001-Change-a.patch", "0002-Change-b.patch" }) do
  press "w"
  t.ok((t.buffer("menu") or ""):find("plain patch", 1, true), "the am menu: " .. t.screen())
  press "w"
  answer(patch)
  settle()
end
eventually(function()
  return git("log", "--format=%s", "-2") == "Change b\nChange a"
end, "w w made the commits")
t.eq(read("a.txt"), "a1\nA2\na3\n", "with their changes")
t.eq(git("rev-parse", "--abbrev-ref", "HEAD"), "main", "on main")

t.file("patches/plain.patch", table.concat({
  "--- a/b.txt",
  "+++ b/b.txt",
  "@@ -1,3 +1,3 @@",
  " b1",
  "-b2",
  "+plain",
  " B3",
  "",
}, "\n"))
press "W"
press "a"
t.ok((t.buffer("menu") or ""):find("Also apply to index", 1, true), "the apply menu: " .. t.screen())
press "a"
answer "../plain.patch"
eventually(function()
  return read("b.txt") == "b1\nplain\nB3\n"
end, "W a applied the patch")
t.eq(git("diff", "--cached", "--name-only"), "", "to the work tree only")

git("config", "diff.context", "0")
press "d"
press "u"
if not current():find("^diff: ") then
  press "C-x o"
end
t.eq(current(), "diff: repo", "the diff buffer is selected")
press "W"
press "s"
answer "../saved.patch"
eventually(function()
  local file = io.open(top .. "/saved.patch", "rb")
  return file ~= nil and file:close()
end, "W s wrote the patch")
git("checkout", "--", "b.txt")
t.eq(t.git.git(dir, "apply", "--check", "../saved.patch").code, 0, "git apply --check accepts it")
git("config", "--unset", "diff.context")
press "q"

press "w - R a a"
answer "../saved.patch"
eventually(function()
  return read("b.txt") == "b1\nplain\nB3\n"
end, "Reject works without clearing the mail menu's default")
t.eq(git("diff", "--cached", "--name-only"), "", "plain Reject leaves the index alone")
git("checkout", "--", "b.txt")

t.file("patches/repo/a.txt", "a1\nmain's A2\na3\n")
git("commit", "-q", "-am", "Change a on main")
local conflicting = git("format-patch", "-1", "feature~1", "-o", "..")
git("config", "am.threeWay", "true")
press "w - 3 - p"
answer "1"
press "w"
answer(conflicting:match("[^/]+$") and ("../" .. conflicting:match("[^/]+$")))
eventually(function()
  return read(".git/rebase-apply/applying") ~= nil
end, "the am stopped on the conflict")
t.eq(git("ls-files", "--unmerged"), "", "the unchecked three-way switch overrides am.threeWay")
press "w"
local menu = t.buffer("menu") or ""
t.ok(menu:find("Continue", 1, true) and menu:find("Skip", 1, true) and menu:find("Abort", 1, true), menu)
t.ok(not menu:find("maildir", 1, true), "not the apply group: " .. menu)
press "a"
t.ok(t.screen():find("Abort this patch series?", 1, true), t.screen())
press "n"
t.ok(read(".git/rebase-apply/applying") ~= nil, "declining keeps the series")
press "w"
press "s"
eventually(function()
  return read(".git/rebase-apply/applying") == nil
end, "w s skipped the patch and ended the am")
t.eq(git("log", "--format=%s", "-1"), "Change a on main", "nothing was applied")

t.git.git(top, "init", "-q", "--bare", "remote.git")
git("remote", "add", "origin", "../remote.git")
git("push", "-q", "origin", "main")
t.file("patches/repo/b.txt", "b1\nb2\nunpushed B3\n")
git("commit", "-q", "-am", "Unpushed")
-- Force request-pull to borrow an existing window, even on a fast machine.
press "C-x 1"
t.lua [[
  local status = ned.window.current()
  local other = status:split("below")
  other:set_buffer(ned.buffer.get("a.txt"))
  other:set_selections({ 2 })
  status:select()
]]
press "M-x jump.clear RET"
press "W"
press "r"
answer "origin"
answer "origin/main"
answer "HEAD"
eventually(function()
  return current() == "request-pull: repo"
end, "W r showed the message: " .. t.screen())
local message = t.buffer("request-pull: repo")
t.ok(message:find("are available in the Git repository at", 1, true) and message:find("Unpushed", 1, true), message)
t.ok(t.lua [[ return ned.buffer.current().read_only ]], "request-pull is a read-only report")
press "M-x jump.back RET"
t.eq(current(), "repo", "back to the request origin")
press "M-x jump.forward RET"
t.eq(current(), "request-pull: repo")
press "q"
t.eq(current(), "repo", "quit returns to status")
t.eq(t.lua "return ned.window.list()[2].buffer.name", "a.txt", "the borrowed window gets its file back")
t.eq(t.lua "return ned.window.list()[2]:selections()[1].head", 2, "the file keeps its cursor")
press "C-x 1"
press "$"
local log = t.buffer("process: repo")
t.ok(log:find("request-pull origin/main ../remote.git HEAD", 1, true), log)

t.git.git(top, "clone", "-q", "--depth", "1", "--branch", "feature", "file://" .. dir, "shallow")
local shallow = top .. "/shallow"
t.eq(t.git.git(shallow, "rev-parse", "--is-shallow-repository").stdout, "true\n", "the clone is shallow")
-- Show Recent commits in status.
t.eq(t.git.git(shallow, "branch", "--unset-upstream").code, 0)
t.git.open(shallow)
t.open(shallow .. "/a.txt")
press "M-x git.status_dwim RET"
press "W"
press "c"
press "c"
answer "HEAD"
settle()
t.settle()
t.eq(t.git.git(shallow, "status", "--porcelain").stdout, "", "no patch written")
t.ok((t.echo() or "") ~= "", "the failure is reported")

-- An unavailable parent must not turn every file into an addition.
t.lua [[
  local text = ned.buffer.current():text()
  local recent = assert(text:find("Recent commits", 1, true))
  ned.view.current():set_selections({ assert(text:find("Change b", recent, true)) - 1 })
]]
press "M-x git.diff_dwim RET"
t.eq(current(), "shallow", "no whole-tree diff to save")
t.ok((t.echo() or "") ~= "", "the missing parent is reported")
press "M-x git.compare_commit RET"
answer("HEAD")
t.eq(current(), "shallow", "no file picker for a shallow boundary")
t.ok((t.echo() or "") ~= "", "the comparison also needs the parent")

-- The first mail edits a file absent on this unborn branch.
local unborn = top .. "/unborn"
t.eq(t.git.git(top, "init", "-q", "-b", "main", "unborn").code, 0)
local mail = top .. "/" .. assert(conflicting:match("[^/]+$"))
t.ok(t.git.git(unborn, "am", mail).code ~= 0, "the first patch stopped")
t.git.open(unborn)
t.open(t.file("patches/unborn/notes", "untracked\n"))
local function abort()
  press "M-x git.am_abort RET"
  t.ok(t.screen():find("Abort this patch series?", 1, true), t.screen())
end
abort()
t.file("patches/unborn/a.txt", "resolution\n")
t.eq(t.git.git(unborn, "add", "a.txt").code, 0)
press "y"
t.expect_messages("Git status changed meanwhile: nothing was aborted")
t.eq(t.git.git(unborn, "show", ":a.txt").stdout, "resolution\n", "the later resolution survived")
abort()
press "y"
t.eq(t.git.git(unborn, "ls-files").stdout, "", "an unchanged abort cleared the index")
t.eq(io.open(unborn .. "/.git/rebase-apply/applying"), nil, "the series ended")
