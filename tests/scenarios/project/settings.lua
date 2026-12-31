-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Project settings require trust and stay inactive when project configuration is disabled.
-- ext: proc

local t = ned.test
t.scheme "ned-adv360"

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s"):format(what, t.buffer("Messages") or ""))
end

local function info(field)
  return t.lua(("local p = ned.project.info() return p and p.%s"):format(field))
end

t.file("engine/.project", "")
t.file("engine/.ned/project.toml", [=[
format = 1
name = "model-engine"

[options]
"files.editorconfig" = false

[[tasks]]
name = "build"
cmd = "make"
]=])
t.open(t.file("engine/src/main.c", "int x;\n"))
wait_for(function() return t.screen():find("Trust .ned/project.toml of engine? (M-y, M-n, M-v view)", 1, true) end,
  "the question, naming the directory")
t.eq(info("name"), "engine", "nothing applies before the answer")
t.eq(#info("tasks"), 0)
t.eq(t.lua "return ned.opt.files.editorconfig", true)
t.lua [[
  local scope = { project = ned.project.info().root }
  ned.option.set("ui.line_numbers", "off", scope)
  ned.option.set("files.editorconfig", true, scope)
]]
t.keys "M-y"
wait_for(function() return info("name") == "model-engine" end, "the project")
t.eq(#info("tasks"), 1)
t.eq(t.lua "return ned.opt.files.editorconfig", false)

t.lua [[ ned.opt.project.settings = "off" ]]
t.settle()
t.eq(info("name"), "engine", "off applies not even the name")
t.eq(#info("tasks"), 0, "nor offers the tasks")
t.eq(t.lua "return ned.opt.files.editorconfig", true, "nor sets the options")
t.eq(t.lua [[ return ned.option.get("ui.line_numbers", { project = ned.project.info().root }) ]],
  "off", "unrelated project settings survive")
t.eq(t.lua [[ return ned.option.info("files.editorconfig", { project = ned.project.info().root }).scope ]],
  "project", "the displaced project override is restored")
t.keys "M-x project.run_task RET"
t.expect_echo_match "has no tasks %(%.ned/project%.toml%)$"

t.lua [[ ned.opt.project.settings = "safe_only" ]]
t.settle()
t.eq(info("name"), "model-engine")
t.eq(#info("tasks"), 1)
t.eq(t.lua "return ned.opt.files.editorconfig", false)

t.keys "M-x compile.project RET"
t.settle()
t.ok(t.screen():find("\nmake[^\n]* Compile"), "the first task is the input: " .. t.screen())
t.keys "C-g"
