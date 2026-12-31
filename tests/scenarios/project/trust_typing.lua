-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Typing already in progress must never answer a project trust question that opens automatically.
-- ext: proc

local t = ned.test
t.scheme "emacs"

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    local result = ready()
    if result then
      return result
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s\n%s"):format(what, t.screen(), t.buffer("Messages") or ""))
end

local function asks()
  return t.screen():find("Trust .ned/project.lua of engine?", 1, true) ~= nil
end

local function ran()
  return t.lua "return ned.command.describe('engine.ran') ~= nil"
end

t.file("engine/.project", "")
t.file("engine/.ned/project.lua", [[
ned.command.define("engine.ran", { doc = "Tells that the project's Lua ran.", run = function() end })
]])
t.open(t.file("engine/main.c", "int main;\n"))
wait_for(asks, "the question")

t.keys "v"
t.eq(t.buffer("main.c"), "vint main;\n", "view is not a plain letter")
t.settle()
t.ok(asks(), "a pause did not choose review")
t.type "ery "
t.settle()
t.keys "n"
t.eq(t.buffer("main.c"), "very nint main;\n", "the first letter is immediate")
t.settle()
t.ok(asks(), "a pause did not decline")
t.type "ew "
t.eq(t.buffer("main.c"), "very new int main;\n", "the first letter is part of the word")
t.ok(not asks(), "typing returns to the file")
t.advance(499)
t.ok(not asks(), "still typing")
t.type "any day you say "
t.eq(t.buffer("main.c"), "very new any day you say int main;\n")
t.settle()
t.ok(asks(), "the question comes back: " .. t.screen())
t.ok(not ran(), "typing trusts nothing")
for _, key in ipairs { "SPC", "y", "Y", "RET" } do
  t.settle()
  t.keys(key)
  t.settle()
  t.ok(asks(), key .. " leaves the question open: " .. t.screen())
  t.ok(not ran(), key .. " trusts nothing")
end
t.ok(not (t.buffer("Messages") or ""):find("Not using the settings", 1, true), "nor did it turn the project down")

t.keys "x M-y"
t.settle()
t.ok(asks() and not ran(), "a chord typed on decides nothing: " .. t.screen())
t.keys "M-y"
wait_for(ran, "the project's Lua once trusted")
t.ok(not asks(), "the question closed")

-- A task needs its own trust question with the file picker still open or parked by M-x.
local function file_picker()
  return t.lua [[
    local s = ned.picker.session()
    local b = ned.buffer.current()
    if s and s.category == "file" and b:text():find("^Find file: ") then
      return b.id
    end
  ]]
end

local function task_from_picker(project, command)
  t.file(project .. "/.project", "")
  t.file(project .. "/.ned/project.toml", [=[
[[tasks]]
name = "build"
cmd = "echo building"
]=])
  t.open(t.file(project .. "/main.txt", ""))
  local label = "Trust .ned/project.toml of " .. project .. "?"
  wait_for(function() return t.screen():find(label, 1, true) end, "trust for the new project")
  t.keys "C-x C-f"
  local parent = wait_for(file_picker, "the file picker")
  t.keys(command)
  wait_for(function()
    local text = t.lua "return ned.buffer.current():text()"
    return text:find(label .. " (M-y, n, v view)", 1, true)
  end, "the task command's trust question")
  t.keys "M-y"
  wait_for(function() return t.screen():find("Task of " .. project, 1, true) end, "the task picker")
  t.keys "C-g"
  wait_for(function() return file_picker() == parent end, "the parent file picker")
  t.keys "C-g"
  t.settle()
  t.ok(not t.screen():find(label, 1, true), "the visit shares the task's answer")
end

task_from_picker("shortcut", "M-m p t")
task_from_picker("nested", "M-x project.run_task RET")
