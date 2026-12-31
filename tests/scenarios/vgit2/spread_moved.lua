-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Spreading changes makes fixup commits. The branch must still be the one the user picked them on.
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
t.lua [[ ned.menus.edit("git.commit", {}, {detail = 7}) ]]
local tool
for _, name in ipairs { "git-absorb", "git-autofixup" } do
  tool = t.file("tools/" .. name, "#!/bin/sh\necho ran > .git/ran\n")
  t.proc.script(tool)
end
local bin = tool:match("^(.*)/[^/]*$")
t.lua(("ned.env.set('PATH', %q)"):format(bin .. (t.windows and ";" or ":") .. os.getenv("PATH")))
r.git("branch", "other")
r.write("a.txt", "unstaged\n")
r.open()
local function refused(key)
  t.keys(key)
  r.echoes "main is no longer checked out"
  r.idle()
  t.eq(r.read(".git/ran"), nil)
  t.eq(r.git("diff", "--cached", "--name-only"), "")
  r.git("switch", "-q", "main")
end
r.run "git.commit_absorb"
r.shows "Absorb all unstaged changes?"
t.keys "y"
r.shows "Base"
t.keys "q"
r.idle()
t.eq(r.git("diff", "--cached", "--name-only"), "", "quitting the picker leaves the index alone")
t.eq(r.read(".git/ran"), nil)
r.run "git.commit_absorb"
r.shows "Absorb all unstaged changes?"
r.git("switch", "-q", "other")
refused("y")
r.run "git.commit_autofixup"
r.shows "Base"
r.git("switch", "-q", "other")
refused(".")

r.git("init", "-q", "-b", "main", "../module")
r.commit("First", { file = "one\n" }, r.top .. "/module")
r.git("-c", "protocol.file.allow=always", "submodule", "add", "-q", "../module", "sub")
local head = r.commit("Add module")
r.git("branch", "-f", "other", head)
local next_commit = r.commit("Second", { file = "two\n" }, r.dir .. "/sub")
r.run "git.commit_absorb_modules"
r.shows "Add module"
r.shows "Base"
r.git("switch", "-q", "other")
-- Let the log refresh before picking Base. The tip would leave no commit to fix up.
r.idle()
t.lua [[ ned.view.current():set_selections({ ned.buffer.current():text():find("Base", 1, true) - 1 }) ]]
refused(".")
t.eq(r.git("rev-parse", "other"), head)
t.eq(r.git("rev-parse", "main"), head)
t.eq(r.git_in(r.dir .. "/sub", "rev-parse", "HEAD"), next_commit)

-- A module fixup writes COMMIT_EDITMSG even though it supplies its own message.
r.write("a.txt", "staged\n")
r.git("add", "a.txt")
r.run "git.commit_create"
local function editing()
  return t.lua("return ned.buffer.current().name") == "COMMIT_EDITMSG"
end
r.eventually(editing, "the message opens")
t.lua [[ ned.buffer.current():insert(0, "Keep this draft\n") ]]
r.run "file.save"
r.eventually(function() return r.read(".git/COMMIT_EDITMSG"):find("Keep this draft") end, "draft saved")
local draft = r.read(".git/COMMIT_EDITMSG")
t.lua [[ ned.window.current():set_buffer(ned.buffer.get("README")) ]]
t.eq(t.lua("return ned.buffer.current().name"), "README")
r.run "git.commit_absorb_modules"
r.eventually(editing, "the module command returns to the open message")
t.eq(r.read(".git/COMMIT_EDITMSG"), draft)
t.eq(r.git("rev-parse", "HEAD"), head)
t.keys "C-c C-c"
r.idle()
t.eq(r.git("rev-parse", "HEAD^"), head)
t.eq(r.git("log", "-1", "--format=%s"), "Keep this draft")
t.eq(r.git("rev-parse", "HEAD:sub"), r.git("rev-parse", head .. ":sub"))

r.git("add", "sub")
local later = r.commit("Third", { file = "three\n" }, r.dir .. "/sub")
r.write("b.txt", "unrelated\n")
r.git("add", "b.txt")
r.git("config", "core.hooksPath", ".git/hooks")
r.hook("pre-commit", "echo rejected > .git/rejected\nexit 1\n")
local function fixup(keys)
  r.run "git.commit"
  r.shows "Updated modules"
  t.keys(keys)
  r.shows "Base"
  r.idle()
  t.lua [[ ned.view.current():set_selections({ ned.buffer.current():text():find("Base", 1, true) - 1 }) ]]
  t.keys "."
  r.idle()
end
local function verify()
  local before = r.git("rev-parse", "HEAD")
  fixup("X")
  t.eq(r.git("rev-parse", "HEAD"), before)
  t.ok(r.read(".git/rejected"))
  assert(os.remove(r.dir .. "/.git/rejected"))
  fixup("- h X")
  t.eq(r.read(".git/rejected"), nil)
end
verify()
t.eq(r.git("log", "-1", "--format=%s"), "fixup! Add module")
t.eq(r.git("rev-parse", "HEAD:sub"), next_commit)
t.eq(r.git_in(r.dir .. "/sub", "rev-parse", "HEAD"), later)
t.eq(r.git("diff", "--cached", "--name-only"), "b.txt")
verify()
t.eq(r.git("rev-parse", "HEAD:sub"), later)
t.eq(r.git("diff", "--cached", "--name-only"), "b.txt")
