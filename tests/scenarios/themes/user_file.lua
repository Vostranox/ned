-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Theme files reload on changes and retain the last working theme when a file becomes invalid.
-- ext: api

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.prompt.layout = "list" ]]

local config = t.lua "return ned.dirs.config"
local dir = config .. "/themes"
t.mkdir(dir)
local function write(name, text)
  local f = assert(io.open(dir .. "/" .. name, "w"))
  f:write(text)
  f:close()
  return dir .. "/" .. name
end
local function bound()
  return t.lua "return ned.theme.current()"
end
local function bg()
  return t.lua [[ return ned.face.get("default").bg ]]
end

local base = write("dusk.toml", [[
[theme]
name = "dusk"
kind = "dark"
inherits = "nord"

[palette]
"bg" = "#202840"
]])
local path = write("mine.toml", [[
[theme]
name = "mine"
kind = "dark"
inherits = "dusk"

[palette]
"fg" = "#e0e0e0"
]])
t.ext("api", "startup_idle")
t.settle()
local listed = t.lua "return table.concat(ned.theme.list(), ' ')"
t.ok(listed:find("mine", 1, true) and listed:find("dusk", 1, true), "found and listed: " .. listed)

t.keys "M-x theme.select RET"
t.settle()
t.type "mine"
t.settle()
t.ok(t.screen():find("themes/mine.toml", 1, true), "where it comes from:\n" .. t.screen())
t.keys "RET"
t.settle()
t.eq(bound(), "mine", "selected")
t.eq(bg(), "#202840", "dusk's background, inherited")
t.eq(t.lua [[ return ned.face.get("default").fg ]], "#e0e0e0", "its own text")
t.eq(t.lua [[ return ned.face.get("syntax-string").fg ]], "#a3be8c", "nord's strings, two parents up")

write("late.toml", [[
[theme]
name = "late"
kind = "dark"
inherits = "nord"
]])
t.keys "M-x theme.select RET"
t.settle()
t.type "late"
t.settle()
t.ok(t.screen():find("themes/late.toml", 1, true), "new theme in the first list after installation")
t.keys "C-g"

local aside = dir .. ".unavailable"
assert(os.rename(dir, aside))
local obstruction = assert(io.open(dir, "w"))
obstruction:close()
t.keys "M-x theme.select RET"
t.settle()
t.type "mine"
t.settle()
t.ok(t.screen():find("themes/mine.toml", 1, true), "cached theme is still offered")
t.keys "C-g"
assert(os.remove(dir))
assert(os.rename(aside, dir))

t.keys("C-x C-f " .. path .. " RET")
t.settle()
t.lua [[ local b = ned.buffer.current(); local s = b:text(); local at = s:find('"fg"', 1, true)
  b:replace(at - 1, #s, '"fg" = "#e0e0e0"\n"bg" = "#102030"\n') ]]
t.keys "C-x C-s"
t.settle()
t.eq(bound(), "mine")
t.eq(bg(), "#102030", "reloaded when saved")

t.lua [[ local b = ned.buffer.current(); local s = b:text(); local at = s:find('"bg"', 1, true)
  b:replace(at - 1, #s, '"bg" = "#10203"\n') ]]
t.keys "C-x C-s"
t.settle()
t.eq(bg(), "#102030", "the bound theme kept")
local messages = t.buffer "Messages" or ""
t.ok(messages:find("themes/mine.toml:8: error: palette `bg`: bad colour", 1, true), "named with its line:\n" .. messages)

write("dusk.toml", [[
[theme]
name = "dusk"
kind = "light"
inherits = "nord"

[palette]
"bg" = "#fafafa"
]])
t.ext("watch", "inject", base, "modified")
t.advance(600)
t.settle()
t.eq(t.lua [[ local k; for _, n in ipairs(ned.theme.list()) do if n == "dusk" then k = n end end; return k ]], "dusk")
t.keys "M-x theme.select RET"
t.settle()
t.type "dusk"
t.keys "RET"
t.settle()
t.eq(bg(), "#fafafa", "the changed file, read again")

local nord = write("nord.toml", [[
[theme]
name = "nord"
kind = "dark"
inherits = "nord"

[palette]
"bg" = "#000000"
]])
t.ext("watch", "inject", nord, "created")
t.advance(600)
t.settle()
t.keys "M-x theme.select RET"
t.settle()
t.type "nord"
t.keys "RET"
t.settle()
t.eq(bg(), "#000000", "the user's nord")
t.eq(t.lua [[ return ned.face.get("syntax-string").fg ]], "#a3be8c", "over the bundled nord")
messages = t.buffer "Messages" or ""
local _, said = messages:gsub("shadows the built%-in one", "")
t.eq(said, 1, "said once:\n" .. messages)

t.lua [[ ned.theme.define("dusk", { kind = "dark", inherits = "nord" }) ]]
t.keys "M-x theme.select RET"
t.settle()
t.type "dusk"
t.settle()
t.ok(not t.screen():find("themes/dusk.toml", 1, true), "the file is not credited:\n" .. t.screen())
t.ok(t.screen():find("defined", 1, true), "the Lua definition:\n" .. t.screen())
t.keys "C-g"

-- Both Gruber variants use the inherited function role. A face can override just calls.
for _, parent in ipairs { "gruber-material-dark-intense", "gruber-material-dark" } do
  t.lua(([[ ned.opt.ui.theme = %q ]]):format(parent))
  t.settle()
  t.eq(t.lua [[ return ned.face.get("syntax-function-call").fg ]], "#96a6c8", parent)
  local name = "plain-" .. parent
  local child = write(name .. ".toml", ([[
[theme]
name = "%s"
inherits = "%s"

[palette]
"function" = "#c8c8d5"
]]):format(name, parent))
  t.ext("watch", "inject", child, "created")
  t.advance(600)
  t.settle()
  t.lua(([[ ned.opt.ui.theme = %q ]]):format(name))
  t.settle()
  t.eq(bound(), name)
  for _, face in ipairs { "syntax-function-call", "syntax-function-name" } do
    t.eq(t.lua(([[ return ned.face.get(%q).fg ]]):format(face)), "#c8c8d5", name .. " " .. face)
  end
end
t.lua [[
  ned.theme.define("plain-calls", { inherits = "gruber-material-dark",
    faces = { ["syntax-function-call"] = { fg = "fg" } } })
  ned.opt.ui.theme = "plain-calls"
]]
t.settle()
t.eq(bound(), "plain-calls")
t.eq(t.lua [[ return ned.face.get("syntax-function-call").fg ]], "#c8c8d5")
t.eq(t.lua [[ return ned.face.get("syntax-function-name").fg ]], "#96a6c8")
