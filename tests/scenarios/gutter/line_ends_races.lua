-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- Gutter actions recheck the hunk when the buffer, encoding, index or HEAD changes mid-command.

local t = ned.test
t.scheme "ned-adv360"
local h = dofile(t.root() .. "/tests/scenarios/gutter/support/line_ends.lua")

local wrapper = t.file("race/git", [[
for step in check-attr hash-object apply; do
  case " $* " in *" $step "*)
    if [ -e "$0.hold-$step" ]; then
      touch "$0.held-$step"
      while [ -e "$0.hold-$step" ]; do sleep .05; done
    fi
    if [ -e "$0.before-$step" ]; then
      mv "$0.before-$step" "$0.run-$step"
      sh "$0.run-$step" >/dev/null 2>&1 || exit $?
    fi ;;
  esac
done
]])
t.lua(("ned.opt.git.program = %q"):format(t.proc.script(wrapper, "before_git")))

local function exists(name)
  local file = io.open(wrapper .. "." .. name)
  if file then file:close() end
  return file ~= nil
end

local function hold(step)
  os.remove(wrapper .. ".held-" .. step)
  h.write(wrapper .. ".hold-" .. step, "")
end

local function held(step)
  h.wait_until(function() return exists("held-" .. step) end)
  t.ok(exists("held-" .. step), "git waits before " .. step .. "\n" .. (t.buffer("Messages") or ""))
end

local function release(step)
  os.remove(wrapper .. ".hold-" .. step)
end

local function before(step, script)
  h.write(wrapper .. ".before-" .. step, script .. "\n")
end

local function run(command, argument)
  t.lua(("ned.spawn(function() ned.command.run(%q, { %q }) end)"):format(command, argument))
  t.settle()
end

local function quiet()
  t.ok(t.git.wait(20000), "git is idle")
end

local function partly_staged(name, line10, config)
  local dir, path = h.repository(name, h.numbered("\n", { [10] = line10 }))
  if config then h.git(dir, "config", config, "true") end
  h.write(path, h.numbered("\n", { [3] = "three", [10] = line10 }))
  h.git(dir, "add", "f.txt")
  h.edit(path, h.numbered("\n", { [3] = "three", [10] = line10, [30] = "thirty" }))
  return dir, path
end

for _, config in ipairs({ "core.autocrlf", "core.unset" }) do
  hold "check-attr"
  local dir, path = partly_staged("endings/" .. config, "line 10", config)
  t.open(path)
  held "check-attr"
  run("file.set_line_endings", "CRLF")
  t.keys "C-x C-s"
  h.wait_until(function() return h.read(path):find("line 2\r\n", 1, true) end)
  h.fresh(path)
  release "check-attr"
  h.expect_bars(dir, config == "core.autocrlf" and "3s 30" or h.every, config .. ": CRLFs before the first reading")
end

-- Reverting the last lone LF changes the decoder on save. Touch the saved file
-- while Git is reading the new base, then fail just that read.
do
  local dir, path = h.repository("endings/touched", h.numbered("\r\n"))
  h.edit(path, h.numbered("\r\n", { [3] = "three", [20] = "twenty\n" }))
  t.open(path)
  h.expect_bars(dir, "3 20", "two changes before reverting")
  h.go(20)
  t.keys "C-x v n"
  h.asks "Revert current hunk in f.txt?"
  hold "check-attr"
  before("check-attr", "exit 1")
  t.keys "y"
  held "check-attr"
  h.same(h.read(path), h.numbered("\r\n", { [3] = "three" }), "the reverted file")
  t.eq(h.bars(), "", "waiting for the new base")
  h.fresh(path)
  t.settle()
  release "check-attr"
  h.expect_bars(dir, "3", "the remaining mark returns without another edit")
  t.ok((t.buffer("Messages") or ""):find("The git gutter cannot read f.txt", 1, true), "the first read failed")
end

hold "check-attr"
local dir, path = partly_staged("encoding", "caf\195\169")
t.open(path)
held "check-attr"
run("file.reopen_with_encoding", "windows-1252")
t.eq(t.lua "return ned.buffer.current():line(10)", "caf\195\131\194\169", "read as Windows 1252")
release "check-attr"
h.expect_bars(dir, "3s 30", "an encoding changed during the first reading")
quiet()
hold "check-attr"
h.git(dir, "config", "ned.test", "1")
held "check-attr"
run("file.reopen_with_encoding", "UTF-8")
t.eq(t.lua "return ned.buffer.current():line(10)", "caf\195\169", "read as UTF-8 again")
release "check-attr"
h.expect_bars(dir, "3s 30", "an encoding changed during a later reading")

local dir2, path2 = h.repository("two-stages", h.numbered("\n"))
h.edit(path2, h.numbered("\n", { [3] = "three", [30] = "thirty" }))
t.open(path2)
h.expect_bars(dir2, "3 30", "two hunks")
quiet()
hold "hash-object"
h.go(3)
t.keys "C-x v S"
held "hash-object"
h.go(30)
t.keys "C-x v S"
h.go(12)
release "hash-object"
h.expect_bars(dir2, "3s 30s", "both hunks are staged")
t.eq(h.git(dir2, "diff", "--", "f.txt"), "", "nothing is left unstaged")

h.unstage(3)
h.unstage(30)
h.expect_bars(dir2, "3 30", "unstaged")
t.keys "C-x 2"
t.settle()
t.lua [[
  local lines = { 3, 30 }
  for i, view in ipairs(ned.window.list()) do
    view:set_selections({ view.buffer:pos({ line = lines[i] }) })
    ned.spawn(function() ned.command.run("git.hunk_stage", {}, { view = view }) end)
  end
]]
h.expect_bars(dir2, "3s 30s", "both hunks of one turn are staged")
t.keys "C-x 1"
t.settle()

h.unstage(30)
quiet()
local head = h.git(dir2, "rev-parse", "HEAD:f.txt"):gsub("\n", "")
local line_3 = h.index(dir2):gsub("\n", "")
for _, step in ipairs({ "hash-object", "apply" }) do
  before(step, "git update-index --cacheinfo 100644," .. head .. ",f.txt")
  h.go(30)
  t.keys "C-x v S"
  h.says "The index changed meanwhile; try again"
  quiet()
  t.eq(h.index(dir2), head .. "\n", "the index holds what the other program put there before " .. step)
  h.expect_bars(dir2, "3 30", "and the bars say so")
  if step == "hash-object" then
    h.git(dir2, "update-index", "--cacheinfo", "100644," .. line_3 .. ",f.txt")
    h.expect_bars(dir2, "3s 30", "line 3 is staged again")
    quiet()
    t.keys "C-g"
    t.settle()
  end
end
h.stage(dir2, 30, "tried again")

h.expect_bars(dir2, "3 30s", "line 30 is staged")
quiet()
before("check-attr", "git commit -q -m Outside")
h.go(30)
t.keys "C-x v u"
h.says "HEAD changed meanwhile; try again"
quiet()
t.eq(h.git(dir2, "log", "-1", "--format=%s"), "Outside\n", "the commit was made")
t.eq(h.git(dir2, "diff", "--cached"), "", "the index is as the commit left it")
h.expect_bars(dir2, "3", "the bars follow the new HEAD")

h.stage(dir2, 3, "line 3")
h.expect_bars(dir2, "3s", "line 3 is staged")
quiet()
local bytes = h.read(path2)
h.go(3)
t.keys "C-x v n"
h.asks "Discard staged hunk in f.txt?"
h.git(dir2, "commit", "-q", "-m", "Meanwhile")
t.keys "y"
h.says "HEAD changed meanwhile; try again"
quiet()
t.eq(h.git(dir2, "status", "--porcelain", "--", "f.txt"), "", "the file and the index are as committed")
h.same(h.read(path2), bytes, "the file")
h.same(t.lua "return ned.buffer.current():text()", bytes, "the buffer")
h.expect_bars(dir2, "", "nothing differs from the new HEAD")

h.edit(path2, h.numbered("\n", { [3] = "three", [20] = "twenty", [30] = "thirty" }))
h.expect_bars(dir2, "20", "line 20 is edited")
quiet()
bytes = h.read(path2)
h.go(20)
t.keys "C-x v n"
h.asks "Revert current hunk in f.txt?"
h.git(dir2, "commit", "-q", "-a", "-m", "All of it")
t.keys "y"
h.says "The index changed meanwhile; try again"
quiet()
h.same(h.read(path2), bytes, "the committed file")
t.eq(h.git(dir2, "status", "--porcelain", "--", "f.txt"), "", "nothing is staged or changed")
h.expect_bars(dir2, "", "the bars follow the commit")

h.edit(path2, h.numbered("\n", { [3] = "three", [20] = "twenty", [25] = "twenty-five", [30] = "thirty" }))
h.expect_bars(dir2, "25", "line 25 is edited")
h.stage(dir2, 25, "line 25")
h.expect_bars(dir2, "25s", "line 25 is staged")
quiet()
local lock = dir2 .. "/.git/index.lock"
local entry = h.index(dir2)
local function commit_behind_the_lock()
  local tree = h.git(dir2, "write-tree"):gsub("\n", "")
  local commit = h.git(dir2, "commit-tree", "-p", "HEAD", "-m", "Behind the lock", tree):gsub("\n", "")
  hold "apply"
  return function(meanwhile)
    held "apply"
    if meanwhile then meanwhile() end
    h.write(lock, "")
    h.git(dir2, "update-ref", "HEAD", commit)
    release "apply"
    h.says "HEAD changed meanwhile; try again"
    os.remove(lock)
    quiet()
    t.eq(h.index(dir2), entry, "the index is as committed")
    h.expect_bars(dir2, "", "nothing differs from the new HEAD")
  end
end
local before_commit = h.git(dir2, "rev-parse", "HEAD"):gsub("\n", "")
local finish = commit_behind_the_lock()
h.go(25)
t.keys "C-x v u"
finish()

h.git(dir2, "update-ref", "HEAD", before_commit)
h.expect_bars(dir2, "25s", "line 25 is staged again")
quiet()
bytes = h.read(path2)
local function show(name)
  t.lua(("ned.window.current():set_buffer(ned.buffer.get(%q))"):format(name))
  t.settle()
end
local name = t.lua "return ned.buffer.current().name"
local function text_of_file()
  return t.lua(("return ned.buffer.get(%q):text()"):format(name))
end
finish = commit_behind_the_lock()
h.go(25)
t.keys "C-x v n"
h.asks "Discard staged hunk in f.txt?"
t.keys "y"
held "apply"
show "scratch"
h.same(text_of_file(), bytes, "the buffer before git has written")
finish(function() show(name) end)
h.same(h.read(path2), bytes, "the file")
h.same(text_of_file(), bytes, "the buffer")
t.eq(t.lua "return ned.buffer.current().modified", false, "the buffer has nothing to save")

h.git(dir2, "update-ref", "HEAD", before_commit)
h.expect_bars(dir2, "25s", "line 25 is staged once more")
quiet()
hold "apply"
h.go(25)
t.keys "C-x v n"
h.asks "Discard staged hunk in f.txt?"
t.keys "y"
held "apply"
t.lua [[ ned.buffer.current():insert({ line = 5 }, "typed\n") ]]
release "apply"
h.says "The hunk is unstaged, but still in the buffer: The buffer changed meanwhile; revert again"
quiet()
t.eq(h.git(dir2, "diff", "--cached"), "", "the hunk is unstaged")
t.eq(t.lua "return ned.buffer.current():line(26)", "twenty-five", "its line is still in the buffer")
h.same(h.read(path2), bytes, "nothing is saved")

local dir3, path3 = h.repository("save", h.numbered("\n"))
h.edit(path3, h.numbered("\n", { [30] = "thirty" }))
t.open(path3)
t.lua [[ ned.buffer.current():insert({ line = 3, col = 6 }, "  ") ]]
h.expect_bars(dir3, "3 30", "blanks and an edit", true)
quiet()
local save_it = ("Buffer %s modified; save it?"):format(t.lua "return ned.buffer.current().name")
h.go(3)
t.keys "C-x v *"
t.settle()
t.keys "r"
h.asks(save_it)
t.keys "y"
h.says "The hunk changed meanwhile; try again"
h.same(h.read(path3), h.numbered("\n", { [30] = "thirty" }), "the save trimmed line 3, line 30 stays")
h.same(t.lua "return ned.buffer.current():text()", h.read(path3), "the buffer")
t.lua [[ ned.buffer.current():insert({ line = 3, col = 6 }, "  ") ]]
h.expect_bars(dir3, "3 30", "blanks again", true)
quiet()
h.go(30)
t.keys "C-x v n"
h.asks(save_it)
t.keys "y"
h.asks "Revert current hunk in f.txt?"
t.keys "y"
h.says "Hunk reverted"
quiet()
h.same(h.read(path3), h.numbered("\n"), "line 30 is reverted, line 3 trimmed")

local other_file = "The buffer visits another file now"
local function save_as(path)
  t.lua(([[ ned.spawn(function() ned.command.run("file.write", { %q }) end) ]]):format(path))
end
local function written(path, text)
  h.wait_until(function()
    local file = io.open(path, "rb")
    local held = file and file:read("a")
    if file then file:close() end
    return held == text
  end)
  h.same(h.read(path), text, path)
end
local dir4, path4 = h.repository("save-as", h.numbered("\n"))
local edited = h.numbered("\n", { [25] = "twenty-five" })
h.edit(path4, edited)
t.open(path4)
h.expect_bars(dir4, "25", "one edit")
h.stage(dir4, 25, "save-as")
h.expect_bars(dir4, "25s", "it is staged")
quiet()
hold "apply"
h.go(25)
t.keys "C-x v n"
h.asks "Discard staged hunk in f.txt?"
t.keys "y"
held "apply"
local copy = dir4 .. "/copy.txt"
save_as(copy)
written(copy, edited)
h.wait_until(function() return t.lua "return ned.buffer.current().path" == copy end)
release "apply"
h.says("The hunk is unstaged, but still in f.txt: " .. other_file)
quiet()
t.eq(h.git(dir4, "diff", "--cached"), "", "the hunk is unstaged")
h.same(h.read(path4), edited, "the first file")
h.same(h.read(copy), edited, "the copy")
h.same(t.lua "return ned.buffer.current():text()", edited, "the buffer")
t.eq(t.lua "return ned.buffer.current().modified", false, "the buffer has nothing to save")

local dir5, path5 = h.repository("saving-as", h.numbered("\n"))
h.edit(path5, edited)
t.open(path5)
h.expect_bars(dir5, "25", "one edit")
quiet()
h.go(25)
t.keys "C-x v *"
quiet()
copy = dir5 .. "/copy.txt"
h.write(copy, "")
t.lua "file_window = ned.window.current()"
save_as(copy)
h.wait_until(function() return t.screen():find("exists; overwrite?", 1, true) end)
t.lua [[
  ned.spawn(function()
    local ok, why = pcall(ned.command.run, "git.peek_revert", {}, { view = file_window })
    reverted = ok and "reverted" or why.message
  end)
]]
h.wait_until(function() return t.lua "return file_window.buffer:line(25)" == "line 25" end)
t.keys "y"
h.wait_until(function() return t.lua "return reverted" end)
t.eq(t.lua "return reverted", "The hunk is still in f.txt: " .. other_file, "the revert says how far it came")
quiet()
h.same(h.read(path5), edited, "the first file")

local dir6, path6 = h.repository("hook", h.numbered("\n"))
h.edit(path6, h.numbered("\n", { [3] = "three", [30] = "thirty" }))
t.open(path6)
t.lua [[ ned.buffer.current():insert({ line = 10 }, "typed\n") ]]
h.expect_bars(dir6, "3 10 31", "two edits and a line typed", true)
quiet()
t.lua [[
  said = {}
  ned.on("buffer.pre_save", function()
    local ok, why = pcall(ned.command.run, "git.hunk_unstage")
    said[#said + 1] = ok and "unstaged" or why.message
  end)
]]
save_it = ("Buffer %s modified; save it?"):format(t.lua "return ned.buffer.current().name")
h.go(31)
t.keys "C-x v n"
h.asks(save_it)
t.keys "y"
h.asks "Revert current hunk in f.txt?"
t.keys "y"
h.says "Hunk reverted"
t.eq(t.lua "return table.concat(said, '|')", "Nothing staged here|Nothing staged here", "the hook's commands ran")
h.same(h.read(path6), h.numbered("\n", { [3] = "three", [10] = "typed\nline 10\n" }), "line 30 is reverted")
