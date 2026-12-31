-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The interactive rebase editor keeps Git waiting until the todo list is submitted.
-- ext: api, git

local t = ned.test
t.lua [[ ned.opt.language.cc_program = "no-grammar-compiler" ]] -- Edit the todo list offline.
t.scheme "ned-adv360"
local server = t.api.start()
t.ok(server.edit, "the ned-edit helper exists (cargo build -p ned)")
local dir = t.git.fixture("linear")
t.open(dir .. "/b.py")
t.keys "M-x git.status_dwim RET"
t.ok(t.git.wait(20000), "the status is ready")

local function current()
  return t.lua "return ned.buffer.current().name"
end

t.keys "M-<"
t.keys "r"
t.ok(t.git.wait(20000), "the rebase menu has read the branch and sequence state")
t.ok((t.buffer("menu") or ""):find("interactively", 1, true), "the rebase menu shows:\n" .. t.screen())
t.keys "i"
local older = t.git.git(dir, "rev-parse", "--short", "HEAD~1").stdout:gsub("%s+$", "")
for _ = 1, 100 do
  t.git.wait(100)
  t.settle()
  if current():find("^git%-log%-select") and t.screen():find(older, 1, true) then
    break
  end
end
t.ok(current():find("^git%-log%-select") ~= nil, "the first commit is picked from the log:\n" .. t.screen())
t.ok(t.git.wait(20000), "the log is ready to select a commit")
t.lua(([[
  local b = ned.buffer.current()
  local at = b:text(0, b:len()):find(%q, 1, true) - 1
  ned.view.current():set_selections({ at })
]]):format(older))
t.keys "."
for _ = 1, 200 do
  t.settle()
  if current() == "git-rebase-todo" then
    break
  end
  t.git.wait(100)
end
t.eq(current(), "git-rebase-todo", "the todo list opens")
t.eq(t.lua "return ned.mode.current()", "git-rebase-plan", "in the rebase mode")
t.eq(t.lua "return ned.modal.current()", "special", "in its state")
t.eq(t.lua "return ned.language.of()", "git-rebase", "the todo list uses the pack grammar")
local todo = t.buffer("git-rebase-todo")
t.ok(todo:find("^pick %x+ [# ]*Update readme") and todo:find("\npick %x+ [# ]*Add helper"), "both commits:\n" .. todo)

local function face_at(needle, offset)
  return t.lua(([[
    local b = ned.buffer.current()
    local at = b:text(0, b:len()):find(%q, 1, true) - 1 + %d
    for _, d in ipairs(ned.decor.namespace("git-rebase"):get(b, { within = { at, at + 1 } })) do
      if d.face and d.from <= at and at < d.to then
        return d.face
      end
    end
    return "none"
  ]]):format(needle, offset))
end
local hash = todo:match("^pick (%x+)")
t.keys "C-x g"
for _ = 1, 100 do
  t.git.wait(100)
  t.settle()
  if (t.buffer("linear") or ""):find("pick " .. hash, 1, true) then break end
end
local status = t.buffer("linear")
t.ok(status:find("pick " .. hash, 1, true) and not status:find("\ndone ", 1, true), status)
t.keys "q"
t.settle()
t.eq(current(), "git-rebase-todo")
t.keys "d g"
for _ = 1, 100 do
  t.git.wait(100)
  if current():find("^Minibuf") then break end
end
t.ok(current():find("^Minibuf"), t.screen())
t.keys "y"
for _ = 1, 100 do
  t.git.wait(100)
  t.settle()
  if t.buffer("git-rebase-todo") == todo then break end
end
t.eq(t.buffer("git-rebase-todo"), todo, "Reread the original plan")
t.eq(t.lua [[ return ned.keymap.lookup("C-c C-k").cmd ]], "edit_session.cancel")
t.eq(t.lua [[ return ned.keymap.lookup("C-c C-c").cmd ]], "edit_session.finish")
t.keys "M->"

t.eq(face_at("pick", 0), "git-rebase-action", "the action")
t.eq(face_at(hash, 0), "git-rebase-hash", "the hash")
t.eq(face_at("Update readme", 0), "git-rebase-description", "the subject")
t.eq(face_at("[docs]", 1), "git-keyword", "a keyword in the subject")
t.eq(face_at("# Rebase", 0), "syntax-comment", "a comment")
t.eq(face_at(" onto ", 6), "git-rebase-comment-hash", "the hash the rebase goes onto")
t.eq(face_at("Commands:", 0), "git-rebase-comment-heading", "the commands' heading")
t.keys "k"
t.eq(face_at("# pick", 2), "git-rebase-killed-action", "a commented-out commit is killed")
t.lua [[ local v = ned.view.current(); v:set_selections({ v.buffer:pos { line = 1, col = 0 } }) ]]
t.keys "k"
t.eq(face_at(hash, -5), "git-rebase-action", "and an action again once it is back")

t.keys "q"
t.settle()
t.eq(current(), "git-rebase-todo", "`q` leaves the todo list where it is")

t.lua [[ local v = ned.view.current(); v:set_selections({ v.buffer:pos { line = 2, col = 0 } }) ]]
t.keys "f"
t.ok(t.buffer("git-rebase-todo"):find("\nfixup %x+ [# ]*Add helper"), "`f` makes the line a fixup")
t.keys "C-c C-c"
-- The first pick already has the final subject, while HEAD is still detached.
t.ok(t.git.wait(20000), "the rebase has finished")
t.eq(t.git.git(dir, "symbolic-ref", "--short", "HEAD").stdout, "main\n", t.screen())
t.eq(t.git.git(dir, "log", "-2", "--format=%s").stdout, "Update readme [docs]\nInitial commit\n",
  "the two commits are one")
t.ok(t.git.git(dir, "show", "HEAD:src/lib.rs").stdout:find("fn helper", 1, true), "with both changes")
