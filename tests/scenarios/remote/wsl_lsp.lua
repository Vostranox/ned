-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A WSL language server runs in the distribution and resolves both share paths and /wsl: names.
-- ext: proc

local t = ned.test
t.scheme "ned-adv360"
local distro = os.getenv("NED_TEST_WSL_DISTRO")
if t.lua [[ return ned.os ]] ~= "windows" or not distro or distro == "" then
  print("remote/wsl_lsp: needs Windows and NED_TEST_WSL_DISTRO")
  return
end
t.resize(120, 34)

local function wsl(line)
  return t.proc.run("wsl.exe", "-d", distro, "--exec", "/bin/sh", "-c", line)
end

if wsl("command -v clangd").code ~= 0 then
  print("remote/wsl_lsp: no clangd in " .. distro)
  return
end
local home = wsl("printf %s \"$HOME\"").stdout
local project = home .. "/ned-test-lsp"
local name = "/wsl:" .. distro .. ":" .. project

-- The wall clock in seconds, to a hundredth (`cmd`'s `%time%`: Windows has no `date +%s%N`).
local function now()
  local h, m, s, cs = t.proc.run("cmd.exe", "/c", "echo %time%").stdout:match("(%d+):(%d+):(%d+)[.,](%d+)")
  return tonumber(h) * 3600 + tonumber(m) * 60 + tonumber(s) + tonumber(cs) / 100
end

local function server_log()
  return t.lua [[
    local s = ned.lsp.server(ned.buffer.current())
    if not s then return "(no server)" end
    local b = ned.lsp.log(s.name)
    return b:text(0, b:len())
  ]] or ""
end

-- Use ping for the delay because Windows has no sleep command.
local function wait_for(ready, what, tries)
  for _ = 1, tries or 240 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("ping.exe", "-n", "1", "-w", "250", "192.0.2.1")
  end
  error("timed out waiting for " .. what .. "\n" .. t.screen() .. "\n" .. (t.buffer("Messages") or "") .. "\n"
    .. server_log())
end

local function current()
  return t.lua "return ned.buffer.current().path" or ""
end

local function running()
  return t.lua [[ local s = ned.lsp.server(ned.buffer.current()); return s ~= nil and s.status == "running" ]]
end

local function diagnostics()
  return t.lua [[
    local out = {}
    for _, d in ipairs(ned.lsp.diagnostics.get(ned.buffer.current())) do out[#out + 1] = d.message end
    return table.concat(out, "\n")
  ]] or ""
end

local function point(line, col)
  t.lua(([[ local v = ned.view.current(); v:set_selections({ v.buffer:pos { line = %d, col = %d } }) ]])
    :format(line, col))
end

local files = {
  ["compile_commands.json"] = ([[
[
  {"directory": "%s", "file": "%s/main.cpp", "arguments": ["clang++", "-std=c++17", "-c", "main.cpp"]},
  {"directory": "%s", "file": "%s/util.cpp", "arguments": ["clang++", "-std=c++17", "-c", "util.cpp"]}
]
]]):format(project, project, project, project),
  ["util.h"] = "int helper(int value);\n",
  ["util.cpp"] = '#include "util.h"\n\nint helper(int value) { return value * 2; }\n',
  ["main.cpp"] = '#include "util.h"\n\nint main() {\n  int x = helper(1);\n  return undefined_name + x;\n}\n',
}
local script = { "rm -rf " .. project, "mkdir -p " .. project }
for file, text in pairs(files) do
  script[#script + 1] = ("cat > %s/%s <<'NED_EOF'\n%sNED_EOF"):format(project, file, text)
end
t.eq(wsl(table.concat(script, "\n")).code, 0, "the project in the distribution")

local timings = ""
local ok, err = pcall(function()
  t.lua [[ ned.lsp.enable(true) ]]
  t.lua [[ ned.option.set("lsp.diagnostics", true) ]]
  local opened = now()
  t.open(name .. "/main.cpp")
  wait_for(function()
    return current() == name .. "/main.cpp"
  end, "main.cpp")
  local loaded = now()
  wait_for(running, "the server")
  local started = now()
  local root = t.lua [[ return ned.lsp.server(ned.buffer.current()).root ]]
  t.eq(root, name, "the server's root is the project's /wsl: name")
  local ps = wsl("ps -eo pid=,comm=,args=").stdout
  t.ok(ps:find("clangd", 1, true), "clangd runs inside " .. distro .. "\n" .. ps .. "\n" .. server_log())
  wait_for(function()
    return diagnostics():find("undefined_name", 1, true) ~= nil
  end, "clangd's diagnostics on the WSL buffer")
  local diagnosed = now()
  timings = ("file shown %.2f s after the visit, server running %.2f s, first diagnostics %.2f s"):format(
    loaded - opened, started - opened, diagnosed - opened)
  print("remote/wsl_lsp: " .. timings)

  point(4, 12)
  t.keys "M-x"
  t.type "lsp.hover"
  t.keys "RET"
  wait_for(function()
    return (t.buffer("hover") or ""):find("helper", 1, true) ~= nil
  end, "clangd's hover")
  t.keys "C-g"

  t.lua [[ ned.buffer.current():insert({ line = 5, col = 1 }, "  hel\n") ]]
  point(5, 6)
  t.keys "t C-f"
  wait_for(function()
    return (t.buffer("completion-popup") or ""):find("helper", 1, true) ~= nil
  end, "clangd's completion")
  t.keys "C-g ESC"
  t.lua [[ local b = ned.buffer.current(); b:delete(b:pos { line = 5, col = 1 }, b:pos { line = 6, col = 1 }) ]]
  t.lua [[ ned.spawn(function() ned.buffer.current():save() end) ]]
  wait_for(function()
    return not t.lua "return ned.buffer.current().modified"
  end, "the save")

  point(4, 12)
  t.keys "M-."
  wait_for(function()
    local at = current()
    return at == name .. "/util.cpp" or at == name .. "/util.h"
  end, "M-. opens the definition's file by its /wsl: name")
  timings = timings .. ", M-. opened " .. current()
  print("remote/wsl_lsp: M-. opened " .. current())

  if wsl("command -v gopls").code ~= 0 then
    t.eq(wsl("printf 'package main\\n' > " .. project .. "/main.go").code, 0)
    t.open(name .. "/main.go")
    local said = "[lsp] No language server for go in WSL " .. distro .. ": gopls is not installed there"
    wait_for(function()
      return (t.buffer("Messages") or ""):find(said, 1, true) ~= nil
    end, "the missing gopls said")
    t.ok(t.screen():find("\u{ea86}", 1, true), "the bar's mark says it too\n" .. t.screen())
  end

  t.lua [[ ned.spawn(function()
    for _, b in ipairs(ned.buffer.list()) do if b.path and b.path:find("/wsl:", 1, true) then b:kill() end end
  end) ]]
  t.settle()
  t.keys "C-x C-f"
  t.type(([[\\wsl.localhost\%s%s\main.cpp]]):format(distro, project:gsub("/", "\\")))
  t.keys "RET"
  wait_for(function()
    return current() == name .. "/main.cpp"
  end, "main.cpp through \\\\wsl.localhost\\")
  wait_for(running, "the server through the share's name")
  wait_for(function()
    return diagnostics():find("undefined_name", 1, true) ~= nil
  end, "the diagnostics through the share's name")
end)
t.lua [[ ned.lsp.enable(false) ]]
t.settle()
wsl("rm -rf " .. project)
if not ok then
  error(err)
end
