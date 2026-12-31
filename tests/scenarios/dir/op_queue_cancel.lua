-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Declining all overwrites still copies new files. Cancelling stops the queue.

local t = ned.test
t.area_keys()

local function on_screen(s)
  return t.screen():gsub("\n", ""):find(s, 1, true) ~= nil
end

local first = t.file("from/a", "new a\n")
local from = first:match("^(.*)/a$")
t.file("from/b", "new b\n")
t.file("from/c", "new c\n")
local to = t.file("to/a", "old a\n"):match("^(.*)/a$")
t.file("to/b", "old b\n")

local function read(path)
  local r = t.proc.run("cat", path)
  return r.code == 0 and r.stdout or nil
end

t.lua(([[ ned.dir.open(%q) ]]):format(from))
t.settle()
t.keys "t"
t.keys "C"
t.type "../to/"
t.keys "RET"
t.ok(on_screen("Overwrite 'a'? (y, n, !, q)"), "the question: " .. t.screen())
t.keys "n !"
t.settle()
t.eq(read(to .. "/a"), "old a\n", "n skipped a")
t.eq(read(to .. "/b"), "new b\n", "! replaced b")
t.eq(read(to .. "/c"), "new c\n", "c was free")
t.expect_echo("Copied 2 files, 1 skipped")

t.proc.run("sh", "-c", "printf 'old a\\n' > '" .. to .. "/a'; printf 'old b\\n' > '" .. to .. "/b'; rm '" .. to .. "/c'")
t.keys "C"
t.type "../to/"
t.keys "RET"
t.ok(on_screen("Overwrite 'a'?"), "asked again")
t.keys "q"
t.settle()
t.ok(not on_screen("Overwrite 'b'?"), "b, also in the way, is not asked about")
t.eq(read(to .. "/a"), "old a\n", "q replaced a")
t.eq(read(to .. "/b"), "old b\n", "nor b")
t.eq(read(to .. "/c"), "new c\n", "and the free c was still copied")
t.expect_echo("Copied 1 file, 2 skipped")

t.keys "C"
t.type "../to/"
t.keys "RET"
t.keys "."
t.settle()
t.eq(read(to .. "/a"), "new a\n", "the last answer accepted this overwrite")
t.eq(read(to .. "/b"), "old b\n", "later overwrites were skipped")
t.proc.run("sh", "-c", "printf 'old a\\n' > '" .. to .. "/a'")

t.proc.run("rm", to .. "/c")
t.keys "C"
t.type "../to/"
t.keys "RET"
t.ok(on_screen("Overwrite 'a'?"), "asked before C-g")
t.keys "C-g"
t.settle()
t.eq(read(to .. "/a"), "old a\n", "C-g replaced nothing")
t.eq(read(to .. "/c"), nil, "and copied nothing after it")
t.expect_echo("Copied 0 files, stopped")

t.keys "C"
t.type "../to/"
t.keys "RET"
t.ok(on_screen("Overwrite"), "asked once more")
t.lua [[ ned.spawn(function() ned.command.run("dir.ops_cancel") end) ]]
t.settle()
t.eq(read(to .. "/a"), "old a\n", "the cancelled copy replaced nothing")
t.eq(read(to .. "/c"), nil, "and copied nothing")
t.lua [[ ned.spawn(function() ned.command.run("dir.ops_log") end) ]]
t.settle()
local log = t.buffer("Directory operations")
t.ok(log:find("Copied 0 files, stopped", 1, true), "the log says it stopped: " .. log)
