-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc, watch

-- File watches keep indexed definitions current as tracked files change, move or disappear.

local t = ned.test
t.scheme "ned-adv360"

local function wait_for(ready, what)
  for _ = 1, 1000 do
    t.settle()
    local got = ready()
    if got then
      return got
    end
    t.proc.wait_idle(20)
  end
  error(("timed out waiting for %s\n%s"):format(what, t.buffer("Messages") or ""))
end

local main = t.file("proj/src/main.rs", "fn main() {}\n")
local plain = t.file("proj/src/plain.rs", "pub fn plain_def() {}\n")
t.file("proj/src/sub/gone.rs", "pub fn gone_def() {}\n")
t.file("proj/src/edited.rs", "pub fn old_def() {}\n")
t.file("proj/src/before.rs", "pub fn moved_def() {}\n")
local api = t.file("proj/generated/api.rs", "pub fn old_api() {}\n")
local dir = main:match("^(.*)/src/main%.rs$")
local init = t.git.git(dir, "init", "-q")
t.eq(init.code, 0, init.stderr)
t.git.fixture_step(dir, "add", "generated/api.rs")
t.file("proj/.gitignore", "generated/\n/src/ignored.rs\n")
t.file("proj/.ignore", "output/\n")
t.open(main)
t.lua [[ ned.opt.prompt.layout = "float" ]]
t.lua [[ ned.spawn(function() ned.command.run("index.git_files") end) ]]
wait_for(function()
  return (t.buffer("Messages") or ""):find("Indexed 6 files of Project proj", 1, true)
end, "the index")

local function items()
  t.keys "M-x symbol.pick_project RET"
  local listed = t.buffer("picker") or ""
  t.keys "C-g"
  return listed
end

local before = items()
for _, name in ipairs { "plain_def", "gone_def", "old_def", "src/before.rs", "old_api" } do
  t.ok(before:find(name, 1, true), name .. " is indexed: " .. before)
end

t.ok(t.ext("watch", "wait_idle"), "the project watch is ready")
assert(os.remove(plain))
assert(os.rename(dir .. "/src/sub", dir .. "/../moved_out"))
assert(os.rename(dir .. "/src/before.rs", dir .. "/src/after.rs"))
t.file("proj/src/edited.rs", "pub fn new_def() {}\n")
t.ok(t.ext("watch", "wait_idle"), "the watcher received the changes")

local now = wait_for(function()
  local listed = items()
  local current = listed:find("new_def", 1, true)
    and listed:find("src/after.rs", 1, true)
    and not listed:find("plain_def", 1, true)
    and not listed:find("gone_def", 1, true)
  return current and listed
end, "the index to follow the changes")
t.ok(not now:find("old_def", 1, true), "the old text's definition is gone: " .. now)
t.ok(not now:find("src/before.rs", 1, true), "the old name is gone: " .. now)
t.ok(now:find("moved_def", 1, true), "the renamed file's definition: " .. now)

-- Git still lists the tracked file. No change in the visible tree can cause a rescan here.
t.file("proj/generated/other.rs", "pub fn untracked_api() {}\n")
t.file("proj/generated/api.rs", "pub fn current_api() {}\n")
t.ok(t.ext("watch", "wait_idle"), "the tracked edit arrived")
now = wait_for(function()
  local listed = items()
  return listed:find("current_api", 1, true) and listed
end, "the tracked file under an ignore rule")
t.ok(not now:find("old_api", 1, true) and not now:find("untracked_api", 1, true), now)
assert(os.remove(api))
t.ok(t.ext("watch", "wait_idle"), "the tracked removal arrived")
wait_for(function()
  local listed = items()
  return listed:find("new_def", 1, true) and not listed:find("current_api", 1, true)
end, "the tracked removal")

-- Also supply the pair on systems that report the move as separate events.
local from, to = dir .. "/src/after.rs", dir .. "/src/ignored.rs"
assert(os.rename(from, to))
t.ext("watch", "inject", to, "renamed", from)
t.ok(t.ext("watch", "wait_idle"), "the rename arrived")
now = wait_for(function()
  local listed = items()
  return listed:find("new_def", 1, true) and not listed:find("src/after.rs", 1, true) and listed
end, "the old name to leave the index")
t.ok(not now:find("moved_def", 1, true), "the ignored destination stays out: " .. now)

local explicit = t.file("proj/output/chosen.rs", "fn chosen_before() {}\n")
t.lua [[ ned.spawn(function() ned.index.files { paths = { "src/edited.rs", "output/chosen.rs" } } end) ]]
wait_for(function() return items():find("chosen_before", 1, true) end, "the explicit file")
t.ok(t.ext("watch", "wait_idle"), "the explicit watch is ready")
t.settle()
t.file("proj/output/chosen.rs", "fn chosen_after() {}\n")
t.ok(t.ext("watch", "wait_idle"), "the explicit edit arrived")
wait_for(function() return items():find("chosen_after", 1, true) end, "the explicit edit")
assert(os.remove(explicit))
t.ok(t.ext("watch", "wait_idle"), "the explicit removal arrived")
wait_for(function()
  local listed = items()
  return listed:find("new_def", 1, true) and not listed:find("chosen_after", 1, true)
end, "the explicit removal")
