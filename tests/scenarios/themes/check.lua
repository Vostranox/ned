-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Theme checks accept a name or path and include unsaved edits to the visited file.
-- ext: api

local t = ned.test
t.scheme "ned-adv360"

local config = t.lua "return ned.dirs.config"
local dir = config .. "/themes"
t.mkdir(dir)
local path = dir .. "/mine.toml"
local f = assert(io.open(path, "w"))
f:write([[
[theme]
name = "mine"
kind = "dark"
inherits = "dracula"

[palette]
"bakground" = "#000000"
]])
f:close()
t.ext("api", "startup_idle")
t.settle()

local function check(target)
  t.lua(([[ ned.spawn(function() ned.command.run("theme.check", { %q }) end) ]]):format(target))
  t.settle()
end
local function messages()
  return t.buffer "Messages" or ""
end
local unknown = "themes/mine.toml:7: warning: `bakground` is no role, and nothing uses it"

check "dracula"
t.expect_echo_match "^Theme dracula: no problems$"

check "mine"
t.expect_echo_match "^Theme mine: 1 warning %(see Messages%)$"
t.ok(messages():find(unknown, 1, true), "the user's file, by the theme's name:\n" .. messages())

check "themes/mine.toml"
t.expect_echo_match "^Theme mine: 1 warning %(see Messages%)$"
local _, said = messages():gsub("`bakground` is no role", "")
t.eq(said, 2, "the file, by the path Messages names:\n" .. messages())

t.keys("C-x C-f " .. path .. " RET")
t.settle()
t.lua [[ local b = ned.buffer.current(); b:replace(#b:text(), #b:text(), '"bg" = "#12345"\n') ]]
t.keys "M-x theme.check RET"
t.settle()
t.ok(t.screen():find("default themes/mine.toml", 1, true), "the file as Messages names it:\n" .. t.screen())
t.keys "RET"
t.settle()
t.expect_echo_match "^Theme mine: 1 error, 1 warning %(see Messages%)$"
t.ok(messages():find("themes/mine.toml:8: error: palette `bg`: bad colour", 1, true),
  "the unsaved line:\n" .. messages())
