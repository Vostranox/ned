-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A deferred trust decision must be resolved before project commands run.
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
  error(("timed out waiting for %s\n%s\n%s"):format(what, t.screen(), t.buffer("Messages") or ""))
end

local function compile(command)
  t.keys "M-x compile.project RET"
  t.settle()
  t.keys "C-a C-a"
  t.type(command)
  t.keys "RET"
  t.settle()
end

local function output(name, text)
  return (t.buffer("compile: " .. name) or ""):find(text, 1, true) ~= nil
end

local function project(dir, env)
  t.file(dir .. "/.project", "")
  t.file(dir .. "/.ned/project.toml", ("[env]\nLEVEL = %q\n"):format(env))
  local file = t.file(dir .. "/main.c", "int main;\n")
  t.open(file)
  local name = dir:match("[^/]+$")
  wait_for(function() return t.lua "local p = ned.project.info() return p and p.name" == name end, name)
  return file:match("^(.*)/main%.c$")
end

local function asks(text)
  wait_for(function() return t.screen():find(text, 1, true) end, "the question " .. text)
end

project("far", "1")
t.ok(not t.screen():find("untrusted setting", 1, true), "no lighter: " .. t.screen())
asks "Trust .ned/project.toml of far? (M-y, M-n, M-v view)"
t.keys "M-n"
compile "echo far=[$LEVEL]"
wait_for(function() return output("far", "far=[]") end, "the run with the defaults")
compile "echo again=[$LEVEL]"
wait_for(function() return output("far", "again=[]") end, "the second run, not asked")

local near = project("near", "2")
asks "Trust .ned/project.toml of near? (M-y, M-n, M-v view)"
t.keys "M-y"
compile "echo near=[$LEVEL]"
wait_for(function() return output("near", "near=[2]") end, "the run with the project's environment")
t.eq(t.lua(("return #ned.project.info(%q).untrusted"):format(near)), 0, "pinned")
compile "echo pinned=[$LEVEL]"
wait_for(function() return output("near", "pinned=[2]") end, "the second run, not asked")
t.file("near/.ned/project.toml", '[env]\nLEVEL = "3"\n')
t.open(t.file("near/other.c", "int other;\n"))
t.settle()
t.ok(not t.screen():find("trust?", 1, true), "the changed file asks nothing as it applies: " .. t.screen())
compile "echo changed=[$LEVEL]"
asks "near wants to run echo changed=[$LEVEL] with LEVEL=3: trust? (M-y, n, v view)"
t.keys "M-y"
wait_for(function() return output("near", "changed=[3]") end, "the run with the changed environment")

project("view", "4")
asks "Trust .ned/project.toml of view? (M-y, M-n, M-v view)"
t.keys "C-g"
compile "echo view=[$LEVEL]"
asks "view wants to run echo view=[$LEVEL] with LEVEL=4: trust? (M-y, n, v view)"
t.eq(t.buffer("compile: view"), nil, "nothing runs before the answer")
t.keys "v"
wait_for(function() return t.buffer("project trust: view") ~= nil end, "the review")
t.ok(t.buffer("project trust: view"):find('LEVEL = "4"', 1, true), t.buffer("project trust: view"))
t.eq(t.buffer("compile: view"), nil, "nothing ran")

local mine = t.file("mine/.keep", ""):match("^(.*)/%.keep$")
t.lua(([[ ned.opt.project.trusted_dirs = { %q } ]]):format(mine))
project("mine/tool", "5")
compile "echo mine=[$LEVEL]"
wait_for(function() return output("tool", "mine=[5]") end, "the trusted directory's run")
t.ok(not t.screen():find("trust?", 1, true), "never asked: " .. t.screen())

local queued = project("queued", "6")
asks "Trust .ned/project.toml of queued? (M-y, M-n, M-v view)"
t.keys "C-g"
t.lua(([[
  ned.compile.run { command = "true", cwd = %q, terminal = true }
  ned.compile.run { command = "echo queued=[$LEVEL]", cwd = %q, buffer = "compile: queued" }
]]):format(near, queued))
asks "queued wants to run echo queued=[$LEVEL] with LEVEL=6: trust? (M-y, n, v view)"
t.eq(t.buffer("compile: queued"), nil, "the queued compilation waits for trust")
t.keys "M-y"
wait_for(function() return output("queued", "queued=[6]") end, "the queued run with the trusted environment")

local work = project("shell", "7")
asks "Trust .ned/project.toml of shell?"
t.keys "C-g"
t.settle()
local listing = t.lua(("return ned.dir.open(%q).name"):format(work))
t.settle()
local at = assert(t.buffer(listing):find(" main.c\n", 1, true))
t.lua(("ned.view.current():set_selections({ %d })"):format(at))
t.keys "M-x dir.async_shell_command RET"
t.type "echo *"
t.keys "RET"
asks "with LEVEL=7: trust?"
t.eq(t.proc.run("mv", work .. "/main.c", work .. "/saved").code, 0)
t.file("shell/main.c", "replacement")
t.keys "n"
wait_for(function()
  return (t.buffer("Messages") or ""):find("this is no longer the entry you confirmed", 1, true)
end, "the changed selection after the trust answer")
