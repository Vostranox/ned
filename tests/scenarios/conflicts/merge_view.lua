-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Merge panes follow the same conflict and can copy and undo each side independently.
-- ext: git, proc

local t = ned.test
t.scheme "ned-adv360"
t.resize(120, 50)
local dir = t.git.fixture("merge-view")
local function unmerged()
  local result = t.git.git(dir, "diff", "--name-only", "--diff-filter=U")
  t.eq(result.code, 0, result.stderr)
  return result.stdout
end
t.eq(unmerged(), "a.txt\n", "the merge stops on the conflicts in a.txt")
local original = assert(io.open(dir .. "/a.txt", "rb"))
local seven = original:read("a")
original:close()
t.file(dir .. "/.gitattributes", "a.txt conflict-marker-size=12\n")
t.eq(t.git.git(dir, "checkout", "--conflict=diff3", "--", "a.txt").code, 0)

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

local function names()
  return t.lua [[
    local out = {}
    for _, w in ipairs(ned.window.list()) do
      out[#out + 1] = w.buffer.name
    end
    return table.concat(out, "|")
  ]]
end

local VIEW = "a.txt @ ours|a.txt @ theirs|a.txt"

local function select(name)
  t.lua(([[
    for _, w in ipairs(ned.window.list()) do
      if w.buffer.name == %q then
        w:select()
      end
    end
  ]]):format(name))
end

local function line_in(name)
  return tonumber(t.lua(([[
    for _, w in ipairs(ned.window.list()) do
      if w.buffer.name == %q then
        return w.buffer:line_col(w:selections()[1].head).line
      end
    end
  ]]):format(name)))
end

local function lines_at()
  return ("%d %d %d"):format(line_in("a.txt @ ours"), line_in("a.txt @ theirs"), line_in("a.txt"))
end

local function file()
  return t.buffer("a.txt") or ""
end

local wrapper = t.file("hold-porcelain", [[
case " $* " in
  *" status -z --porcelain=v2 "*)
    : > "$0.entered"
    while test -f "$0.hold"; do sleep .02; done ;;
esac
]])
assert(io.open(wrapper .. ".hold", "wb")):close()
t.lua(("ned.opt.git.program = %q"):format(t.proc.script(wrapper, "before_git")))
t.git.open(dir)
t.ok(t.git.wait(20000))
t.open(dir .. "/b.py")
t.keys "M-x git.status_dwim RET"
wait_for(function()
  local entered = io.open(wrapper .. ".entered", "rb")
  if entered then entered:close() end
  return entered and t.screen():find("Unstaged changes +%d")
end, "the diff before porcelain")
local function at(text)
  local status = "\n" .. (t.buffer("merge-view") or "")
  local found = status:find("\n[^\n]*" .. text)
  t.ok(found, "no " .. text .. " in:\n" .. status)
  t.lua(("ned.view.current():set_selections({%d})"):format(found - 1))
end
if not t.buffer("merge-view"):find("unmerged%s+a%.txt") then
  at("Unstaged changes")
  t.keys "TAB"
end
wait_for(function() return t.screen():find("a.txt", 1, true) end, "the unmerged file")
at("unmerged%s+a%.txt")
local before = names()
t.keys "M-x"
t.type "git.compare_dwim"
t.keys "RET"
wait_for(function()
  t.ok(not t.screen():find("Stage file", 1, true), t.screen())
  return names() == VIEW
end, "the merge view from git's e")
assert(os.remove(wrapper .. ".hold"))
t.ok(t.git.wait(20000))
t.eq(t.lua [[ return ned.window.current().buffer.name ]], "a.txt", "the file's window selected")
t.eq(t.buffer("a.txt @ ours"), "line 1\nline 2 on main\nline 3\nline 4\nline 5\nline 6 on main\nline 7\nline 8\n",
  "ours as git's stage 2, no markers")
t.ok(t.buffer("a.txt @ theirs"):find("line 6 on topic", 1, true), "theirs as stage 3")
t.eq(t.lua [[ return tostring(ned.buffer.get("a.txt @ ours").read_only) ]], "true", "the panes read-only")
t.eq(lines_at(), "2 2 2", "all three on the first conflict")
t.ok(file():find("<<<<<<<<<<<< ", 1, true), "the first visit uses the file's marker width")

select("a.txt @ ours")
t.keys "q"
wait_for(function() return names() == before end, "the layout from before the view")
t.ok(not t.buffer("a.txt @ ours") and not t.buffer("a.txt @ theirs"), "the panes killed")

t.open(dir .. "/a.txt")
t.lua [[ ned.window.delete_others() ]]
t.file(dir .. "/.gitattributes", "a.txt conflict-marker-size=7\n")
t.file(dir .. "/a.txt", seven)
t.keys "M-x buffer.revert RET"
wait_for(function() return t.screen():find("── ours (HEAD) ─", 1, true) ~= nil end, "the conflict mode")
t.keys "m ="
wait_for(function() return names() == VIEW end, "the merge view")
t.keys "m ="
wait_for(function() return names() == "a.txt" end, "closed by the same key")
t.keys "m ="
wait_for(function() return names() == VIEW end, "opened again, alone")
t.keys "M-x"
t.type "conflict.merge_view"
t.keys "RET"
wait_for(function() return names() == "a.txt" end, "closed by the same command")
t.keys "m ="
wait_for(function() return names() == VIEW end, "the merge view again")

t.keys ","
t.eq(lines_at(), "6 6 12", "the second conflict in each")
t.expect_echo("Conflict 2 of 2")
select("a.txt @ ours")
t.keys "."
t.eq(lines_at(), "2 2 2", "the first again, from ours's pane")

t.keys "C"
wait_for(function() return file():find("line 1\nline 2 on main\nline 3\n", 1, true) ~= nil end, "ours taken")
select("a.txt @ theirs")
t.keys "C"
wait_for(function() return file():find("line 2 on main\nline 2 on topic\nline 3\n", 1, true) ~= nil end,
  "theirs after ours")
t.expect_echo("Theirs after ours in the file")
t.keys "b"
t.ok(file():find("line 1\nline 2 on main\nline 3\n", 1, true), "theirs's C undone from its pane")
select("a.txt @ ours")
t.keys "b"
t.ok(file():find("line 1\n<<<<<<< HEAD\nline 2 on main\n", 1, true), "ours's C undone: the conflict back")
t.keys "B"
t.ok(file():find("line 1\nline 2 on main\nline 3\n", 1, true), "redone from ours's pane")
t.keys "C"
t.ok(file():find("line 1\nline 2 on main\nline 3\n", 1, true), "ours alone, once")

select("a.txt")
t.lua [[ local b = ned.buffer.current(); ned.window.current():set_selections { b:pos { line = 3 } } ]]
t.keys "t"
t.type "TYPED "
t.keys "ESC"
t.ok(file():find("line 2 on main\nTYPED line 3\n", 1, true), "typed:\n" .. file())
select("a.txt @ theirs")
t.keys "C"
wait_for(function() return file():find("line 2 on main\nline 2 on topic\nTYPED line 3\n", 1, true) ~= nil end,
  "theirs after ours, the typing kept")
t.keys "b"
t.ok(file():find("line 1\nline 2 on main\nTYPED line 3\n", 1, true), "undone, the typing kept:\n" .. file())

-- The save hook trims this line before Git stages the file.
t.lua [[ned.buffer.get("a.txt"):insert(6, "  ")]]
t.ok(file():find("line 1  \n", 1, true), "trailing blanks before the save")

t.keys ","
select("a.txt @ theirs")
t.eq(line_in("a.txt @ theirs"), 6, "theirs's pane on the second conflict")
t.keys "C"
wait_for(function() return t.screen():find("save and stage it? (y or n)", 1, true) ~= nil end, "the offer to stage")
t.eq(t.lua [[ return ned.window.current().buffer.name ]], "a.txt", "asked in the file's window")
t.keys "y"
wait_for(function() return unmerged() == "" end, "no file left unmerged")
wait_for(function() return names() == "a.txt" end, "the view closed, the windows as before it")
t.eq(file(), "line 1\nline 2 on main\nTYPED line 3\nline 4\nline 5\nline 6 on topic\nline 7\nline 8\n",
  "the result")
t.expect_messages("Staged a.txt")
