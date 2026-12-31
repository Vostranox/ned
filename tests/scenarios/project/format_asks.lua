-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Formatting asks for trust before running a project's only formatter.
-- ext: proc

local t = ned.test
t.scheme "ned-adv360"

local function wait_for(ready, what)
  for _ = 1, 1000 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\necho: %s\n%s\n%s"):format(what, tostring(t.echo()), t.screen(),
    t.buffer("Messages") or ""))
end

local function read(path)
  local f = io.open(path)
  if not f then
    return ""
  end
  local text = f:read("a")
  f:close()
  return text
end

local log = t.file("py-fmt.log", "")
local formatter = t.file("bin/py-fmt", ([[#!/bin/sh
echo "$1" >> %q
exec sed 's/^x=1$/x = 1/'
]]):format(log))
t.proc.script(formatter)

local function project(name, base)
  t.file(name .. "/.project", "")
  t.file(name .. "/.ned/project.toml", ([[
name = %q

[formatter.python]
cmd = [%q, "{path}"]
]]):format(name, formatter))
  local file = t.file(name .. "/" .. base, "x=1\n")
  t.open(file)
  wait_for(function() return t.screen():find("Trust .ned/project.toml of " .. name .. "?", 1, true) end,
    "the visit's question")
  t.keys "C-g"
  t.settle()
  t.lua [[ ned.message("") ]]
  t.keys "M-x"
  t.type "format.buffer"
  t.keys "RET"
  wait_for(function() return t.screen():find(name .. " wants to run ", 1, true) end, "the format's question")
  -- A long path may wrap at a space and drop it.
  t.ok((t.screen():gsub("%s", "")):find("py-fmt{path}:trust?(M-y,n,vview)", 1, true),
    "it names what would run: " .. t.screen())
  t.ok(not read(log):find(name, 1, true), "nothing ran before the answer")
  return file
end

local engine = project("engine", "main.py")
t.keys "M-y"
wait_for(function() return (t.echo() or ""):match("^Formatted 1 line with py%-fmt %(") end, "the formatting")
t.eq(t.buffer("main.py"), "x = 1\n")
t.ok(read(log):find(engine, 1, true), "the formatter got the file's name: " .. read(log))

project("other", "tool.py")
t.keys "n"
wait_for(function() return (t.echo() or ""):find("^No formatter for Python") end, "the error")
t.eq(t.echo(), "No formatter for Python: the project's is not trusted (M-x project.trust)")
t.eq(t.buffer("tool.py"), "x=1\n")
t.ok(not read(log):find("other", 1, true), "the formatter did not run")
