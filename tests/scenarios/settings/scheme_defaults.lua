-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- An absent option would take the scheme's value again at startup.
local t = ned.test
local config = t.lua "return ned.dirs.config"
t.file(config .. "/keys/broken.lua", "return {")
t.scheme "emacs"
t.resize(80, 30)
t.keys "M-x settings.change RET keys.leader_alt RET RET"
t.settle()
t.expect_echo_match "settings%.toml cannot hold nil"
t.eq(t.lua "return ned.opt.keys.leader_alt", "M-m")
t.keys "M-x settings.save RET"
t.expect_echo "No unsaved settings"
t.eq(t.lua "return ned.opt.keys.key_hints", true)
t.keys "M-x settings.menu RET R"
t.expect_echo "Every option on the main settings pages has its default value"
t.keys "W R y"
t.settle()
t.eq(t.lua "return ned.opt.keys.key_hints", true)
t.keys "S"
t.expect_echo "No unsaved settings"
t.keys "W K n"
t.settle()
t.keys "C-g R y"
t.settle()
t.eq(t.lua "return ned.opt.keys.scheme", "emacs")
t.eq(t.lua "return ned.opt.keys.key_hints", true)
t.keys "S"
t.expect_echo "No unsaved settings"
-- The restored value must still follow the next scheme.
t.keys "K n"
t.settle()
t.eq(t.lua "return ned.opt.keys.key_hints", false)
t.keys "e C-g"
t.settle()
t.eq(t.lua "return ned.opt.keys.key_hints", true)
t.keys "C-g"
t.keys "M-x settings.change RET cursor.shape RET box RET"
t.settle()
t.keys "M-x settings.menu RET W S y"
t.settle()
t.expect_echo_match "^Saved 2 settings to .*settings%.toml$"
t.eq(t.lua "return ned.opt.keys.key_hints", false)
local function settings()
  local file = assert(io.open(config .. "/settings.toml", "r"))
  local saved = file:read("a")
  file:close()
  return saved
end
local saved = settings()
t.ok(saved:find("[keys]\nkey_hints = false", 1, true), saved)
t.ok(saved:find('shape = "box"', 1, true), saved)

t.keys "C-g M-x settings.change RET keys.scheme RET broken RET"
t.settle()
t.expect_messages "^keys%.scheme: cannot load broken %("
t.expect_echo_match "^keys%.scheme: cannot load broken %("
t.eq(t.lua "return ned.opt.keys.scheme", "emacs")
t.keys "M-x settings.save RET"
t.expect_echo "No unsaved settings"

t.keys "M-x settings.change RET keys.scheme RET ned-adv360 RET"
t.settle()
t.eq(t.lua "return ned.opt.keys.scheme", "ned-adv360")
t.keys "M-x settings.change RET keys.scheme RET broken RET"
t.settle()
t.expect_echo_match "^keys%.scheme: cannot load broken %("
t.eq(t.lua "return ned.opt.keys.scheme", "ned-adv360")
t.keys "M-x settings.save RET y"
t.settle()
t.expect_echo_match "^Saved 1 setting to .*settings%.toml$"
saved = settings()
t.ok(saved:find('scheme = "ned-adv360"', 1, true), saved)
t.ok(not saved:find("broken", 1, true), saved)

t.file(config .. "/keys/emacs.lua", "return {")
t.keys "M-x settings.reload RET"
t.settle()
t.keys "M-x settings.restore_defaults RET y"
t.settle()
t.eq(t.lua "return ned.opt.keys.scheme", "ned-adv360")
t.expect_messages "^keys%.scheme: cannot load emacs %("
t.expect_echo_match "^Defaults restored on the main settings pages except keys%.scheme %(cannot load emacs%)"
