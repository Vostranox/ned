-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- Environment changes reach subsequent children. Secret values stay out of prompts and history.

local t = ned.test
t.area_keys()
local windows = t.lua [[ return ned.os ]] == "windows"

local bad = windows and 'bad"dir' or "bad:dir"
for _, name in ipairs { "env.path_prepend", "env.path_append" } do
  t.lua(([[assert(not pcall(ned.option.set, %q, {"ok", %q}))]]):format(name, bad))
  t.eq(t.lua(("return #ned.option.get(%q)"):format(name)), 0)
end

local function mx(command)
  t.keys "M-x"
  t.type(command)
  t.keys "RET"
  t.settle()
end

local function child()
  local done
  if windows then
    done = t.proc.run("cmd.exe", "/D", "/C", "set NED_ENVSET")
  else
    done = t.proc.run("sh", "-c", "env | grep '^NED_ENVSET' | LC_ALL=C sort")
  end
  local lines = {}
  for line in done.stdout:gmatch("[^\r\n]+") do
    if line:find("^NED_ENVSET") then
      lines[#lines + 1] = line
    end
  end
  return table.concat(lines, "\n")
end

local function get(name)
  return t.lua(([[ return ned.env.get(%q) ]]):format(name))
end

mx "env.set"
t.type "NED_ENVSET_A"
t.keys "M-RET"
t.settle()
t.type "first value"
t.keys "RET"
t.settle()
t.eq(child(), "NED_ENVSET_A=first value", "a child started afterwards gets it")
t.eq(get("NED_ENVSET_A"), "first value", "ned.env.get")
t.expect_echo "NED_ENVSET_A=first value (was not set) for programs started from now on"

mx "env.set"
t.type "NED_ENVSET_A"
t.keys "RET"
t.settle()
t.type ", more"
t.keys "RET"
t.settle()
t.eq(child(), "NED_ENVSET_A=first value, more", "the value prompt starts from the current value")
t.expect_echo "NED_ENVSET_A=first value, more (was first value) for programs started from now on"

mx "lookup.env"
t.type "NED_ENVSET_A"
t.keys "RET"
t.settle()
t.eq(t.lua "return ned.kill.get()", "first value, more", "lookup.env shows the value set")

t.lua [[ ned.env.set("NED_LOOKUP_SECRET", "sensitive marker") ]]
local layout = t.lua [[ return ned.opt.prompt.layout ]]
t.lua [[ ned.opt.prompt.layout = "list" ]]
mx "env.set"
t.type "NED_LOOKUP_SECRET"
t.settle()
local choices = t.buffer("completions")
t.ok(choices:find("NED_LOOKUP_SECRET%s+%(hidden%)") and not choices:find("sensitive marker", 1, true), choices)
t.keys "C-g"
t.lua(("ned.opt.prompt.layout = %q"):format(layout))
mx "lookup.env"
t.type "NED_LOOKUP_SECRET"
t.settle()
t.ok(not t.screen():find("sensitive marker", 1, true), "private values stay out of the list")
t.keys "RET"
t.settle()
t.expect_echo "NED_LOOKUP_SECRET=(hidden)"
t.eq(t.lua "return ned.kill.get()", "sensitive marker", "the chosen value can still be pasted")

mx "env.set"
t.type "NED_ENVSET_B"
t.keys "M-RET"
t.settle()
t.keys "RET"
t.settle()
t.keys "n"
t.settle()
t.eq(get("NED_ENVSET_B"), "", "n: set to the empty string")
mx "env.set"
t.type "NED_ENVSET_B"
t.keys "RET"
t.settle()
t.keys "RET"
t.settle()
t.keys "y"
t.settle()
t.eq(get("NED_ENVSET_B"), nil, "y: unset")
t.eq(child(), "NED_ENVSET_A=first value, more", "the child does not get it")

t.lua [[ ned.env.set("NED_ENVSET_C", "from the start") ]]
t.eq(get("NED_ENVSET_C"), "from the start")
mx "env.unset"
t.type "NED_ENVSET_C"
t.keys "RET"
t.settle()
t.eq(get("NED_ENVSET_C"), nil, "env.unset removes it")
t.eq(child(), "NED_ENVSET_A=first value, more", "and the child does not get it")
t.expect_echo "NED_ENVSET_C unset (was from the start) for programs started from now on"

local ok, err = t.config [[
  ned.opt.env.vars = { NED_ENVSET_D = "from init.lua", NED_ENVSET_A = false }
]]
t.ok(ok, err)
t.eq(child(), "NED_ENVSET_D=from init.lua", "init.lua's env.vars: set, and false removes (the latest change wins)")

t.lua [[ ned.opt.env.vars = { NED_ENVSET_D = "live", NED_ENVSET_E = "e" } ]]
t.eq(child(), "NED_ENVSET_D=live\nNED_ENVSET_E=e", "a live change")
t.lua [[ ned.env.set("NED_ENVSET_E", "session") ]]
t.lua [[ ned.opt.env.vars = { NED_ENVSET_D = "live again", NED_ENVSET_E = "e" } ]]
t.eq(child(), "NED_ENVSET_D=live again\nNED_ENVSET_E=session", "an unchanged name keeps the session's value")
t.lua [[ ned.opt.env.vars = { NED_ENVSET_E = "e" } ]]
t.eq(get("NED_ENVSET_D"), nil, "out of the option: gone")
t.eq(get("NED_ENVSET_E"), "session", "the session's setting stays")
t.lua [[ ned.opt.env.vars = {} ]]
t.eq(get("NED_ENVSET_E"), nil, "taken out of the option later: the option's change wins")

ok, err = t.config [[
  ned.opt.env.vars = { NED_ENVSET_F = "info" }
]]
t.ok(ok, err)
mx "env.set"
t.type "NED_ENVSET_F"
t.keys "RET"
t.settle()
t.keys "C-a C-k"
t.type "debug"
t.keys "RET"
t.settle()
t.eq(child(), "NED_ENVSET_F=debug", "env.set over env.vars")
t.keys "M-x settings.reload RET"
t.settle()
t.eq(child(), "NED_ENVSET_F=debug", "settings.reload keeps the session's env.set")
t.lua [[ ned.opt.env.vars = {} ]]
t.lua [[ ned.env.unset("NED_ENVSET_F") ]]

mx "env.set"
t.type "INSIDE_NED"
t.keys "RET"
t.settle()
t.keys "C-a C-k"
t.type "mine"
t.keys "RET"
t.settle()
local echo = t.echo() or ""
t.ok(echo:find("; ned sets INSIDE_NED for its programs itself, so they keep ", 1, true), echo)
t.ok(not get("INSIDE_NED"):find("mine", 1, true), "programs keep ned's own value")

local sep = windows and ";" or ":"
local dir = windows and [[C:\ned-envset-bin]] or "/ned-envset-bin"
local first = windows and [[C:\ned-envset-first]] or "/ned-envset-first"
t.lua(([[ ned.opt.env.vars = { PATH = %q } ]]):format(dir .. sep .. (get("PATH") or "")))
t.lua(([[ ned.opt.env.path_prepend = { %q } ]]):format(first))
local function slashes(path)
  return windows and path:gsub("\\", "/") or path
end
local prefix = slashes(first .. sep .. dir .. sep)
local path = get("PATH")
t.ok(slashes(path):sub(1, #prefix) == prefix, "env.path_prepend leads env.vars' PATH: " .. path)
if windows then
  local done = t.proc.run("cmd.exe", "/D", "/C", "echo %Path%")
  t.ok(slashes(done.stdout):find(prefix, 1, true), "cmd's Path: " .. done.stdout)
  t.lua [[ ned.opt.env.vars = { path = "C:\\Windows\\system32" } ]]
  t.lua [[ ned.opt.env.path_prepend = {} ]]
  done = t.proc.run("cmd.exe", "/D", "/C", "set Path")
  -- Git can prepend its own usr/bin on Windows.
  local got = done.stdout:match("Path=([^\r\n]*)") or ""
  t.ok(got:sub(-#[[C:\Windows\system32]]) == [[C:\Windows\system32]] and not got:find(dir, 1, true),
    "a name of another case sets Path, one variable: " .. done.stdout)
  local _, paths = done.stdout:gsub("\n[Pp][Aa][Tt][Hh]=", "")
  t.eq(paths + (done.stdout:find("^[Pp][Aa][Tt][Hh]=") and 1 or 0), 1, "one Path: " .. done.stdout)
end
t.lua [[ ned.opt.env.path_prepend = {} ]]
t.lua [[ ned.opt.env.vars = {} ]]

t.lua [[ ned.env.set("NED_ENVSET_TOKEN", "old-token-value") ]]
mx "env.set"
t.type "NED_ENVSET_TOKEN"
t.keys "RET"
t.settle()
t.ok(not t.screen():find("old-token-value", 1, true), "the existing value stays hidden")
t.keys "C-g"
t.settle()
t.eq(get("NED_ENVSET_TOKEN"), "old-token-value", "cancelling retains the secret")
mx "env.set"
t.type "NED_ENVSET_TOKEN"
t.keys "RET"
t.settle()
t.type "new-token-value"
t.settle()
t.ok(not t.screen():find("new-token-value", 1, true), "typed value stays hidden")
t.keys "RET"
t.settle()
t.eq(get("NED_ENVSET_TOKEN"), "new-token-value")
t.ok(not t.lua [[ return table.concat(ned.history.get("minibuffer"), " "):find("new-token-value",1,true) ~= nil ]],
  "value history excludes secrets")

t.lua [[ ned.env.set("NED_ENVSET_PASSPHRASE", "old-phrase") ]]
mx "env.set"
t.type "NED_ENVSET_PASSPHRASE"
t.keys "RET"
t.settle()
t.type "new-phrase"
t.settle()
t.ok(not t.screen():find("old-phrase", 1, true) and not t.screen():find("new-phrase", 1, true), t.screen())
t.keys "RET"
t.settle()
t.eq(get("NED_ENVSET_PASSPHRASE"), "new-phrase")
local messages = t.buffer("Messages") or ""
t.ok(not messages:find("old-phrase", 1, true), "the echo hides the previous value")
t.ok(not messages:find("new-phrase", 1, true), "the echo hides the new value")
mx "env.set"
t.type "NED_ENVSET_URL"
t.keys "M-RET"
t.settle()
t.type "https://user:plain-value@example.org"
t.keys "RET"
t.settle()
t.eq(get("NED_ENVSET_URL"), "https://user:plain-value@example.org")
local kept = t.lua [[ return table.concat(ned.history.get("minibuffer"), " ") ]]
t.ok(not kept:find("phrase", 1, true) and not kept:find("plain-value", 1, true), "no value is kept: " .. kept)

mx "env.set"
t.type "TERM"
t.keys "RET"
t.settle()
t.keys "C-a C-k"
t.type "term-test"
t.keys "RET"
t.settle()
t.expect_echo_match "helper jobs"
