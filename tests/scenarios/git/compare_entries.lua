-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Git comparisons show the appropriate revision, index or worktree and allow staging from the diff.
-- ext: git, proc

local t = ned.test
t.scheme "ned-adv360"
t.resize(160, 40)
local dir = t.git.fixture("linear")
local lines = {}
for n = 1, 40 do
  lines[n] = "line " .. n
end
lines[3], lines[30] = "line 3 changed", "line 30 changed"
t.file(dir .. "/a.txt", table.concat(lines, "\n") .. "\n")
local repo = t.git.open(dir)
t.open(dir .. "/a.txt")
t.ok(t.git.wait(20000), "the file opens")

local function wait_for(ready, what)
  for _ = 1, 300 do
    t.git.wait(20)
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s\n%s"):format(what, t.screen(), t.buffer("Messages") or ""))
end

local function shown()
  return t.lua [[
    local names = {}
    for _, w in ipairs(ned.window.list()) do names[#names + 1] = w.buffer.name end
    return table.concat(names, "|")
  ]]
end

local function current()
  return t.lua "return ned.buffer.current().name"
end

local function staged()
  local diff = t.git.git(dir, "diff", "--cached", "--", "a.txt")
  t.eq(diff.code, 0, diff.stderr)
  return diff.stdout
end

-- The index can change before the editor finishes the write and records its undo.
local function write_index(key, what)
  local previous = t.git.snapshot(repo).writes
  t.keys(key)
  wait_for(function() return t.git.snapshot(repo).writes > previous end, what)
  t.ok(t.git.wait(20000), what)
end

local function on(needle)
  t.lua(([[
    local b = ned.window.current().buffer
    ned.window.current():set_selections({ b:text(0, b:len()):find(%q, 1, true) - 1 })
  ]]):format(needle))
end

local function run(command)
  t.keys "M-x"
  t.type(command)
  t.keys "RET"
end

on "line 3 changed"
run "git.hunk_compare"
wait_for(function() return shown() == "a.txt @ HEAD|a.txt" end, "the file beside HEAD")
t.eq(current(), "a.txt", "the file's window is selected")
t.eq(t.lua [[ return ned.buffer.get("a.txt @ HEAD").read_only ]], true, "HEAD's side is read-only")
t.keys "C-x o"
local head = t.buffer("a.txt @ HEAD")
t.keys "C-x 5 P"
t.settle()
t.eq(t.lua "return #ned.frame.list()", 2)
t.eq(current(), "a.txt @ HEAD")
t.eq(t.buffer(current()), head)
t.keys "C-x 5 i"
t.settle()
t.eq(shown(), "a.txt @ HEAD|a.txt")
t.eq(current(), "a.txt @ HEAD")
t.keys "Q"
wait_for(function() return shown() == "a.txt" end, "the end")
t.eq(t.buffer("a.txt @ HEAD"), nil, "HEAD's blob goes with the comparison")

run "git.compare"
wait_for(function() return t.screen():find("Show unstaged", 1, true) ~= nil end, "the compare menu")
t.ok(t.screen():find("Compare", 1, true), "its title:\n" .. t.screen())
t.keys "C-g"
t.settle()

t.eq(staged(), "", "nothing of a.txt is staged")
run "git.compare_stage"
wait_for(function() return current() == "Minibuf-1" end, "the file prompt")
t.ok(t.screen():find("a.txt", 1, true), "a.txt is offered:\n" .. t.screen())
t.keys "RET"
wait_for(function() return shown() == "a.txt @ index|a.txt" end, "the index beside the work tree")
on "line 3 changed"
write_index("C", "the stage is done")
local hunk = staged()
t.ok(hunk:find("+line 3 changed", 1, true), "C stages the hunk:\n" .. hunk)
t.ok(not hunk:find("line 30 changed", 1, true), "the hunk alone:\n" .. hunk)
write_index("b", "the undo is done")
t.eq(staged(), "", "undo unstages it")
t.keys "Q"
wait_for(function() return shown() == "a.txt" end, "the end of the stage")

t.git.stage(repo, "a.txt")
local before = staged()
t.ok(before:find("+line 3 changed", 1, true) and before:find("+line 30 changed", 1, true),
  "both hunks are staged:\n" .. before)
run "git.compare_staged"
wait_for(function() return current() == "Minibuf-1" end, "the file prompt")
t.keys "RET"
wait_for(function() return shown() == "a.txt @ HEAD|a.txt @ index" end, "HEAD beside the index")
t.eq(t.lua [[ return ned.buffer.get("a.txt @ index").read_only ]], true, "the index's side is read-only")
on "line 3 changed"
t.keys "R"
t.ok(t.git.wait(20000), "the revert is settled")
t.eq(staged(), before, "the index as it was")

local function refocus()
  local frame = t.lua "return ned.frame.current().id"
  t.ext("pointer", "focus", frame, false)
  t.ext("pointer", "focus", frame, true)
end
local changed = t.buffer("a.txt @ index")
local old = t.buffer("a.txt @ HEAD")
t.ok(changed ~= old)
t.git.unstage(repo, "a.txt")
t.eq(staged(), "", "the file is unstaged")
refocus()
wait_for(function() return t.buffer("a.txt @ index") == old end, "the index after unstaging")
t.eq(t.buffer("a.txt @ HEAD"), old)
local commit = t.git.git(dir, "commit", "-q", "-m", "Edited", "--", "a.txt")
t.eq(commit.code, 0, commit.stderr)
refocus()
wait_for(function()
  return t.buffer("a.txt @ HEAD") == changed and t.buffer("a.txt @ index") == changed
end, "both sides after the commit")
t.eq(shown(), "a.txt @ HEAD|a.txt @ index")
t.keys "Q"
wait_for(function() return not shown():find("@", 1, true) end, "the end of the staged comparison")

local function range_file(range, path)
  run "git.compare_range"
  wait_for(function() return (t.lua "return ned.buffer.current():text()"):find("Compare range or commit:", 1, true) end,
    "the range prompt")
  t.type(range)
  t.keys "RET"
  wait_for(function() return (t.lua "return ned.buffer.current():text()"):find("File to compare", 1, true) end,
    "the file prompt")
  t.type(path)
  t.keys "RET"
end

range_file("HEAD~2..HEAD~1", "src/lib.rs")
wait_for(function() return select(2, shown():gsub("lib%.rs @ ", "")) == 2 end, "two revisions side by side")
t.keys "Q"
wait_for(function() return not shown():find("@", 1, true) end, "the end of the range")

local function compare_readme(rev)
  run "git.compare_commit"
  wait_for(function() return current() == "Minibuf-1" end, "the commit prompt")
  t.type(rev)
  t.keys "RET"
  wait_for(function() return (t.lua "return ned.buffer.current():text()"):find("File (default", 1, true) end,
    "the commit's files")
  t.type "README.md"
  t.keys "RET"
  wait_for(function() return current() == "README.md @ " .. rev end, "the README at " .. rev)
end

-- The branch that changed the README remains the checkout default.
t.git.fixture_step(dir, "branch", "topic", "HEAD~2")
compare_readme("topic")
t.lua [[ ned.opt.prompt.inline_reveal = "always" ]]
run "git.checkout"
wait_for(function()
  return t.lua [[ local s = ned.picker.session(); return s and s.current ]] == "topic"
end, "checkout to offer the branch")
t.keys "C-g"
t.settle()

-- The root tag and topic^ name the same commit in two independent comparisons.
t.lua [[ ned.tab.new { buffer = ned.buffer.get("a.txt") } ]]
compare_readme("v1.0")
t.eq(t.buffer(current()), "# Demo\n")
t.eq(t.buffer("README.md @ topic^"), "# Demo\n")
t.eq(shown(), "README.md @ empty|README.md @ v1.0")
t.eq(t.lua [[ local a = ned.window.list()[1].buffer; return a.read_only and a:len() ]], 0)
local minors = t.lua [[ return table.concat(ned.window.list()[1].buffer.minors, " ") ]]
t.ok(not minors:find("git-old-version", 1, true))
t.keys "Q"
wait_for(function() return t.buffer("README.md @ v1.0") == nil end, "the end of the root comparison")
t.eq(t.buffer("README.md @ empty"), nil)
t.lua [[ ned.tab.close() ]]
t.eq(shown(), "README.md @ topic^|README.md @ topic")
t.keys "Q"
wait_for(function() return not shown():find("@", 1, true) end, "the end of the commit comparison")

-- Two dots in a path after -- leave the comparison's base alone.
local draft = "notes..draft.txt"
t.file(dir .. "/" .. draft, "draft\n")
t.git.fixture_step(dir, "add", "--", draft)
t.file(dir .. "/" .. draft, "edited draft\n")
t.open(dir .. "/" .. draft)
wait_for(function() return current() == draft and t.buffer(draft) == "edited draft\n" end, "the draft opens")
range_file("v1.0..HEAD", draft)
wait_for(function() return (t.echo() or ""):find(draft .. " is in neither v1.0 nor HEAD", 1, true) end,
  "the file is absent from both trees")
t.eq(current(), draft, "the file stays selected")
run "git.diff_buffer_file"
wait_for(function() return (t.buffer(current()) or ""):find("+edited draft", 1, true) end, "the draft hunk")
on "+edited draft"
run "git.compare_dwim"
wait_for(function() return current() == draft and t.buffer(draft .. " @ HEAD") == "" end,
  "the working file beside its empty HEAD version")
t.keys "Q"
wait_for(function() return not shown():find("@", 1, true) end, "the end of the HEAD comparison")

t.git.refresh(repo)
run "git.diff_unstaged"
wait_for(function() return (t.buffer(current()) or ""):find("-draft\n", 1, true) end, "the unstaged edit")
on "+edited draft"
run "git.diff_toggle_file_filter"
wait_for(function() return current() == "Minibuf-1" end, "the file filter")
t.keys "RET"
wait_for(function()
  local text = t.buffer(current()) or ""
  return text:find("in file " .. draft, 1, true) and text:find("+edited draft", 1, true)
end, "the draft diff")
on "+edited draft"
run "git.compare_dwim"
wait_for(function() return current() == "Minibuf-1" end, "the file prompt")
t.keys "RET"
wait_for(function() return current() == draft and t.buffer(draft .. " @ index") == "draft\n" end,
  "the working file beside its index entry")
