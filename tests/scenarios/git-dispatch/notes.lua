-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- The notes menu edits and removes commit notes and can push their ref to a remote.
-- ext: git

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.prompt.inline_reveal = "always" ]]
t.lua [[ require("ned.git.menus")["git.push"].detail = 6 ]]
local top = t.file("notes/README", "fixture\n"):match("^(.*)/README$")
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
  for _ = 1, 200 do
    if check() then
      return
    end
    t.git.wait(100)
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

local function current()
  return t.lua "return ned.buffer.current().name"
end

local function edit(rev)
  press "T"
  press "T"
  t.type(rev)
  settle()
  t.keys "RET"
  -- Git waits for its editor until the note is finished.
  eventually(function() return current() == "NOTES_EDITMSG" end, "the note opens")
end

t.git.git(top, "init", "-q", "--bare", "remote.git")
t.git.git(top, "init", "-q", "-b", "main", "repo")
t.file("notes/repo/a.txt", "a\n")
git("add", ".")
git("commit", "-q", "-m", "First")
git("remote", "add", "origin", "../remote.git")
t.file("notes/repo/a.txt", "a\nchanged\n")

local repo = t.git.open(dir)
t.open(dir .. "/a.txt")
press "M-x git.status_dwim RET"

press "T"
t.ok(t.screen():find("Prune", 1, true) and t.screen():find("core.notesRef", 1, true), "the notes menu: " .. t.screen())
press "- n"
for _, key in ipairs { "T", "r", "m" } do
  press(key)
  t.eq(t.lua("return ned.menu.args()[1]"), "--dry-run", "only Prune accepts Dry run")
end
press "p"
t.ok(t.buffer(current()):find("notes prune --dry-run", 1, true), "Prune forwards Dry run to Git")
press "q"
t.lua [[ ned.window.current():split("right") ]]
edit "HEAD"
t.ok(t.buffer("NOTES_EDITMSG"):find("# Write/edit the notes for the following object:", 1, true), "with git's comments")
t.advance(1000)
t.ok(not (t.echo() or ""):find("Running git notes", 1, true), t.echo())
local function select_window(name)
  t.lua(([[
    for _, v in ipairs(ned.view.list()) do
      if v.buffer.name == %q then v:select() return end
    end
  ]]):format(name))
  t.eq(current(), name)
end
select_window("repo")
local row = assert(t.buffer("repo"):find("modified   a.txt", 1, true))
t.lua(("ned.view.current():set_selections({%d})"):format(row - 1))
t.keys "s"
eventually(function() return git("diff", "--cached", "--name-only") == "a.txt" end, "stage during note edit")
select_window("NOTES_EDITMSG")
t.lua [[ ned.buffer.current():insert(0, "Reviewed by ned") ]]
t.keys "C-c C-c"
eventually(function()
  return t.git.git(dir, "notes", "show", "HEAD").stdout == "Reviewed by ned\n"
end, "C-c C-c made it the commit's note")
t.eq(git("log", "-1", "--format=%N"), "Reviewed by ned\n", "the log shows it")
settle()
t.lua [[ ned.window.current():close() ]]
t.eq(current(), "repo")

git("tag", "-a", "annotated", "-m", "Release")
local tag = git("rev-parse", "annotated")
git("notes", "add", "-m", "Tag note", tag)
edit "annotated"
t.ok(t.buffer("NOTES_EDITMSG"):find("Tag note", 1, true), "the tag has its own note")
git("tag", "-f", "annotated", "HEAD")
t.lua [[ ned.buffer.current():insert(0, "Edited ") ]]
t.keys "C-c C-c"
eventually(function() return git("notes", "show", tag) == "Edited Tag note" end, "the original tag was edited")
t.eq(git("notes", "show", "HEAD"), "Reviewed by ned", "the commit note stays untouched")

settle()
press "T"
press "- n"
t.eq(t.lua("return ned.menu.args()[1]"), "--dry-run")
press "C-x s C-q"
press "M-x git.notes_remove RET"
answer "HEAD"
t.eq(git("notes", "show", "HEAD"), "Reviewed by ned", "dry run never removes the note")
press "$"
t.ok(t.buffer("process: repo"):find("notes remove --dry-run", 1, true), "Git receives the switch")
press "q"

press "T"
press "C-x C-k C-q"
git("config", "core.commentChar", ";")
local note = "#384 investigate\u{a0}"
git("notes", "add", "-f", "-m", note, "HEAD")
git("notes", "--ref=team", "add", "-m", "Team", "HEAD")
edit "HEAD"
t.ok(t.buffer("NOTES_EDITMSG"):find("; Write/edit", 1, true))
git("config", "core.notesRef", "refs/notes/team")
press "C-c C-c"
t.eq(git("notes", "show", "HEAD"), "Team", "the new default is untouched")
git("config", "--unset", "core.notesRef")
t.eq(git("notes", "show", "HEAD"), note, "the hash and nonbreaking space belong to the note")

press "P"
press "n"
answer "commits"
eventually(function()
  return t.git.git(top .. "/remote.git", "notes", "show", git("rev-parse", "HEAD")).code == 0
end, "P n pushed the notes")

press "T"
press "r"
answer "HEAD"
eventually(function()
  return t.git.git(dir, "notes", "show", "HEAD").code ~= 0
end, "T r removed the note")

local function read(path)
  local file = io.open(dir .. "/" .. path, "rb")
  if not file then
    return nil
  end
  local text = file:read("a")
  file:close()
  return text
end

local head = git("rev-parse", "HEAD")
local pending = ".git/NOTES_MERGE_WORKTREE/" .. head
press "T m"
answer ""
t.eq(current(), "repo")
t.ok(not (t.echo() or ""):find("no spaces", 1, true))
git("notes", "--ref=-other", "add", "-m", "Other note", "HEAD")
git("notes", "add", "-f", "-m", "Own note", "HEAD")
press "T"
press "m"
answer "-other"
eventually(function()
  return read(pending) ~= nil
end, "T m stopped on the conflicting note")
t.file("notes/repo/" .. pending, "Merged note\n")
press "T"
t.ok((t.buffer("menu") or ""):find("Commit merge", 1, true) and (t.buffer("menu") or ""):find("Abort merge", 1, true), t.screen())
press "c"
eventually(function()
  return read(pending) == nil
end, "T c committed the merge")
t.eq(git("notes", "show", "HEAD"), "Merged note", "with the resolved note")

git("notes", "--ref=-other", "add", "-f", "-m", "Other again", "HEAD")
press "T"
press "m"
answer "-other"
eventually(function()
  return read(pending) ~= nil
end, "T m stopped again")
assert(os.remove(dir .. "/" .. pending))
press "T"
t.ok(t.buffer("menu"):find("Abort merge", 1, true), "resolving by deletion keeps the merge open")
press "a"
t.ok(t.git.git(dir, "rev-parse", "--verify", "NOTES_MERGE_PARTIAL").code ~= 0, "T a aborted the merge")
t.eq(git("notes", "show", "HEAD"), "Merged note", "and kept the current note")

local global = t.file("notes/config", "[core]\n notesRef = refs/notes/global\n[notes]\n displayRef = refs/notes/shared\n")
t.lua(("ned.env.set('GIT_CONFIG_GLOBAL', %q)"):format(global))
local included = t.file("notes/included", "[notes]\n displayRef = refs/notes/included\n")
git("config", "--local", "include.path", included)
git("config", "--local", "core.notesRef", "refs/notes/commits")
git("config", "--local", "notes.displayRef", "refs/notes/local")
-- The external config edits refresh status. Menu actions need a stable section.
t.git.refresh(repo)
settle()
press "T"
press "c"
eventually(function()
  return t.buffer("Minibuf-1") == "core.notesRef: refs/notes/commits"
end, "the local notes ref is ready to edit")
answer ""
press "d"
eventually(function()
  return t.buffer("Minibuf-1") == "notes.displayRef: refs/notes/local"
end, "only the local display ref is offered for editing")
answer ",refs/notes/other"
-- Git writes each value separately. Wait until the menu has reread them both.
eventually(function()
  return (t.buffer("menu") or ""):find("refs/notes/local,refs/notes/other", 1, true)
end, "the menu has reread both local display refs")
t.eq(git("config", "--local", "--get-all", "core.notesRef"), "refs/notes/commits")
t.eq(git("config", "--local", "--get-all", "notes.displayRef"), "refs/notes/local\nrefs/notes/other")
t.eq(git("config", "--local", "--includes", "--get-all", "notes.displayRef"),
  "refs/notes/included\nrefs/notes/local\nrefs/notes/other")
t.eq(git("notes", "show", "HEAD"), "Merged note")
