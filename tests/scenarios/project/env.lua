-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Trusted project commands and environment settings apply only to processes in that project.
-- ext: proc

local t = ned.test
t.scheme "ned-adv360"
t.proc.posix_shell()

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
    return ""
  end
  local s = f:read("a")
  f:close()
  return s
end

local function has(text, want)
  t.ok(text:find(want, 1, true), ("no %q in\n%s"):format(want, text))
end

local function recorder(name, body)
  local log = t.file(name .. ".log", "")
  local path = t.file("bin/" .. name, ([[#!/bin/sh
{ printf 'argv:'; printf ' %%s' "$@"; printf '\n'; printf 'level=%%s\n' "$ENGINE_LEVEL"; } >> %q
%s
]]):format(log, body))
  t.proc.script(path)
  return path, log
end

local server, server_log = recorder("engine-lsp", "exec cat > /dev/null")
local _, clangd_log = recorder("clangd", "exec cat > /dev/null")
local check, check_log = recorder("engine-check", 'cat > /dev/null; echo "-:1:1: warning: level $ENGINE_LEVEL"')
local term, term_log = recorder("engine-term", "")
local bin = server:match("^(.*)/engine%-lsp$")
t.lua(([[ ned.opt.env.path_prepend = { %q } ]]):format(bin))

local toml = [[
name = "engine"

[env]
ENGINE_LEVEL = "14"
BOTH = "project"

[lsp.c]
cmd = [%q, "--from-project"]

[checker.c]
cmd = [%q, "-"]
]]
t.file("engine/.project", "")
t.file("engine/.ned/project.toml", toml:format(server, check))
local main = t.file("engine/main.c", "int main(void) { return 0; }\n")
local root = main:match("^(.*)/main%.c$")
t.open(main)
wait_for(function() return t.screen():find("Trust .ned/project.toml of engine? (M-y, M-n, M-v view)", 1, true) end,
  "the project's question")
t.keys "M-v"
wait_for(function() return t.buffer("project trust: engine") ~= nil end, "the review")
local review = t.buffer("project trust: engine")
t.ok(review:find("[env] reaches every process ned starts in the project", 1, true), review)
t.keys "M-x project.trust RET"
t.expect_echo "Trusted the settings of engine (lsp.c, checker.c, env)"

t.lua(([[
  ned.opt.compile.environment = { "BOTH=option" }
  ned.compile.run { command = 'echo "level=$ENGINE_LEVEL both=$BOTH"', cwd = %q }
]]):format(root))
wait_for(function() return (t.buffer("compile: engine") or ""):find("level=14 both=option", 1, true) end,
  "the compilation's environment")

t.lua(([[ ned.terminal.open { cmd = { %q }, cwd = %q, placement = "hidden" } ]]):format(term, root))
wait_for(function() return read(term_log):find("level=14", 1, true) end, "the terminal's environment")

t.lua [[ ned.option.set("lsp.diagnostics", true) ]]
wait_for(function() return read(check_log):find("level=[^\n]*\n") end, "the project's checker")
has(read(check_log), "argv: -\nlevel=14\n")
wait_for(function()
  return t.lua [[ local d = ned.lsp.diagnostics.get(ned.buffer.get("main.c")) return d[1] and d[1].message ]] == "level 14"
end, "the checker's diagnostic")
t.lua [[ ned.option.set("lsp.diagnostics", false) ]]

t.lua [[ ned.lsp.enable(true) ]]
wait_for(function() return read(server_log):find("level=[^\n]*\n") end, "the project's server")
has(read(server_log), "argv: --from-project\nlevel=14\n")
t.eq(read(clangd_log), "", "not clangd")

t.file("other/.project", "")
t.open(t.file("other/b.c", "int b;\n"))
wait_for(function() return read(clangd_log):find("level=[^\n]*\n") end, "clangd for the other project")
has(read(clangd_log), "argv: --header-insertion=never --completion-style=detailed\nlevel=\n")

t.lua [[ ned.lsp.enable(false) ]]
t.file("engine/.ned/project.toml", toml:format(server, check):gsub("--from%-project", "--changed"))
t.open(t.file("engine/util.c", "int util;\n"))
wait_for(function() return t.lua(("return #ned.project.info(%q).untrusted"):format(root)) == 3 end,
  "the changed settings read")
t.ok(not t.screen():find("trust?", 1, true), "no question as the file is read: " .. t.screen())
t.keys "M-x compile.project RET"
t.settle()
t.keys "C-a C-a"
t.type 'echo "level=[$ENGINE_LEVEL] both=$BOTH"'
t.keys "RET"
wait_for(function() return t.screen():find("engine wants to run echo", 1, true) end,
  "the question about the change, at the compilation")
t.keys "n"
wait_for(function() return (t.buffer("compile: engine") or ""):find("level=[] both=option", 1, true) end,
  "the compilation without the project's environment")
t.lua [[ ned.lsp.enable(true) ]]
wait_for(function()
  return t.lua [[ local s = ned.lsp.server(ned.buffer.get("util.c")) return s and s.name ]] == "clangd"
end, "clangd for engine now")
t.ok(not read(server_log):find("--changed", 1, true), "the changed server does not start")
t.lua [[ ned.lsp.enable(false) ]]

t.file("script/.project", "")
t.proc.script(t.file("script/tools/check", [[#!/bin/sh
test -f src/main.lua || exit 2
cat > /dev/null
echo "-:1:1: warning: checked from root"
]]))
t.file("script/.ned/project.toml", [[
[checker.lua]
cmd = ["./tools/check", "-"]
dir = "root"
]])
t.open(t.file("script/src/main.lua", "return 1\n"))
wait_for(function() return t.screen():find("Trust .ned/project.toml of script?", 1, true) end, "project trust")
t.keys "C-g"
t.settle()
t.lua [[ ned.opt.lsp.diagnostics = true ]]
wait_for(function() return t.screen():find("script wants to run", 1, true) end, "the checker question")
t.keys "M-y"
wait_for(function()
  return t.lua [[ local d = ned.lsp.diagnostics.get(ned.buffer.get("main.lua"))
                  return #d == 1 and d[1].message == "checked from root" ]]
end, "the project's only checker")
