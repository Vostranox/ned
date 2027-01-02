-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Lua compilation handles track their own results even when a later build reuses the output buffer.

local t = ned.test
t.area_keys()
t.proc.posix_shell()

local function wait_for(ready, what)
  for _ = 1, 1000 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what)
end

t.file("build.sh", "read x; echo Binary file x matches; echo MYTOOL a.c line 7 $x; exit 3\n")
t.lua [==[
  ned.config.eval([[
    ned.compile.rule {
      name = "my-tool",
      regex = [=[^MYTOOL (?P<file>[^ ]+) line (?P<line>[0-9]+)]=],
      severity = "warning",
    }
  ]], {name = "rule"})
  local run = ned.compile.run { command = "sh build.sh" }
  ned.spawn(function()
    result = run:wait()
  end)
  waiter = ned.spawn(function()
    local ok, err = pcall(run.wait, run)
    wait_error = not ok and err.kind
  end)
]==]
wait_for(function()
  return #t.proc.jobs() > 0
end, "the job")
t.lua "waiter:cancel()"
t.settle()
t.eq(t.lua "return wait_error", "cancelled", "the other waiter and the job continue")
for _, action in ipairs { "exit", "restart" } do
  t.keys("M-x server." .. action .. " RET")
  t.settle()
  t.ok(t.screen():gsub("\n", ""):find("Stop it and " .. action .. "?", 1, true), t.screen())
  t.keys "n"
  t.settle()
end
t.lua [[ ned.compile.send_input("hi") ]]
wait_for(function()
  return t.lua "return result ~= nil"
end, "the run's end")
t.eq(t.lua "return result.code", 3)
t.eq(t.lua "return result.ok", false)
t.expect_echo "Compilation exited abnormally with code 3"
local text = t.buffer("compile")
t.ok(text:find("\nMYTOOL a.c line 7 hi\n", 1, true), "the line went in: " .. text)
t.ok(text:find("\nCompilation exited abnormally with code 3 at ", 1, true), "the footer")
t.eq(t.lua [[ return ned.buffer.get("compile").items:count() ]], 1, "only the user's rule made an item")
local bad = t.lua [[ return tostring(select(2, pcall(ned.compile.rule, { name = "x", regex = "(" }))) ]]
t.ok(bad:find("locus rule x", 1, true), "a broken rule is refused: " .. bad)
t.eq(t.lua [[ return select(2, pcall(ned.compile.rule, { name = "x", regex = "(" })).kind ]], "invalid_argument")

t.lua [[
  ned.config.eval("", {name = "rule"})
  local first = ned.compile.run { command = "sleep 5; exit 7" }
  second = ned.compile.run { command = "echo MYTOOL a.c line 7; exit 0" }
  ned.spawn(function()
    first_result = first:wait()
  end)
  ned.spawn(function()
    second_result = second:wait()
  end)
]]
wait_for(function()
  return t.lua "return first_result ~= nil and second_result ~= nil"
end, "both runs' ends")
t.eq(t.lua "return first_result.stopped", true, "the first run was stopped for the second")
t.eq(t.lua "return first_result.code", nil, "not the second run's code")
t.eq(t.lua "return second_result.code", 0)
t.eq(t.lua [[ return ned.buffer.get("compile").items:count() ]], 0, "the unit took its rule with it")
-- The handle keeps its own result across repeated reuse of the buffer.
t.lua [[
  ned.spawn(function()
    for code = 4, 5 do
      local later = ned.compile.run { command = "exit " .. code }
      later:wait()
      assert(later:buffer() == second:buffer())
    end
    late_result = second:wait()
  end)
]]
wait_for(function()
  return t.lua "return late_result ~= nil"
end, "the late wait")
t.eq(t.lua "return late_result.code", 0, "its own exit code")
t.eq(t.lua "return late_result.ok", true)

local unknown = t.lua [[ return tostring(select(2, pcall(ned.compile.run, { command = "true", cwdd = "/" }))) ]]
t.ok(unknown:find("unknown key `cwdd`", 1, true), "an unknown key is refused: " .. unknown)

t.file("build-lua/marker", "")
t.lua [[
  local first = ned.compile.run { command = "cd build-*; exit 0", mode = "results", buffer = "ordered" }
  assert(first:buffer() == nil, "the first run is resolving its directory")
  local ok, err = pcall(ned.compile.run, { command = "true", mode = "missing-output-mode" })
  assert(not ok and tostring(err):find("Unknown mode", 1, true), tostring(err))
  local next_run = ned.compile.run { command = "exit 6", mode = "results", buffer = "ordered" }
  assert(next_run:buffer() == nil, "the second run must wait for the first to start")
  ned.spawn(function() ordered_result = next_run:wait() end)
]]
wait_for(function() return t.lua "return ordered_result ~= nil" end, "the queued run")
t.eq(t.lua "return ordered_result.code", 6)

t.lua [[
  local terminal = ned.compile.run { command = "exit 9", terminal = true }
  local named = ned.compile.run { command = "exit 7", buffer = "after-terminal" }
  assert(named:buffer() == nil, "the named run must wait for the terminal to start")
  ned.spawn(function() terminal_result = terminal:wait() end)
  ned.spawn(function() named_result = named:wait() end)
]]
wait_for(function()
  return t.lua "return terminal_result ~= nil and named_result ~= nil"
end, "the terminal and named runs")
t.ok(t.lua [[ return ned.buffer.get("project/compile") ~= nil ]], "the terminal buffer opened")
t.eq(t.lua "return terminal_result.ok", true, "terminal wait reports launch even if the command fails")
t.eq(t.lua "return named_result.code", 7)

local ok, err = t.config [[ ned.mode.define_major("search-hits", { parent = "results" }) ]]
t.ok(ok, err)
t.lua [[
  build = ned.compile.run { buffer = "shared", command = "echo ready; read answer; echo build-$answer" }
  ned.spawn(function() build_result = build:wait() end)
]]
wait_for(function() return t.buffer("shared"):find("\nready\n", 1, true) end, "the build's first line")
t.lua [[
  local ok, err = pcall(ned.compile.run, { buffer = "shared", command = " \t " })
  assert(not ok and tostring(err):find("No compile command given", 1, true), tostring(err))
  hits = ned.compile.run { buffer = "shared", mode = "search-hits", command = "echo first-hit" }
  ned.spawn(function() hits_result = hits:wait() end)
]]
wait_for(function() return t.lua "return hits_result ~= nil" end, "the search")
t.eq(t.lua "return hits_result.ok", true)
t.eq(t.lua "return build_result", nil, "the original compilation is still waiting for input")
t.eq(t.lua "return hits:buffer().kind", "results")
t.eq(t.lua "return hits:buffer().mode", "search-hits")
t.ok(t.lua "return hits:buffer() ~= build:buffer()", "the search has its own buffer")

t.lua [[
  local parent = ned.compile.run { buffer = "shared", mode = "results", command = "exit 2" }
  assert(parent:buffer() ~= hits:buffer(), "the parent and child modes have separate buffers")
  ned.spawn(function() parent_result = parent:wait() end)
  again = ned.compile.run { buffer = "shared", mode = "search-hits", command = "echo second-hit" }
  ned.spawn(function() again_result = again:wait() end)
]]
wait_for(function() return t.lua "return parent_result ~= nil and again_result ~= nil" end, "both searches")
t.eq(t.lua "return parent_result.code", 2)
t.eq(t.lua "return again_result.ok", true)
t.eq(t.lua "return again:buffer() == hits:buffer()", true, "the same mode reuses its buffer")
t.lua [[
  ned.window.current():set_buffer(build:buffer())
  ned.compile.send_input("done")
]]
wait_for(function() return t.lua "return build_result ~= nil" end, "the original build")
t.eq(t.lua "return build_result.ok", true)
local build_text = t.lua "return build:buffer():text()"
t.ok(build_text:find("\nready\n", 1, true), "the build kept its first line")
t.ok(build_text:find("\nbuild-done\n", 1, true), "the original job accepted input after the searches")

local function build(side)
  local dir = t.file(side .. "/app/.project", ""):match("^(.*)/%.project$")
  t.lua(([[
    local run = ned.compile.run { command = %q, cwd = %q }
    ned.spawn(function()
      run:wait()
      %s = run:buffer()
    end)
  ]]):format("echo " .. side, dir, side))
  wait_for(function() return t.lua("return " .. side .. " ~= nil") end, side)
end
build("east")
build("west")
t.eq(t.lua [[ return east == west ]], false)
t.ok(t.lua [[ return east:text():find("\neast\n", 1, true) ~= nil ]])
t.ok(t.lua [[ return west:text():find("\nwest\n", 1, true) ~= nil ]])

t.lua [[
  west.name = "\\[buffer.rename]"
  ned.view.current():set_buffer(west)
]]
t.keys "M-x compile.recompile RET"
wait_for(function()
  return t.echo() == "Compilation finished"
end, "the completion message after renaming the buffer")
t.open(t.file("west/app/file", ""))
t.lua [[ ned.spawn(function() west:kill() end) ]]
t.settle()
t.eq(t.lua [[ return ned.buffer.get("\\[buffer.rename]") == nil ]], true)
t.keys "M-x compile.recompile RET"
wait_for(function()
  return t.lua [[
    for _, b in ipairs(ned.buffer.list()) do
      if b.name:find("compile: app", 1, true) and b:text():find("\nwest\n", 1, true) then return true end
    end
  ]]
end, "recreating the closed output")

t.lua [[
  ned.opt.compile.rich = true
  local job = ned.compile.run { command = "printf '%s\\n' \"$TERM\"", profile = "dumb", buffer = "plain" }
  ned.spawn(function() plain_result = job:wait() end)
]]
wait_for(function() return t.lua "return plain_result ~= nil" end, "the plain job")
t.ok(t.buffer("plain"):find("\ndumb\n", 1, true), t.buffer("plain"))

t.lua [[
  local job = ned.compile.run { command = "echo test", cwd = ned.buffer.current().dir .. "/missing-directory", buffer = "failed" }
  ned.spawn(function() failed_result = job:wait() end)
]]
wait_for(function() return t.lua "return failed_result ~= nil" end, "the failed launch")
t.eq(t.lua "return failed_result.ok", false)
t.eq(t.lua "return failed_result.stopped", nil)

local log = t.file("logs/marker", ""):gsub("marker$", "build.txt")
t.lua [[
  first_build = ned.compile.run { buffer = "build", command = "echo first" }
  ned.spawn(function() first_done = first_build:wait() end)
]]
wait_for(function() return t.lua "return first_done ~= nil" end, "the first build")
t.lua(([[
  ned.window.current():set_buffer(first_build:buffer())
  ned.spawn(function() ned.command.run("file.write", { %q }) end)
]]):format(log))
t.settle()
t.lua [[
  notes = first_build:buffer()
  assert(notes.name == "build.txt")
  notes.read_only = false
  notes:insert(0, "my notes\n")
  second_build = ned.compile.run { buffer = "build", command = "echo second" }
  ned.spawn(function() second_done = second_build:wait() end)
]]
wait_for(function() return t.lua "return second_done ~= nil" end, "the second build")
t.ok(t.lua "return second_build:buffer() ~= notes")
t.eq(t.lua "return notes.modified", true)
t.ok(t.lua [[ return notes:text():find("my notes\n", 1, true) == 1 ]])
t.ok(t.buffer("build"):find("\nsecond\n", 1, true))

-- A marker walk can cache a root without loading its settings. Test both first visits.
for _, name in ipairs({ "new", "cached" }) do
  local project = t.file(name .. "/.project", ""):match("^(.*)/%.project$")
  local build_dir = t.file(name .. "/build/marker", ""):match("^(.*)/marker$")
  t.file(name .. "/.ned/project.toml", ('[env]\nBUILD_FROM = "%s"\n'):format(name))
  t.lua(([[
    local project, dir = %q, %q
    ned.opt.project.trusted_dirs = { project }
    ned.option.set("compile.environment", { "BUILD_KIND=test" }, { project = project })
    named_done = nil
    ned.spawn(function()
      if %q == "cached" then
        assert(ned.project.find_root(dir) == project)
        assert(ned.project.info(dir) == nil)
      end
      local run = ned.compile.run {
        command = 'echo "kind=$BUILD_KIND/$BUILD_FROM"', cwd = dir, buffer = "build-log",
      }
      named_done = run:wait()
    end)
  ]]):format(project, build_dir, name))
  wait_for(function() return t.lua "return named_done ~= nil" end, "the named build")
  t.ok(t.buffer("build-log"):find("\nkind=test/" .. name .. "\n", 1, true), t.buffer("build-log"))
end
