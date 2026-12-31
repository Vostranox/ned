-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The first file visit must resolve project settings and trust before launching a project server.
-- ext: proc

local t = ned.test
t.scheme "ned-adv360"

local function wait_for(ready, what)
  for _ = 1, 1000 do
    t.settle()
    local got = ready()
    if got then
      return got
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s\n%s"):format(what, t.screen(), t.buffer("Messages") or ""))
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

local function recorder(name)
  local log = t.file(name .. ".log", "")
  local path = t.file("bin/" .. name, ([[#!/bin/sh
{ printf 'argv:'; printf ' %%s' "$@"; printf '\n'; printf 'level=%%s\n' "$ENGINE_LEVEL"; } >> %q
exec cat > /dev/null
]]):format(log))
  t.proc.script(path)
  return path, log
end

local server, server_log = recorder("engine-lsp")
local _, clangd_log = recorder("clangd")
t.lua(([[ ned.opt.env.path_prepend = { %q } ]]):format(server:match("^(.*)/engine%-lsp$")))

local function served(name)
  return t.lua(([[ local s = ned.lsp.server(ned.buffer.get(%q)) return s and s.name ]]):format(name))
end

t.file("engine/.project", "")
t.file("engine/.ned/project.toml", ([[
name = "engine"

[env]
ENGINE_LEVEL = "14"

[lsp.c]
cmd = [%q, "--from-project"]
]]):format(server))
t.file("plain/.project", "")
t.file("plain/.ned/project.toml", 'name = "plain"\n')

t.lua [[ ned.lsp.enable(true) ]]
t.open(t.file("engine/main.c", "int main(void) { return 0; }\n"))
wait_for(function() return t.screen():find("Trust .ned/project.toml of engine? (M-y, M-n, M-v view)", 1, true) end,
  "the project's question")
t.keys "M-y"
wait_for(function() return served("main.c") == "engine-lsp" end, "the project's server")
wait_for(function() return read(server_log):find("level=[^\n]*\n") end, "the server's log")
t.eq(read(server_log), "argv: --from-project\nlevel=14\n")

t.open(t.file("plain/b.c", "int b;\n"))
wait_for(function() return served("b.c") == "clangd" end, "clangd for the plain project")
t.ok(not t.screen():find("wants to run", 1, true), t.screen())
wait_for(function() return t.screen():find("Trust .ned/project.toml of plain?", 1, true) end, "its question")
t.keys "M-n"
wait_for(function() return read(clangd_log):find("level=[^\n]*\n") end, "clangd's log")
t.ok(read(clangd_log):find("level=\n", 1, true), read(clangd_log))
t.lua [[ ned.lsp.enable(false) ]]

local later, log = recorder("later-lsp")
t.file("later/.project", "")
t.file("later/.ned/project.toml", ('name = "later"\n[lsp.c]\ncmd = [%q]\n'):format(later))
t.open(t.file("later/other.c", "int other;\n"))
wait_for(function() return t.screen():find("Trust .ned/project.toml of later?", 1, true) end, "the visit's question")
t.keys "C-g"
t.settle()
t.keys "M-x lsp.enable RET"
wait_for(function() return t.screen():find("later wants to run", 1, true) end, "the server's question")
t.eq(read(log), "", "the server waits for permission")
t.keys "M-y"
wait_for(function() return read(log) ~= "" end, "the trusted server starts")
t.lua [[ ned.lsp.enable(false) ]]
