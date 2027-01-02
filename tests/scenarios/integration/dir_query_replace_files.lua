-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Cross-file replacement uses unsaved text, visits each file once and supports undo across files.
-- ext: proc

local t = ned.test
t.area_keys()
t.config [[ ned.opt.regex.syntax = "python" ]]

local listing
local function list(files)
  local dir
  for name, text in pairs(files) do
    dir = dir or t.file(name, text):sub(1, -#name:match("/(.*)$") - 2)
    t.file(name, text)
  end
  listing = t.lua(([[ return ned.dir.open(%q).name ]]):format(dir))
  t.settle()
  return dir
end

local function goto_name(name)
  local s = t.buffer(listing)
  local at = s:find(" " .. name .. "\n", 1, true)
  assert(at, "no line of " .. name .. "\n" .. s)
  t.lua(("ned.view.current():set_selections({ %d })"):format(at))
end

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what .. "\n" .. t.screen())
end

local function shown()
  return t.lua "return ned.window.current().buffer.name"
end

local function asking(file)
  wait_for(function()
    return shown() == file and t.screen():find("Query replacing regexp", 1, true) ~= nil
  end, "the question in " .. file)
end

local function replace(names, from, to)
  for _, name in ipairs(names) do
    goto_name(name)
    t.keys "m"
  end
  t.keys "Q"
  t.type(from)
  t.keys "RET"
  t.type(to)
  t.keys "RET"
end

list { ["undo/ua.txt"] = "x\n", ["undo/ub.txt"] = "x x\n", ["undo/uc.txt"] = "x\n" }
replace({ "ua.txt", "ub.txt", "uc.txt" }, "x", "y")
asking "ua.txt"
t.keys "y"
asking "ub.txt"
t.keys "U"
wait_for(function() return shown() == "ua.txt" end, "the first file again")
t.expect_text("ua.txt", "x\n")
t.ok(t.screen():find("Undid 1 replacement", 1, true), t.screen())
t.keys "y"
asking "ub.txt"
t.keys "y n"
asking "uc.txt"
t.keys "U"
wait_for(function() return shown() == "ua.txt" end, "the first file once more")
t.ok(t.screen():find("Undid 2 replacements", 1, true), t.screen())
t.expect_text("ua.txt", "x\n")
t.expect_text("ub.txt", "x x\n")
t.keys "y"
asking "ub.txt"
t.keys "n n"
asking "uc.txt"
t.keys "u"
wait_for(function() return shown() == "ua.txt" end, "the last replacement's file")
t.expect_text("ua.txt", "x\n")
t.keys "!"
wait_for(function() return (t.echo() or ""):find("^Replaced") end, "the end")
t.expect_echo "Replaced 4 occurrences"
for name, want in pairs { ["ua.txt"] = "y\n", ["ub.txt"] = "y y\n", ["uc.txt"] = "y\n" } do
  t.expect_text(name, want)
end

list { ["kept/ka.txt"] = "x\n", ["kept/kb.txt"] = "x\n" }
replace({ "ka.txt", "kb.txt" }, "x", "yy")
asking "ka.txt"
t.keys "y"
asking "kb.txt"
t.lua [[ned.buffer.get("ka.txt"):insert(1, "-")]]
t.keys "U"
t.settle()
t.expect_messages "A replacement was edited since; it is not undone"
t.eq(shown(), "kb.txt")
t.expect_text("ka.txt", "y-y\n")
t.keys "y"
t.settle()
t.expect_text("kb.txt", "yy\n")
t.expect_echo "Replaced 2 occurrences"

for undo, name in pairs { u = "one", U = "all" } do
  local first, second = name .. "a.txt", name .. "b.txt"
  list { [name .. "/" .. first] = "x\nend\n", [name .. "/" .. second] = "x\n" }
  replace({ first, second }, "x", "")
  asking(first)
  t.keys "y"
  asking(second)
  t.lua(([[ned.buffer.get(%q):insert(0, "x")]]):format(first))
  t.keys(undo)
  t.settle()
  t.expect_text(first, "x\nend\n")
  t.eq(shown(), second)
  t.ok(t.screen():find("A replacement was edited since; it is not undone", 1, true), t.screen())
  t.keys "q"
  t.settle()
  first, second = name .. "c.txt", name .. "d.txt"
  local elsewhere = name .. "-elsewhere/"
  list { [elsewhere .. first] = "x\nend\n", [elsewhere .. second] = "x\n" }
  replace({ first, second }, "x", "")
  asking(first)
  t.keys "y"
  asking(second)
  t.lua(([[local b = ned.buffer.get(%q); b:insert(b:len(), "more")]]):format(first))
  t.keys(undo)
  wait_for(function() return shown() == first end, "the first file")
  t.expect_text(first, "x\nend\nmore")
  t.keys "q"
  t.settle()
end

list { ["edited/ea.txt"] = "x x\n", ["edited/eb.txt"] = "x\n" }
replace({ "ea.txt", "eb.txt" }, "x", "old")
asking "ea.txt"
t.keys "e DEL DEL DEL"
t.type "new"
t.keys "RET"
asking "ea.txt"
t.keys "!"
wait_for(function() return t.buffer("eb.txt") ~= nil and t.buffer("eb.txt") ~= "x\n" end, "the second file")
t.expect_text("ea.txt", "new old\n")
t.expect_text("eb.txt", "old\n")

local twice = list { ["twice/ta.txt"] = "x\n", ["twice/tb.txt"] = "x\n" }
replace({ "ta.txt", "tb.txt" }, "x", "xx")
asking "ta.txt"
local alias = twice .. "/tb.txt"
assert(os.remove(alias))
t.symlink("ta.txt", alias)
t.keys "!"
wait_for(function() return (t.echo() or ""):find("^Replaced") end, "the end")
t.expect_echo "Replaced 1 occurrence"
t.expect_text("ta.txt", "xx\n")

list { ["dos/dos.txt"] = "foo\r\n" }
replace({ "dos.txt" }, "(foo$)|(foo)", [[\g<1>!]])
asking "dos.txt"
t.keys "y"
t.settle()
t.expect_text("dos.txt", "foo!\r\n")

local dir = list {
  ["unsaved/one.txt"] = "plain\n",
  ["unsaved/two.txt"] = "hit\n",
  ["unsaved/sub/three.txt"] = "plain\n",
  ["unsaved/sub/four.txt"] = "plain\n",
  ["unsaved/sub/skipped.txt"] = "plain\n",
  ["unsaved/sub/.ignore"] = "skipped.txt\n",
  ["unsaved/other/five.txt"] = "plain\n",
}
for name, text in pairs {
  ["one.txt"] = "hit\n", ["two.txt"] = "plain\n", ["sub/three.txt"] = "a hit\n",
  ["sub/skipped.txt"] = "hit\n", ["other/five.txt"] = "hit\n",
} do
  t.open(dir .. "/" .. name)
  t.lua(([[local b = ned.buffer.current(); b:delete(0, b:len()); b:insert(0, %q)]]):format(text))
end
listing = t.lua(([[ return ned.dir.open(%q).name ]]):format(dir))
t.settle()
replace({ "one.txt", "two.txt", "sub" }, "hit", "new")
asking "one.txt"
t.keys "!"
wait_for(function() return (t.echo() or ""):find("^Replaced") end, "the end")
t.expect_echo "Replaced 2 occurrences"
t.expect_text("one.txt", "new\n")
t.expect_text("two.txt", "plain\n")
t.expect_text("three.txt", "a new\n")
t.expect_text("skipped.txt", "hit\n")
t.expect_text("five.txt", "hit\n")
t.ok(t.buffer("four.txt") == nil)

-- A single answer must not edit a new file at a searched name or a later
-- unsaved draft. Other members of the batch still receive the change.
local race = list {
  ["race/ra.txt"] = "x\n", ["race/rb.txt"] = "x\n",
  ["race/rc.txt"] = "x\n", ["race/rd.txt"] = "x\n",
  ["race/re.txt"] = "x\n", ["race/rf.txt"] = "x original\n",
}
t.open(race .. "/rf.txt")
t.lua [[ned.buffer.current():insert(1, " unsaved")]]
t.open(race .. "/re.txt")
t.lua [[ned.buffer.current():insert(1, " unsaved")]]
-- Undo needs a window showing the draft while the query is in another file.
t.lua [[ned.window.current():split("below", 5)]]
t.open(race .. "/rc.txt")
listing = t.lua(([[ return ned.dir.open(%q).name ]]):format(race))
t.settle()
replace({ "ra.txt", "rb.txt", "rc.txt", "rd.txt", "re.txt", "rf.txt" }, "x", "y")
asking "ra.txt"
assert(os.rename(race .. "/rb.txt", race .. "/saved"))
t.file("race/rb.txt", "x new file\n")
t.lua [[ned.buffer.get("rc.txt"):insert(1, " draft")]]
-- Undo makes this buffer clean, but it is no longer the draft the search found.
t.lua [[ned.buffer.get("re.txt"):undo()]]
t.ok(not t.lua [[return ned.buffer.get("re.txt").modified]])
-- Reopening a closed draft gives a clean buffer with a different identity.
t.lua [[ned.spawn(function() ned.buffer.get("rf.txt"):kill() end)]]
wait_for(function() return t.buffer("rf.txt") == nil end, "closing the draft")
t.keys "!"
wait_for(function() return (t.echo() or ""):find("^Replaced") end, "the partial replacement")
t.expect_echo "Replaced 2 occurrences, 4 skipped"
t.expect_messages "rb.txt: file changed since the search"
t.expect_messages "rc.txt: buffer changed since the search"
t.expect_messages "re.txt: buffer changed since the search"
t.expect_messages "rf.txt: buffer changed since the search"
t.expect_text("ra.txt", "y\n")
t.ok(t.buffer("rb.txt") == nil or t.buffer("rb.txt") == "x new file\n")
t.expect_text("rc.txt", "x draft\n")
t.expect_text("rd.txt", "y\n")
t.expect_text("re.txt", "x\n")
t.ok(t.buffer("rf.txt") == nil or t.buffer("rf.txt") == "x original\n")

-- The marked entry itself can be swapped while typing the two patterns.
local marked = list { ["marked/old.txt"] = "x\n" }
goto_name "old.txt"
t.keys "m Q"
t.type "x"
t.keys "RET"
assert(os.rename(marked .. "/old.txt", marked .. "/saved"))
t.file("marked/old.txt", "x new file\n")
t.type "y"
t.keys "RET"
t.settle()
t.expect_messages "this is no longer the entry you confirmed"
t.ok(t.buffer("old.txt") == nil)
