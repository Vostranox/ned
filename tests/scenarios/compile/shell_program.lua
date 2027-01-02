-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: proc, term

-- Project shell settings override the global program and arguments for builds and async commands.

local t = ned.test
t.scheme "ned-adv360"
-- Windows cannot launch the stand-in's shebang script.
if t.lua [[ return ned.os ]] == "windows" then
  print("compile/shell_program: a script stands in for the shell, which Windows cannot run as a program")
  return
end

local function wait_for(ready, what)
  for _ = 1, 1000 do
    t.settle()
    local got = ready()
    if got then
      return got
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s"):format(what, t.buffer("Messages") or ""))
end

local function read(path)
  local f = io.open(path)
  if not f then
    return nil
  end
  local s = f:read("a")
  f:close()
  return s
end

-- Rename the log into place so the reader never sees a partial command.
local function recorder(name)
  local log = t.file(name .. ".log", "")
  local path = t.file(name, ([[#!/bin/sh
for arg in "$0" "$@"; do printf '%%s\n' "$arg"; done > %q.part
mv %q.part %q
eval "last=\${$#}"
exec /bin/sh -c "$last"
]]):format(log, log, log))
  t.proc.run("chmod", "+x", path)
  return path, log
end

local global, global_log = recorder("global-shell")
local project, project_log = recorder("project-shell")
t.file("proj/.project", "")
local dir = t.file("proj/README", "x\n"):match("^(.*)/README$")

t.lua(([[
  ned.opt.shell.program = %q
  ned.opt.shell.command_args = { "-e", "-c" }
]]):format(global))

local outside = t.file("elsewhere/x.txt", "x\n"):match("^(.*)/x%.txt$")
t.lua(([[ ned.compile.run { command = "echo compiled", cwd = %q } ]]):format(outside))
wait_for(function() return (read(global_log) or "") ~= "" end, "the global shell's run")
t.eq(read(global_log), global .. "\n-e\n-c\necho compiled\n", "program, arguments, command")
wait_for(function()
  for _, name in ipairs(t.lua [[ local n = {} for _, b in ipairs(ned.buffer.list()) do n[#n + 1] = b.name end return n ]]) do
    if name:find("^compile") and (t.buffer(name) or ""):find("compiled\n", 1, true) then
      return true
    end
  end
end, "the compilation's output")

t.lua(([[ ned.option.set("shell.program", %q, { project = %q }) ]]):format(project, dir))
t.open(dir .. "/README")
t.lua(([[ ned.compile.run { command = "echo in project", cwd = %q } ]]):format(dir))
wait_for(function() return (read(project_log) or "") ~= "" end, "the project shell's run")
t.eq(read(project_log), project .. "\n-e\n-c\necho in project\n")

t.eq(t.ext("proc", "run", "sh", "-c", ": > " .. project_log).code, 0)
t.lua(([[ ned.spawn(function() ned.command.run("shell.async_run", { { command = "echo async", cwd = %q } }) end) ]]):format(dir))
wait_for(function() return (read(project_log) or "") ~= "" end, "the async shell's run")
t.ok(read(project_log):find("^" .. project:gsub("%p", "%%%0") .. "\n%-e\n%-c\n"), read(project_log))
t.ok(read(project_log):find("echo async", 1, true), read(project_log))

t.file("other/.project", "")
local other = t.file("other/README", "other\n"):match("^(.*)/README$")
t.open(other .. "/README")
wait_for(function() return t.lua "return ned.project.root()" == other end, "the other project's root")

-- The terminal starts in a previously unvisited subdirectory of proj, while other is current.
local marker = t.file("proj/build/ran", "")
t.lua(([[
  local scope = { project = %q }
  ned.option.set("shell.command_args", { "-x", "-c" }, scope)
  ned.option.set("compile.environment", { "BUILD_MARKER=from-proj" }, scope)
  ned.compile.run { command = 'echo "$BUILD_MARKER" > ran', cwd = %q, terminal = true }
]]):format(dir, dir .. "/build"))
wait_for(function() return (read(marker) or "") ~= "" end, "the terminal build")
t.eq(read(marker), "from-proj\n", "the build directory's environment")
t.eq(read(project_log), project .. '\n-x\n-c\necho "$BUILD_MARKER" > ran\n', "the build directory's shell")

-- In the opposite direction the prefixed command uses the global defaults.
t.open(dir .. "/README")
t.lua(([[
  ned.spawn(function()
    ned.command.run("compile.here", { { command = "echo prefixed", dir = %q } }, { prefix = { 4 } })
  end)
]]):format(other))
wait_for(function() return (read(global_log) or ""):find("echo prefixed", 1, true) end, "the prefix build")
t.eq(read(global_log), global .. "\n-e\n-c\necho prefixed\n")

t.open(dir .. "/README")
t.lua(([[
  local run = ned.compile.run { command = "cd ../other && echo there", cwd = %q }
  ned.spawn(function() changed_dir = run:wait().ok end)
]]):format(dir))
wait_for(function() return t.lua "return changed_dir ~= nil" end, "the build in the other directory")
t.eq(t.lua "return changed_dir", true)
t.eq(read(project_log), project .. "\n-x\n-c\ncd ../other && echo there\n")

t.lua(([[ ned.option.set("shell.program", "", { project = %q }); ned.opt.shell.program = ""
          ned.opt.shell.command_args = { "-c" } ]]):format(dir))
t.lua [[ ned.env.set("SHELL", "/bin/sh") ]]
t.eq(t.ext("proc", "run", "sh", "-c", ": > " .. global_log).code, 0)
t.lua(([[ ned.compile.run { command = "echo default", cwd = %q } ]]):format(outside))
wait_for(function()
  for _, name in ipairs(t.lua [[ local n = {} for _, b in ipairs(ned.buffer.list()) do n[#n + 1] = b.name end return n ]]) do
    if name:find("^compile") and (t.buffer(name) or ""):find("default\n", 1, true) then
      return true
    end
  end
end, "the default shell's run")
t.eq(read(global_log), "", "the recording shells ran no more")
