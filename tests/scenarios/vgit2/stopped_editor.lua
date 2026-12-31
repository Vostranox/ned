-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Stopping Git while it waits for its editor ends the edit session and keeps the message as a draft.
-- ext: git

local t = ned.test
t.lua [[ ned.opt.language.cc_program = "no-grammar-compiler" ]] -- Edit the todo list offline.
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")

local function current()
  return t.lua "return ned.buffer.current().name"
end
local function in_session(name)
  return t.lua(([[
    for _, mode in ipairs(ned.buffer.get(%q).minors) do
      if mode == "opened-by-program" then return true end
    end
    return false
  ]]):format(name))
end

local function stop(name, command)
  g.wait(function() return current() == name end, name .. " opens")
  t.ok(in_session(name), "in an edit session")
  t.lua [[
    local b = ned.buffer.current()
    b.read_only = false
    b:insert(0, "# a draft\n")
  ]]
  g.command("git.process_buffer")
  g.point("process: linear", "run git " .. command)
  t.keys "k"
  g.wait(function() return t.screen():find("Kill git " .. command, 1, true) end, "the question")
  t.keys "y"
  t.settle()
  t.advance(6000)
  g.wait(function() return not in_session(name) end, "the session ends with git")
  t.ok(t.buffer(name):find("^# a draft\n"), "the draft stays")
  -- A grammar build can replace the echo as soon as the command ends.
  t.ok(t.git.wait(20000), "the stopped command returned")
  t.expect_messages("^" .. command .. " stopped$")
end

local head = g.git("rev-parse", "HEAD")
g.command("git.log_current")
g.point("log: linear", "Update readme")
g.command("git.rebase_interactive")
g.wait(function() return t.screen():find("Interactively rebase from", 1, true) end, "the first commit")
t.keys "RET"
stop("git-rebase-todo", "rebase")
t.eq(g.git("rev-parse", "HEAD"), head)

t.file(g.dir .. "/a.txt", "changed\n")
g.git("add", "a.txt")
t.open(g.dir .. "/b.py")
g.command("git.commit_create")
stop("COMMIT_EDITMSG", "commit")
t.eq(g.git("rev-parse", "HEAD"), head)
