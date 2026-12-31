-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Trusted project tasks run from the project directory and can be edited before submission.
-- ext: proc

local t = ned.test
t.scheme "ned-adv360"
t.proc.posix_shell()

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s\n%s"):format(what, t.buffer("Messages") or "", t.screen()))
end

-- Git for Windows needs pwd -W to include the drive letter.
local pwd = t.lua "return ned.os" == "windows" and "pwd -W" or "pwd"
t.file("tool/.project", "")
t.file("tool/tests/README", "tests\n")
t.file("tool/.ned/project.toml", ([==[
name = "tool"

[env]
TOOL_LEVEL = "7"
BOTH = "project"

[[tasks]]
name = "build"
cmd = "echo building"

[[tasks]]
name = "test"
cmd = 'echo "testing level=$TOOL_LEVEL both=$BOTH in $(%s)"'
dir = "tests"
]==]):format(pwd))
local main = t.file("tool/main.c", "int main;\n")
local root = main:match("^(.*)/main%.c$")
t.open(main)
wait_for(function() return t.screen():find("Trust .ned/project.toml of tool? (M-y, M-n, M-v view)", 1, true) end,
  "the question")
t.eq(t.lua "return #ned.project.info().tasks", 0, "no task before the trust")
t.eq(t.lua "return table.concat(ned.project.info().untrusted, ' ')", "env tasks", "the tasks are pinned too")
t.keys "M-y"
t.expect_echo "Trusted the settings of tool (env, tasks)"
t.eq(t.lua "return #ned.project.info().tasks", 2)
t.open(main)
t.lua [[ ned.opt.compile.environment = { "BOTH=option" } ]]

local function output()
  return t.buffer("compile: tool") or ""
end

local function prompting()
  return t.lua [[
    return ned.buffer.current().name:find("^Minibuf") ~= nil and ned.picker.session() == nil
  ]]
end

local function prompt_text()
  return t.lua [[ return ned.buffer.current():text() ]]
end

local function pick(keys, name, shown, submit)
  t.open(main)
  t.keys "C-x 1"
  t.keys(keys)
  wait_for(function() return t.screen():find("Task of tool", 1, true) end, "the task picker")
  t.type(name)
  if shown then
    t.settle()
    local rows = t.buffer("completions") or ""
    t.ok(rows:find(shown, 1, true), "the command beside its name: " .. rows)
  end
  t.keys(submit or "RET")
end

local test_cmd = ('echo "testing level=$TOOL_LEVEL both=$BOTH in $(%s)"'):format(pwd)
local ran = ("testing level=7 both=option in %s/tests\n"):format(root)

t.lua [[ ned.opt.prompt.layout = "inline" ]]
pick("M-x project.run_task RET", "test")
wait_for(prompting, "the compile prompt of the inline layout")
t.ok(prompt_text():sub(-#test_cmd) == test_cmd, "the command to see: " .. prompt_text())
t.keys "C-g"
t.eq(output(), "", "nothing ran unseen")

t.lua [[ ned.opt.prompt.layout = "list" ]]
pick("M-x project.run_task RET", "test", 'echo "testing level=', "C-f RET")
wait_for(prompting, "the compile prompt after switching to inline")
t.ok(prompt_text():sub(-#test_cmd) == test_cmd, prompt_text())
t.keys "C-g"
t.eq(output(), "", "switching to inline still requires review")

pick("M-x project.run_task RET", "test", 'echo "testing level=')
wait_for(function() return output():find(ran, 1, true) end, "the task's run")
t.ok(not prompting(), "no compile prompt: " .. t.screen())
t.eq(t.lua "return ned.history.get('compile')[1]", test_cmd, "the command joins the compile history")

local built = "\nbuilding\n"
pick("C-/ M-x project.run_task RET", "build")
wait_for(function() return output():find(built, 1, true) end, "the build's run despite the prefix")
t.ok(not prompting(), "no compile prompt with a prefix: " .. t.screen())

pick("M-x project.run_task RET", "test", nil, "M-e")
wait_for(prompting, "the compile prompt of M-e")
t.ok(prompt_text():sub(-#test_cmd) == test_cmd, "the command to edit: " .. prompt_text())
t.ok(not output():find(ran, 1, true), "nothing ran before RET")
t.keys "RET"
wait_for(function() return output():find(ran, 1, true) end, "the edited task's run after RET")

t.lua [[ ned.opt.project.run_task_edit = true ]]
pick("M-x project.run_task RET", "")
wait_for(prompting, "the compile prompt by the option")
t.ok(prompt_text():find("echo building$"), "the first task by default")
t.keys "C-g"
pick("C-/ M-x project.run_task RET", "")
wait_for(prompting, "the compile prompt by the option, a prefix given")
t.keys "C-g"

pick("M-x project.run_task RET", "build", nil, "C-f M-e")
wait_for(prompting, "the hidden command on the alternate key")
t.ok(prompt_text():find("echo building$"), prompt_text())
t.keys "C-g"
t.ok(not output():find(built, 1, true), "the alternate key ran nothing unseen")
pick("M-x project.run_task RET", "build", nil, "M-e")
wait_for(function() return output():find(built, 1, true) end, "the run of M-e with the option")
t.ok(not prompting(), "no compile prompt with the option and M-e: " .. t.screen())

t.lua [[ ned.opt.prompt.layout = "inline" ]]
pick("M-x project.run_task RET", "test", nil, "C-f M-e")
wait_for(function() return output():find(ran, 1, true) end, "the alternate action after switching to list")
t.ok(not prompting(), "no compile prompt after showing the commands")
t.lua [[ ned.opt.project.run_task_edit = false ]]

t.lua [[ ned.opt.prompt.layout = "float" ]]
local function previewed()
  return t.lua [[
    for _, v in ipairs(ned.view.list()) do
      if v.role == "float" and v.buffer.name:find("preview", 1, true) then return v.buffer.name end
    end
    return nil
  ]]
end
t.open(main)
t.keys "M-x project.run_task RET"
wait_for(function() return t.screen():find("Task of tool", 1, true) end, "the task picker")
t.advance(200)
t.eq(previewed(), nil, "no preview by default")
t.keys "C-g"
t.lua [[ ned.opt.picker.command_previews = { ["project.run_task"] = "right" } ]]
t.keys "M-x project.run_task RET"
wait_for(function()
  t.advance(20)
  return previewed() == "preview: project.toml"
end, "the task's table in the preview")
t.ok(t.buffer("preview: project.toml"):find('name = "build"', 1, true), "project.toml, the build task's table")
t.keys "C-g"

t.lua [[ ned.opt.picker.command_previews = {} ]]
t.open(root .. "/.ned/project.toml")
t.lua [[
  local b = ned.buffer.current()
  local text = b:text():gsub("echo building", "echo rebuilt")
  b:delete(0, b:len())
  b:insert(0, text)
]]
t.keys "C-x C-s"
t.settle()
t.ok(not t.screen():find("trust?", 1, true), "the save asks nothing: " .. t.screen())
t.eq(t.lua "return ned.project.info().name", "tool", "the safe keys go on applying")
t.eq(t.lua "return #ned.project.info().tasks", 0, "the changed tasks wait")
t.open(main)
t.keys "M-x compile.project RET"
wait_for(function() return t.screen():find("Trust the changed .ned/project.toml of tool? (M-y, n, v view)", 1, true) end,
  "the question at the compile prompt")
t.keys "C-g"
t.settle()
t.keys "M-x project.run_task RET"
wait_for(function() return t.screen():find("Trust the changed .ned/project.toml of tool? (M-y, n, v view)", 1, true) end,
  "the question at the task picker")
t.keys "M-y"
wait_for(function() return t.screen():find("Task of tool", 1, true) end, "the task picker after the trust")
t.type "build"
t.keys "RET"
wait_for(function() return output():find("\nrebuilt\n", 1, true) end, "the changed task's run")
