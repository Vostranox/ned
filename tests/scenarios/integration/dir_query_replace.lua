-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Dired query replacement follows marked directories and keeps the case rule chosen at the start.
-- ext: proc

local t = ned.test
t.area_keys()

local a = t.file("qr/a.txt", "foo one\nbar\nfoo two\n")
local dir = a:match("^(.*)/a%.txt$")
t.file("qr/sub/b.txt", "foo b\nfoo bb\n")
t.file("qr/sub/d.txt", "fooo d\n")
t.file("qr/c.txt", "nothing\n")
local listing = t.lua(([[ return ned.dir.open(%q).name ]]):format(dir))
t.settle()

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

goto_name "a.txt"
t.keys "m"
goto_name "sub"
t.keys "m"
goto_name "c.txt"
t.keys "m"
t.keys "Q"
t.ok(t.screen():find("Query replace regexp in files", 1, true), t.screen())
t.type "fo+"
t.keys "RET"
t.ok(t.screen():find("Query replace regexp in files fo+ with", 1, true), t.screen())
t.type "X"
t.keys "RET"
wait_for(function()
  return t.screen():find("Query replacing regexp", 1, true) ~= nil
end, "the first question")
t.eq(shown(), "a.txt", "the first file with a match shows in the dir window")
t.keys "y"
t.keys "n"
wait_for(function()
  return shown() == "b.txt"
end, "the next file")
t.lua [[ ned.tab.new { name = "reference" } ]]
t.keys "?"
t.ok(t.screen():find("skip", 1, true), t.screen())
t.keys "n"
t.ok(t.screen():find("Query replacing regexp", 1, true), t.screen())
t.keys "!"
wait_for(function()
  return t.buffer("d.txt") ~= nil and t.buffer("d.txt"):find("X d", 1, true) ~= nil
end, "! going on through the files left")
t.eq(t.buffer("a.txt"), "X one\nbar\nfoo two\n")
t.eq(t.buffer("b.txt"), "foo b\nX bb\n")
t.eq(t.buffer("d.txt"), "X d\n")
t.ok(t.buffer("c.txt") == nil, "a file without a match is not visited")
t.eq(t.echo(), "Replaced 3 occurrences")
t.eq(t.lua "return ned.tab.current().index", 1, "the batch returned to its window")
t.lua "ned.tab.close_others()"

local hit = t.file("case/upper.txt", "FOO\n")
t.lua("ned.opt.search.case_fold = false")
listing = t.lua(([[return ned.dir.open(%q).name]]):format(hit:match("^(.*)/upper%.txt$")))
t.settle()
goto_name "upper.txt"
t.keys "Q"
t.type "foo"
t.keys "RET"
t.type "bar"
t.keys "RET"
t.settle()
t.expect_messages("No matches for: foo")
t.ok(t.buffer("upper.txt") == nil)

t.file("case/mixed.txt", "FOO\nfoo\n")
t.keys "g"
t.settle()
goto_name "mixed.txt"
t.keys "Q"
t.type "foo"
t.keys "RET"
t.type "bar"
t.lua("ned.opt.search.case_fold = true")
t.keys "RET"
t.settle()
t.eq(shown(), listing)
t.ok(t.buffer("mixed.txt") == nil, "the stale query did not visit the file")
t.lua("ned.opt.search.case_fold = false")

local base = t.file("from-tree/start.txt", "start\n")
t.file("from-tree/edit.txt", "target foo\n")
t.lua [[ ned.opt.project.root_markers = {} ]]
t.open(base)
t.lua [[ned.spawn(function() ned.command.run("dir.side") end)]]
t.settle()
listing = t.lua "return ned.window.side('left').buffer.name"
goto_name "edit.txt"
local head = t.lua "return ned.window.side('left'):selections()[1].head"
t.keys "Q"
t.type "foo"
t.keys "RET"
t.type "bar"
t.keys "RET"
wait_for(function()
  return t.screen():find("Query replacing regexp", 1, true) ~= nil
end, "the question in the main window")
t.eq(t.lua [[return ned.window.side("left"):selections()[1].head]], head)
t.eq(t.lua [[
  for _, w in ipairs(ned.window.list()) do
    if w.buffer.name == "edit.txt" then return w:selections()[1].head end
  end
]], #"target foo")
t.keys "!"
t.settle()
t.eq(t.buffer("edit.txt"), "target bar\n")
