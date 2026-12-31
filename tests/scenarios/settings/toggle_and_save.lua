-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A changed setting stays marked until it is saved or reset.

local t = ned.test
t.scheme "ned-adv360"
-- The full menu needs 30 rows for the golden.
t.resize(80, 30)

local function settings_menu(keys)
  t.keys "M-x"
  t.type "settings.menu"
  t.keys "RET"
  if keys then
    t.keys(keys)
  end
end

local function settings()
  t.lua [[ ned.spawn(function() saved = ned.fs.read(ned.dirs.config .. "/settings.toml") end) ]]
  t.settle()
  return t.lua "return saved"
end

settings_menu()
t.ok(t.screen():find("w  decorations on", 1, true), t.screen())
t.keys "C-s"
t.type "decorations"
t.keys "ESC"
t.ok(t.buffer("menu"):find("frame.decorations = false", 1, true), t.buffer("menu"))
t.keys "RET"
t.eq(t.lua "return ned.option.get('frame.decorations')", false, "the toggle applied")
t.ok(t.screen():find("w  decorations off *", 1, true), t.screen())
t.ok(t.screen():find("S  save (1 unsaved *)", 1, true), t.screen())
t.expect_screen "toggled"

t.keys "S"
t.ok(t.screen():find("Save settings? (y or n)", 1, true), t.screen())
t.keys "y"
t.expect_echo_match "^Saved 1 setting to .*settings%.toml$"
local text = settings()
t.ok(text:find("[frame]\ndecorations = false\n", 1, true), text)
t.ok(t.screen():find("w  decorations off[^*\n]*\n"), t.screen())
t.ok(t.screen():find("S  save\n", 1, true), t.screen())

t.keys "w S y"
t.eq(t.lua "return ned.option.get('frame.decorations')", true)
text = settings()
t.ok(not text:find("decorations", 1, true), text)
t.keys "S"
t.expect_echo "No unsaved settings"
t.keys "C-g"

settings_menu("v o")
t.type "80"
t.keys "RET C-g C-g"
t.lua [[ ned.opt.frame.opacity = 75 ]]
t.keys "M-x settings.save RET y"
t.settle()
text = settings()
t.ok(text:find("opacity = 80", 1, true), text)
t.eq(t.lua "return ned.opt.frame.opacity", 75, "the session keeps its override")
t.lua [[ ned.opt.frame.opacity = 70 ]]
settings_menu("w S y")
t.expect_echo_match "^Saved 1 setting to .*settings%.toml$"
text = settings()
t.ok(text:find("opacity = 80", 1, true) and text:find("decorations = false", 1, true), text)
t.keys "C-g"

-- Choosing inline overrides the built-in floating pickers, even on the first change.
for _, key in ipairs { "I", "L", "I" } do
  settings_menu("c " .. key .. " C-g S y")
  t.settle()
  text = settings()
  local layout = key == "I" and "inline" or "list"
  t.ok(text:find('layout = "' .. layout .. '"', 1, true), text)
  t.keys "C-g"
end
settings_menu("R y")
t.eq(t.lua "return ned.opt.prompt.layout", "auto", "restoring defaults clears inline placement")
t.keys "C-g"

settings_menu("o J a C-g C-g")
t.eq(t.lua "return ned.opt.language.auto_install", true)
t.keys "S y"
t.settle()
text = settings()
t.ok(text:find("[language]\nauto_install = true", 1, true), text)
t.keys "C-g"
