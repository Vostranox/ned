-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The highlighted theme previews immediately. Accepting saves the choice for this session.

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.prompt.layout = "list" ]]

local function bound()
  return t.lua "return ned.theme.current()"
end
local function current()
  return t.lua [[ local s = ned.picker.session(); return s and s.current ]]
end
local default = "gruber-material-dark-intense"
t.eq(bound(), default, "the default theme is bound")
local listed = t.lua "return table.concat(ned.theme.list(), ' ')"
for _, name in ipairs { "neutral", "gruber-material-dark", "gruber-darker", "solarized-dark",
  "solarized-light", "solarized-dark-minimal", "solarized-light-minimal", "dracula", "gruvbox-dark",
  "gruvbox-light", "nord", "catppuccin-mocha", "catppuccin-latte", "tokyo-night", "one-dark",
  "github-dark", "github-light", "modus-operandi", "modus-vivendi" } do
  t.ok(listed:find(name, 1, true), name .. " is bundled: " .. listed)
end

t.keys "M-x theme.select RET"
t.settle()
t.eq(current(), default, "the bound theme first")
t.type "latte"
t.settle()
t.eq(current(), "catppuccin-latte", "the input filters")
t.ok(t.screen():find("light", 1, true), "its kind beside it:\n" .. t.screen())
t.eq(bound(), "catppuccin-latte", "the current theme previewed")
t.eq(t.lua "return ned.opt.ui.theme", default, "and not chosen")
t.eq(t.lua [[ return ned.face.get("default").bg ]], "#eff1f5", "drawn on latte's base")
t.lua [[ ned.spawn(function() ned.command.run("theme.preview", { "nord" }) end) ]]
t.settle()
t.eq(bound(), "nord", "the explicit preview command also works while the picker is open")
t.eq(t.lua "return ned.opt.ui.theme", default)
t.keys "C-g"
t.settle()
t.eq(current(), nil, "the picker closed")
t.eq(bound(), default, "C-g put the bound theme back")
t.eq(t.lua [[ return ned.face.get("default").bg ]], "#181818")
t.keys "M-x settings.save RET"
t.expect_echo "No unsaved settings"

t.keys "M-x theme.select RET"
t.settle()
t.type "latte"
t.settle()
t.eq(bound(), "catppuccin-latte")
t.lua [[ ned.opt.ui.theme = "nord" ]]
t.settle()
t.keys "C-g"
t.settle()
t.eq(bound(), "nord", "a Lua change during preview survives cancellation")
t.lua(("ned.opt.ui.theme = %q"):format(default))
t.settle()

for _, layout in ipairs { "float", "inline", "list" } do
  t.lua(('ned.opt.prompt.command_layouts = { ["theme.select"] = %q }'):format(layout))
  t.keys "M-x theme.select RET"
  t.settle()
  if layout == "inline" then
    t.eq(current(), nil, "the inline picker waits for its first key")
    t.keys "<down>"
    t.settle()
  end
  t.eq(current(), default, "the first highlighted row is the bound theme in " .. layout)
  t.keys "<down>"
  t.settle()
  t.ok(current() and current() ~= default, "moved to another theme in " .. layout)
  t.eq(bound(), current(), "highlight previews in " .. layout)
  t.keys "C-g"
  t.settle()
  t.eq(bound(), default, "cancel restores in " .. layout)

  t.lua(('ned.opt.prompt.command_layouts = { ["theme.select"] = { layout = %q, preview = false } }'):format(layout))
  t.keys "M-x theme.select RET"
  t.type "nord"
  t.settle()
  t.eq(current(), "nord")
  t.eq(bound(), default, "preview opens off in " .. layout)
  t.keys "M-P"
  t.settle()
  t.eq(bound(), "nord", "toggle previews the current selection")
  t.keys "M-P"
  t.settle()
  t.eq(bound(), default, "turning off restores the original theme")
  t.keys "RET"
  t.settle()
  t.eq(bound(), "nord", "accept binds the selected theme in " .. layout)
  t.eq(t.lua "return ned.opt.ui.theme", "nord", "accept chooses it for this session")
  t.lua(("ned.opt.ui.theme = %q"):format(default))
  t.settle()
end
t.lua [[ ned.opt.prompt.command_layouts = {} ]]

t.lua [[ ned.spawn(function() _G.refused = not pcall(ned.command.run, "theme.preview", { "nord" }) end) ]]
t.settle()
t.eq(t.lua "return _G.refused", true, "no picker, no preview")
t.eq(bound(), default)

t.keys "M-x theme.select RET"
t.settle()
t.type "dracula"
t.keys "RET"
t.settle()
t.eq(bound(), "dracula", "RET binds the theme")
t.eq(t.lua "return ned.opt.ui.theme", "dracula", "and sets ui.theme")
t.eq(t.lua [[ return ned.face.get("default").bg ]], "#282a36")
local config = t.lua "return ned.dirs.config"
local function settings()
  local f = io.open(config .. "/settings.toml", "r")
  if not f then return "" end
  local text = f:read("a")
  f:close()
  return text
end
local saved = settings()
t.ok(not saved:find("dracula", 1, true), "unsaved until S in C-x .: " .. saved)

t.keys "M-x theme.select RET"
t.settle()
t.type "nord"
t.settle()
t.eq(bound(), "nord")
t.keys "<backspace> <backspace> <backspace> <backspace>"
t.type "dracula"
t.keys "RET"
t.settle()
t.eq(bound(), "dracula", "the chosen theme, not the last previewed")

t.lua [[ ned.theme.define("broken", { inherits = "nope" }) ]]
t.keys "M-x theme.select RET"
t.settle()
t.type "nord"
t.settle()
t.eq(bound(), "nord")
t.keys "<backspace> <backspace> <backspace> <backspace>"
t.type "broken"
t.settle()
t.eq(current(), "broken")
t.keys "RET"
t.settle()
t.eq(current(), nil, "the picker closed")
t.eq(bound(), "dracula", "the theme bound before the picker, not nord")
t.eq(t.lua "return ned.opt.ui.theme", "dracula", "ui.theme names the theme drawn")

t.keys "M-x settings.save RET y"
t.settle()
saved = settings()
t.ok(saved:find('theme = "dracula"', 1, true), saved)
t.lua [[ ned.spawn(function() ned.command.run("theme.select", { "nord" }) end) ]]
t.settle()
t.eq(bound(), "nord")
t.keys "M-x settings.save RET y"
t.settle()
saved = settings()
t.ok(saved:find('theme = "nord"', 1, true), saved)
