-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc, term

-- Compilations and async commands pass the command line to PowerShell intact.

local t = ned.test
t.scheme "ned-adv360"
if t.lua [[ return ned.os ]] ~= "windows" then
  print("compile-windows/powershell: PowerShell runs on Windows only")
  return
end
t.lua [[
  ned.opt.shell.program = "powershell"
  ned.env.set("NED_COMPILE_WINDOWS", "from ned.env.set")
]]
local dir = t.file("proj/README", "x\n"):match("^(.*)[/\\]README$")

local function compilation()
  for _, name in ipairs(t.lua [[ local n = {} for _, b in ipairs(ned.buffer.list()) do n[#n + 1] = b.name end return n ]]) do
    if name:find("^compile") then
      return t.buffer(name) or ""
    end
  end
  return ""
end

t.lua(([[ ned.compile.run { command = [=[Write-Output 'it''s one'; Write-Output "two  words"; Write-Output $env:NED_COMPILE_WINDOWS; Write-Output 'café 日本'; exit 4]=], cwd = %q } ]]):format(dir))
t.ok(t.proc.wait_idle(60000), "the compilation ends")
local text
for _ = 1, 200 do
  t.settle()
  text = compilation()
  if text:find("\nCompilation ", 1, true) then
    break
  end
  t.proc.wait_idle(20)
end
t.ok(text:find("it's one", 1, true), "a quoted word with a doubled quote: " .. text)
t.ok(text:find("two  words", 1, true), "a double-quoted word whole: " .. text)
t.ok(text:find("from ned.env.set", 1, true), "the job's environment: " .. text)
t.ok(text:find("\ncafé 日本", 1, true), "PowerShell writes UTF-8 to the compilation: " .. text)
t.ok(text:find("\nCompilation exited abnormally with code 4 at ", 1, true), "PowerShell's exit code: " .. text)

if t.term.engine() ~= "ghostty" then
  print("compile-windows/powershell: this build has no terminal engine")
  return
end
t.lua(([[ ned.spawn(function() ned.command.run("shell.async_run", { { command = "Write-Output ('async-' + 'ps'); Write-Output $env:NED_COMPILE_WINDOWS", cwd = %q } }) end) ]]):format(dir))
local name
for _ = 1, 500 do
  t.settle()
  name = t.lua [[ local term = ned.terminal.list()[1]; return term and term:buffer().name ]]
  if name then
    break
  end
  t.proc.wait_idle(20)
end
t.ok(name, "the async shell's terminal")
t.ok(t.term.wait_screen(name, "async-ps", 30000), "the async shell ran the line through PowerShell")
t.ok(t.term.wait_screen(name, "from ned.env.set", 30000), "with the job's environment")
