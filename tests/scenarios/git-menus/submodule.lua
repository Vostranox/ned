-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The submodule menu updates nested modules recursively and protects local changes on removal.
-- ext: git

local t = ned.test
t.scheme "ned-adv360"
local base = t.file("subs/README", "fixture\n"):match("^(.*)/README$")
local super, sub = base .. "/super", base .. "/super/sub"

local function git(dir, ...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, table.concat({ ... }, " ") .. ": " .. out.stderr)
  return out.stdout
end

local function settle()
  t.ok(t.git.wait(20000), "the repositories and the git buffers settle")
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

local function exists(path)
  local file = io.open(path, "rb")
  if file then
    file:close()
  end
  return file ~= nil
end

local function process_log()
  press "$"
  local text = t.buffer("process: super") or ""
  press "q"
  return text
end

local allow = { "-c", "protocol.file.allow=always" }
for _, name in ipairs({ "nested", "sub", "super" }) do
  git(base, "init", "-q", "-b", "main", name)
  t.file("subs/" .. name .. "/README", name .. "\n")
  git(base .. "/" .. name, "add", "README")
  git(base .. "/" .. name, "commit", "-q", "-m", "Create " .. name)
end
git(base .. "/sub", allow[1], allow[2], "submodule", "add", "-q", "../nested", "nested")
git(base .. "/sub", "commit", "-q", "-m", "Add nested")
git(super, allow[1], allow[2], "submodule", "add", "-q", "../sub", "sub")
git(super, allow[1], allow[2], "submodule", "update", "-q", "--init", "--recursive")
git(super, "commit", "-q", "-m", "Add sub")
git(super, "submodule", "deinit", "-q", "--all", "-f")
t.ok(not exists(sub .. "/.git") and not exists(sub .. "/nested/.git"), "the fixture starts unpopulated")

t.git.open(super)
t.open(super .. "/README")
press "M-x git.status_dwim RET"

-- Synchronization only needs a registered URL, even before the first checkout.
press "f"
t.ok(not t.buffer("menu"):find("submodules", 1, true), t.screen())
press "C-g"
press "'"
t.ok(t.buffer("menu"):find("Populate ", 1, true), t.screen())
t.ok(not t.buffer("menu"):find("Unpopulate", 1, true), t.screen())
t.ok(not t.buffer("menu"):find("Synchronize", 1, true), t.screen())
press "r"
press "RET"
local key = "submodule.sub.url"
local original = git(super, "config", key):gsub("\n$", "")
git(super, "config", "-f", ".gitmodules", key, "moved.git")
press "'"
t.ok(t.buffer("menu"):find("Synchronize", 1, true), t.screen())
press "s"
press "RET"
t.eq(git(super, "config", key), "moved.git\n")
git(super, "config", "-f", ".gitmodules", key, "../sub")
git(super, "config", key, original)

press "'"
press "- f"
press "U"
eventually(function()
  return exists(sub .. "/.git") and exists(sub .. "/nested/.git")
end, "sub and the nested module are populated")
local status = git(super, "submodule", "status", "--recursive")
t.ok(not status:find("^%-") and not status:find("\n%-"), "no module left uninitialized:\n" .. status)
t.ok(
  process_log():find("submodule update --init --recursive --force", 1, true),
  "the menu's switches reach the command line"
)

-- Only the submodule has a remote.
t.lua [[ ned.env.set("GIT_ALLOW_PROTOCOL", "file") ]]
for _, keys in ipairs({ { "f", "m" }, { "'", "- f f" } }) do
  git(base .. "/sub", "commit", "-qm", "Advance", "--allow-empty")
  press(keys[1])
  press(keys[2])
  t.eq(git(sub, "rev-parse", "origin/main"), git(base .. "/sub", "rev-parse", "HEAD"))
end

press "' !"
t.type "cd ."
press "RET"
local builtin = process_log()
t.ok(builtin:match('0 git [^\n]*submodule foreach "cd %."'), builtin)

press "'"
t.ok(t.buffer("menu"):find("Unpopulate", 1, true), t.screen())
t.ok(not t.buffer("menu"):find("Populate ", 1, true), t.screen())
press "- r"
press "!"
t.ok(t.screen():find("git submodule foreach --recursive", 1, true), "the shell prompt names the command")
t.type "git rev-parse HEAD"
settle()
press "RET"
local log = process_log()
t.ok(log:find("submodule foreach --recursive \"git rev-parse HEAD\"", 1, true), log)
local sub_head = git(sub, "rev-parse", "HEAD")
local nested_head = git(sub .. "/nested", "rev-parse", "HEAD")
t.ok(log:find("Entering 'sub'\n" .. sub_head, 1, true), "sub's head is printed:\n" .. log)
t.ok(log:find("Entering 'sub/nested'\n" .. nested_head, 1, true), "the nested module's head is printed")

t.file("subs/super/README", "super changed\n")
press "'"
press "!"
t.type "sleep 30"
settle()
t.keys "RET"
t.settle()
t.advance(1000)
t.settle()
t.keys "S"
t.settle()
t.ok(tostring(t.echo()):find("git is busy: git submodule foreach \"sleep 30\"", 1, true), tostring(t.echo()))
t.eq(git(super, "diff", "--cached", "--name-only"), "")
t.keys "C-g"
t.settle()
t.keys "$"
t.settle()
local running = (t.buffer("process: super") or ""):match("[^\n]*submodule foreach \"sleep 30\"[^\n]*")
t.ok(running and running:match("^%s*run "), "the foreach still runs: " .. tostring(running))
t.keys "k"
t.settle()
t.ok(t.screen():find("Kill git submodule foreach \"sleep 30\"?", 1, true), t.screen())
t.keys "y"
settle()
local stopped = (t.buffer("process: super") or ""):match("[^\n]*submodule foreach \"sleep 30\"[^\n]*")
t.ok(stopped and not stopped:match("^%s*0 ") and not stopped:match("^%s*run "), "k stopped it: " .. tostring(stopped))
press "q"

local function dirty_question()
  press "y"
  eventually(function()
    return t.screen():find("Remove dirty module sub?", 1, true) ~= nil
  end, "only sub has uncommitted changes")
end

local function force_remove()
  press "'"
  press "- f"
  press "k"
  press "RET"
  dirty_question()
  press "y"
end

-- Leave both edits on disk when the parent stash cannot store the child edit.
local child = sub .. "/nested"
t.file("subs/super/sub/README", "parent edit\n")
t.file("subs/super/sub/nested/README", "only copy\n")
force_remove()
t.ok(git(child, "diff"):find("+only copy", 1, true), "the nested edit survives")
t.ok(git(sub, "diff"):find("+parent edit", 1, true), "the parent edit stays on disk")
t.eq(git(sub, "stash", "list"), "")
git(sub, "restore", "README")
git(child, "restore", "README")

git(child, "update-index", "--assume-unchanged", "README")
t.file("subs/super/sub/nested/README", "hidden edit\n")
t.eq(git(sub, "status", "--porcelain", "--ignore-submodules=none"), "")
force_remove()
git(child, "update-index", "--no-assume-unchanged", "README")
t.ok(git(child, "diff"):find("+hidden edit", 1, true), "an edit hidden from both status reads survives")
git(child, "restore", "README")

t.file("subs/super/sub/README", "sub changed\n")
press "'"
press "k"
press "RET"
press "y"
t.ok(exists(sub .. "/README"), "the dirty module stays")
t.ok((t.buffer("Messages") or ""):find("Omitting module sub, it has uncommitted changes", 1, true))
press "'"
press "- a"
t.keys "k"
eventually(function()
  return t.screen():find("Remove 1 module?", 1, true) ~= nil
end, "-a k asks for every module at once")
press "y"
t.ok(not t.screen():find("Remove module sub?", 1, true), "-a asks once:\n" .. t.screen())
t.ok(exists(sub .. "/README"), "the dirty module stays")

-- A save in a sibling while the question is open must survive a decline.
git(super, allow[1], allow[2], "submodule", "add", "-q", "../nested", "zpeer")
git(super, "commit", "-qm", "Add peer")
press "'"
press "- f"
press "- a"
press "k"
eventually(function()
  return t.screen():find("Remove 2 modules?", 1, true) ~= nil
end, "Remove All includes the newly added sibling")
dirty_question()
t.file("subs/super/zpeer/README", "saved meanwhile\n")
press "n"
eventually(function()
  return (t.buffer("Messages") or ""):find("Omitting 2 modules", 1, true) ~= nil
end, "both modules are omitted after declining")
t.ok(git(super .. "/zpeer", "diff"):find("+saved meanwhile", 1, true), "the sibling edit survives")
t.ok(git(sub, "diff"):find("+sub changed", 1, true), "the declined module stays")

-- A different child commit is recoverable, unlike a worktree edit.
git(child, "commit", "-qm", "New child tip", "--allow-empty")
git(child, "update-index", "--skip-worktree", "README")
force_remove()
eventually(function()
  return not exists(sub .. "/README")
end, "the module is removed")
local backup = git(super, "--git-dir=.git/modules/sub", "log", "-g", "--format=%gs", "refs/stash")
t.ok(backup:find("backup before removal of this module", 1, true), "its changes are kept: " .. backup)
