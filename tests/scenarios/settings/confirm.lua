-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Saving and resetting settings require confirmation. Declining leaves the menu unchanged.

local t = ned.test
t.scheme(t.lua [[ return ned.opt.keys.scheme ]])
-- The menu card can use only half the frame height.
t.resize(120, 40)

local function settings_menu(keys)
  t.keys "M-x"
  t.type "settings.menu"
  t.keys "RET"
  if keys then
    t.keys(keys)
  end
end
t.config [[ned.option.set("frame.opacity", 90)
ned.option.set("keys.scheme", "ned-adv360")]]
t.settle()

local function settings()
  t.lua [[
    ned.spawn(function()
      local ok, text = pcall(ned.fs.read, ned.dirs.config .. "/settings.toml")
      saved = ok and text or false
    end)
  ]]
  t.settle()
  return t.lua "return saved"
end

settings_menu("w R")
t.ok(t.screen():find("Restore defaults? (y or n)", 1, true), t.screen())
t.keys "n"
t.eq(t.lua "return ned.option.get('frame.decorations')", false, "n restores nothing")
t.ok(t.screen():find("w  decorations off *", 1, true), "the menu is open again: " .. t.screen())
t.keys "S"
t.ok(t.screen():find("Save settings? (y or n)", 1, true), t.screen())
t.keys "n"
t.eq(settings(), false, "n saves nothing")
t.ok(t.screen():find("S  save (1 unsaved *)", 1, true), t.screen())

t.keys "v o"
t.type "80"
t.keys "RET C-g S y"
local note = "; note: init%.lua:1 also sets frame%.opacity and wins at startup$"
t.expect_echo_match("^Saved 2 settings to .*settings%.toml" .. note)
local text = settings()
t.ok(text:find("decorations = false", 1, true) and text:find("opacity = 80", 1, true), text)

t.keys "R y"
t.expect_echo "Defaults restored on the main settings pages. S saves them"
t.eq(t.lua "return ned.option.get('frame.decorations')", true)
t.eq(t.lua "return ned.option.get('frame.opacity')", 100)
t.eq(t.lua [[ return ned.opt.keys.scheme ]], "emacs", "the shipped layout is restored")

t.lua [[
  ned.spawn(function() ned.fs.write(ned.dirs.config .. "/settings.toml", "[frame\nopacity = 80\n") end)
]]
t.settle()
t.keys "S y"
local kept = "; the file could not be read as TOML and is kept as .*settings%.toml%.bad%-%d+"
t.expect_echo_match("^Saved 3 settings to .*settings%.toml" .. kept
  .. "; note: init%.lua:1 also sets frame%.opacity and wins at startup, init%.lua:2 also sets keys%.scheme and wins at startup$")
t.keys "C-g"

t.lua [[
  ned.spawn(function()
    ned.fs.write(ned.dirs.config .. "/init.lua", '\n\nned.option.set("frame.opacity", 90)\n')
  end)
]]
t.settle()
t.lua [[ ned.spawn(function() ned.command.run("settings.reload") end) ]]
t.settle()
t.eq(t.lua "return ned.opt.frame.opacity", 90)
t.lua [[ ned.spawn(function() ned.command.run("settings.menu") end) ]]
t.settle()
t.keys "v o"
t.type "82"
t.keys "RET C-g S y"
t.settle()
t.expect_echo_match "init%.lua:3 also sets frame%.opacity and wins at startup$"
