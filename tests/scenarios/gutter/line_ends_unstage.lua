-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- Reverting and unstaging preserve stored line endings after Git's conversion rules change.

local t = ned.test
t.scheme "ned-adv360"
local h = dofile(t.root() .. "/tests/scenarios/gutter/support/line_ends.lua")
local every_staged = h.every:gsub("%d+", "%0s")

local crlf = h.numbered("\r\n")
local dir, path = h.repository("renormalized", crlf)
h.write(dir .. "/.gitattributes", "*.txt text eol=crlf\n")
h.edit(path, h.numbered("\n"))
h.git(dir, "add", "--renormalize", "f.txt")
t.open(path)
h.expect_bars(dir, every_staged, "the renormalization is staged")
h.unstage(20)
t.eq(h.index(dir), h.git(dir, "rev-parse", "HEAD:f.txt"), "the index holds HEAD's blob")
t.eq(h.git(dir, "diff", "--cached"), "", "nothing is staged")
h.expect_bars(dir, h.every, "the lines are unstaged")

h.go(20)
t.keys "C-x v R"
h.asks "Revert current hunk in f.txt?"
t.keys "y"
h.says "Hunk reverted"
t.ok(t.git.wait(20000), "the revert settles")
h.same(h.read(path), crlf, "the file holds HEAD's stored lines")
h.fresh(path)
h.expect_bars(dir, h.every, "the file stays changed until it is renormalized")
t.eq(h.git(dir, "status", "--porcelain", "--", "f.txt"), " M f.txt\n", "as git status shows it")

local bom = "\239\187\191"
local stored = bom .. h.numbered("\n", { [3] = "three\r\n", [35] = "odd\r\n" })
local dir2, path2 = h.repository("partial", stored)
h.write(dir2 .. "/.gitattributes", "*.txt text\n")
h.write(path2, bom .. h.numbered("\n", { [3] = "THREE", [30] = "thirty", [35] = "odd\r\n" }))
local oid = h.git(dir2, "hash-object", "-w", "--no-filters", "f.txt"):gsub("\n", "")
h.git(dir2, "update-index", "--cacheinfo", "100755," .. oid .. ",f.txt")
h.edit(path2, bom .. h.numbered("\r\n", { [3] = "THREE", [30] = "thirty", [35] = "odd\r\r\n" }))
t.open(path2)
h.expect_bars(dir2, "3s 30s", "both hunks are staged")
h.unstage(3)
h.same(h.git(dir2, "cat-file", "-p", ":f.txt"),
  bom .. h.numbered("\n", { [3] = "three\r\n", [30] = "thirty", [35] = "odd\r\n" }), "line 3 is HEAD's, stored bytes")
t.eq(h.git(dir2, "ls-files", "--stage", "--", "f.txt"):sub(1, 6), "100755", "the index keeps its mode")
h.unstage(30)
t.eq(h.index(dir2), h.git(dir2, "rev-parse", "HEAD:f.txt"), "nothing staged is HEAD's blob")

local dir3, path3 = h.repository("mark", h.numbered("\n"))
h.edit(path3, bom .. h.numbered("\n", { [3] = "three" }))
h.git(dir3, "add", "f.txt")
t.open(path3)
h.expect_bars(dir3, "3s", "line 3 is staged", true)
h.unstage(3)
h.same(h.git(dir3, "cat-file", "-p", ":f.txt"), bom .. h.numbered("\n"), "the index keeps the mark")

local dir4, path4 = h.repository("staged-crlf", h.numbered("\n"))
h.write(dir4 .. "/.gitattributes", "*.txt -text\n")
h.write(path4, crlf)
h.git(dir4, "add", "f.txt")
h.write(dir4 .. "/.gitattributes", "*.txt text eol=crlf\n")
h.edit(path4, h.numbered("\r\n", { [3] = "three", [30] = "thirty" }))
t.open(path4)
h.expect_bars(dir4, "3 30", "two edits")
local function stage(line)
  h.go(line)
  t.keys "C-x v S"
  h.says "Hunk staged"
  t.ok(t.git.wait(20000), "the stage settles")
end
local function expect_index(edits, what)
  h.same(h.git(dir4, "cat-file", "-p", ":f.txt"), h.numbered("\r\n", edits), what)
end
stage(3)
expect_index({ [3] = "three\n" }, "line 3 alone is staged")
h.expect_bars(dir4, "3s 30", "line 3 is staged")
h.unstage(3)
expect_index({ [3] = "line 3\n" }, "line 3 alone is unstaged")
h.expect_bars(dir4, "3 30", "line 3 is unstaged")
stage(3)
h.expect_bars(dir4, "3s 30", "line 3 is staged again")
h.revert(30, path4)
h.same(h.read(path4), h.numbered("\r\n", { [3] = "three" }), "line 30 alone is reverted")
h.expect_bars(dir4, "3s", "the other edit stays")

local function start_over(staged, file, bars, what, unsaved)
  h.write(dir4 .. "/.gitattributes", "*.txt -text\n")
  h.write(path4, staged)
  h.git(dir4, "add", "f.txt")
  h.write(dir4 .. "/.gitattributes", "*.txt text eol=crlf\n")
  h.edit(path4, file)
  h.expect_bars(dir4, bars, what, unsaved)
  t.ok(t.git.wait(20000), "git is idle")
end

local moved = "new\r\n" .. crlf:gsub("line 40\r\n$", "")
local two = { [3] = "three", [39] = "thirty-nine" }
start_over(moved, h.numbered("\r\n", two), "3 39", "two edits over a moved index")
stage(3)
h.same(h.git(dir4, "cat-file", "-p", ":f.txt"), (moved:gsub("line 3\r\n", "three\n")), "line 3 of HEAD is staged")
start_over(moved, h.numbered("\r\n", two), "3 39", "two edits again")
h.revert(3, path4)
h.same(h.read(path4), h.numbered("\r\n", { [39] = "thirty-nine" }), "line 3 is back, once")

local index = h.index(dir4)
for _, keys in ipairs({ "C-x v S", "C-x v n", "C-x v u" }) do
  h.go(39)
  t.keys(keys)
  h.says "The index also differs around this hunk; use git.status for the whole change"
  t.ok(t.git.wait(20000), "git is idle")
  t.keys "C-g"
  t.settle()
end
t.eq(h.index(dir4), index, "nothing is staged")
h.same(h.read(path4), h.numbered("\r\n", { [39] = "thirty-nine" }), "nothing is reverted")

local short = h.numbered("\r\n", { [3] = "three" }):gsub("line 40\r\n$", "")
start_over(crlf, short, "3", "an edit and a deletion at the end", true)
h.revert(3, path4)
h.same(h.read(path4), (crlf:gsub("line 40\r\n$", "")), "line 3 alone is reverted")

start_over(h.numbered("\r\n", { [20] = "twenty" }), h.numbered("\r\n", { [3] = "three" }), "3", "one edit")
stage(3)
expect_index({ [3] = "three\n", [20] = "twenty" }, "line 20 stays staged")

local function run(command)
  t.lua(("ned.spawn(function() ned.command.run(%q) end)"):format(command))
end
local deleted = crlf:gsub("line 3\r\n", "")
start_over(deleted, (deleted:gsub("line 20", "twenty")), "3s 19", "a staged deletion and an edit", true)
h.go(3)
t.keys "C-x v S"
h.says "The hunk at point is staged already"
t.keys "C-g"
t.settle()
run "git.hunk_toggle_staged"
h.says "Hunk unstaged"
h.expect_bars(dir4, "3 19", "the deletion is unstaged", true)
h.same(h.git(dir4, "cat-file", "-p", ":f.txt"), h.numbered("\r\n", { [3] = "line 3\n" }), "HEAD's line is back")
run "git.hunk_toggle_staged"
h.says "Hunk staged"
h.expect_bars(dir4, "3s 19", "and staged again", true)
h.same(h.git(dir4, "cat-file", "-p", ":f.txt"), deleted, "the line is out of the index")
t.resize(160, 48)
run "git.hunk_compare"
local function shown()
  return t.lua [[
    local names = {}
    for _, w in ipairs(ned.window.list()) do names[#names + 1] = w.buffer.name end
    return table.concat(names, "|")
  ]]
end
h.wait_until(function() return shown() == "f.txt @ HEAD|f.txt @ index" end)
t.eq(shown(), "f.txt @ HEAD|f.txt @ index", "a hunk staged whole")
