-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Branch and tag names that look like Git options survive cloning and revision lookup.
-- ext: git

local t = ned.test
t.lua [[ ned.opt.language.cc_program = "no-grammar-compiler" ]] -- Edit the todo list offline.
t.scheme "ned-adv360"
t.resize(200, 32)
t.lua [[ ned.opt.prompt.inline_reveal = "always" ]]
local base = t.file("names/README", "fixture\n"):match("^(.*)/README$"):gsub("\\", "/")
local origin, dir = base .. "/origin", base .. "/clone"

local function git(where, ...)
  local out = t.git.git(where, ...)
  t.eq(out.code, 0, table.concat({ ... }, " ") .. ": " .. out.stderr)
  return out.stdout
end

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.git.wait(20)
    t.settle()
    if ready() then return end
  end
  error(("timed out waiting for %s\n%s\n%s"):format(what, t.screen(), t.buffer("Messages") or ""))
end

local function exists(path)
  local f = io.open(path, "rb")
  if f then f:close() end
  return f ~= nil
end

local function notes()
  local f = assert(io.open(dir .. "/notes", "rb"))
  local text = f:read("a")
  f:close()
  return text
end

local pack, exec = "--upload-pack=touch${IFS}ran;git-upload-pack", "--exec=touch${IFS}ran"
t.file("names/origin/notes", "keep me\n")
git(origin, "init", "-q", "-b", "main")
git(origin, "add", ".")
git(origin, "commit", "-qm", "The first commit")
git(origin, "update-ref", "refs/heads/--output=notes", "HEAD")
git(origin, "update-ref", "refs/heads/" .. pack, "HEAD")
git(origin, "update-ref", "refs/tags/" .. exec, "HEAD")
git(origin, "symbolic-ref", "HEAD", "refs/heads/--output=notes")
git(base, "clone", "-q", "origin", "clone")
t.eq(git(dir, "symbolic-ref", "HEAD"), "refs/heads/--output=notes\n", "the clone keeps the name")

t.open(dir .. "/notes")
for _, command in ipairs { "git.log_current", "git.log_related", "git.log_buffer_file", "git.reflog_current" } do
  t.keys("M-x " .. command .. " RET")
  local shown = command == "git.reflog_current" and "Reflog for refs/heads/--output=notes" or "The first commit"
  wait_for(function() return t.screen():find(shown, 1, true) end, command)
  t.eq(notes(), "keep me\n", command .. " wrote no file")
  t.open(dir .. "/notes")
end

local function rebase()
  t.keys "M-x git.rebase_branch RET"
  wait_for(function() return t.screen():find("Rebase --output=notes onto", 1, true) end, "the prompt")
end
rebase()
t.type "refs/tags"
wait_for(function() return t.screen():find("refs/tags/--exec=", 1, true) end, "the tag offered in full")
t.keys "C-g"
rebase()
t.type "--exec=touch${IFS}typed"
t.keys "RET"
wait_for(function() return (t.echo() or ""):find("Invalid branch or revision: --exec=", 1, true) end, "the refusal")

t.keys "M-x git.fetch_branch RET"
wait_for(function() return t.screen():find("Fetch from remote", 1, true) end, "the remote")
t.keys "RET"
wait_for(function() return t.screen():find("--upload-pack=", 1, true) end, "the remote's branches")
t.type(pack)
t.keys "RET"
wait_for(function() return exists(dir .. "/.git/FETCH_HEAD") end, "the fetch")
t.ok(t.git.wait(20000))
for _, where in ipairs { dir, origin, base } do t.ok(not exists(where .. "/ran"), "nothing ran in " .. where) end

t.open(t.file(dir .. "/.git/rebase-merge/git-rebase-todo", "pick --output=stolen The first commit\n"))
t.keys "M-x git.rebase_show_commit RET"
wait_for(function() return (t.echo() or ""):find("Not on a commit line", 1, true) end, "no commit at point")
t.ok(not exists(dir .. "/stolen"), "the todo list wrote no file")
