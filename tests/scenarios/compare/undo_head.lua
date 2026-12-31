-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Undo from the HEAD pane reverses its copies until an edit from the file's window intervenes.
-- ext: git, proc

local t = ned.test
t.scheme "ned-adv360"
t.resize(120, 24)
local dir = t.git.fixture("demo")
local function git(...)
  local r = t.git.git(dir, ...)
  t.eq(r.code, 0, table.concat({ ... }, " ") .. ": " .. tostring(r.stderr))
end
local head = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n"
local file = "one\n2\nthree\n"
git("stash", "push", "-q", "-u")
t.file(dir .. "/notes.txt", head)
git("add", "notes.txt")
git("commit", "-q", "-m", "Notes")
t.file(dir .. "/notes.txt", file)

local function wait_for(ready, what)
  for _ = 1, 300 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s\n%s"):format(what, t.screen(), t.buffer("Messages") or ""))
end

local function windows()
  return tonumber(t.lua [[ return #ned.window.list() ]])
end

local function select(n)
  t.lua(([[ ned.window.list()[%d]:select() ]]):format(n))
end

local function text()
  return t.buffer("notes.txt")
end

local function to_start()
  t.lua "ned.view.current():set_selections({0})"
end

t.open(dir .. "/notes.txt")
t.keys "M-x"
t.type "compare.with_head"
t.keys "RET"
wait_for(function() return windows() == 2 and t.buffer("notes.txt @ HEAD") == head end, "HEAD's window")

select(1)
to_start()
t.keys ","
t.keys "C"
wait_for(function() return text() == "one\ntwo\nthree\n" end, "the copy")
t.keys "b"
t.eq(text(), file, "b on HEAD's side undid the copy in the file")
t.expect_echo("Undo")
t.keys "B"
t.eq(text(), "one\ntwo\nthree\n", "B redid it")
t.expect_echo("Redo")

select(2)
to_start()
t.keys "t"
t.type "x"
t.keys "ESC"
t.eq(text(), "xone\ntwo\nthree\n", "typed")
select(1)
t.keys "b"
t.expect_echo("The other side changed since; undo it there")
t.eq(text(), "xone\ntwo\nthree\n", "neither the typing nor the copy undone")
select(2)
t.keys "b"
t.eq(text(), "one\ntwo\nthree\n", "the file's window undid its typing")
select(1)
t.keys "b"
t.eq(text(), file, "then b on HEAD's side undid the copy")

to_start()
t.keys ","
t.keys ","
t.keys "C"
t.eq(text(), (head:gsub("two", "2")), "the many-line copy")
t.keys "b"
t.eq(text(), file, "one b took the whole hunk back")
t.keys "b"
t.expect_echo_match("read%-only")
t.eq(text(), file)

local function undo_key()
  return t.lua [[ return ned.keymap.lookup("b").cmd ]]
end
t.eq(undo_key(), "compare.undo")
to_start()
t.keys "<f3> <right> <f4> C-x C-k b step RET b y"
t.eq(undo_key(), "macro.step")
t.keys "q"
t.settle()
t.eq(undo_key(), "undo.undo")
t.keys "M-x macro.save RET"
t.settle()
t.keys "M-x settings.reload RET"
t.settle()
t.eq(undo_key(), "undo.undo", "the saved comparison key stays in the comparison")
