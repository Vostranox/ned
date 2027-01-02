-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: clip

local t = ned.test
t.scheme "ned-adv360"

local function state()
  return t.lua "return ned.modal.current()"
end

local function point()
  return t.lua "return ned.view.current():selections()[1].head"
end

local function page(keys)
  t.keys(keys)
  t.settle()
  t.eq(t.lua "return ned.mode.current()", "help-page", keys)
  t.eq(state(), "normal", keys)
  local screen = t.screen()
  t.ok(screen:find("\n N [^\n]* Help "), screen)
  return t.buffer "Help"
end

t.lua [[ ned.opt.editing.select_on_move = true ]]
page "<f1> v font.size RET"
t.keys "c l"
t.eq(t.lua "return (ned.kill.get())", "font", "copy a word without setting a mark")
t.lua [[ ned.opt.editing.select_on_move = false ]]
t.keys "q"

local option = page "<f1> v ui.theme RET"
t.keys "a"
t.ok(point() > 0, "down a line")
t.keys "e i"
t.eq(point(), 1, "back up and right")
t.keys "h n c r"
t.eq(point(), 0, "exchange returns to the start of the word")
for _, key in ipairs { "t", "s", "w", "u", "A", "E" } do
  t.keys(key)
  t.expect_echo "Help is read-only"
  t.eq(state(), "normal", key)
end
t.eq(t.buffer "Help", option)
t.ok(t.ext("clip", "state").active, "the selection survived the refused edits")
t.keys "l"
t.eq(t.lua "return (ned.kill.get())", "ui")

local first = assert(option:find("[init.lua]", 1, true)) - 1
t.keys "TAB"
t.eq(point(), first)
t.keys "TAB"
t.eq(point(), assert(option:find("[settings.toml]", 1, true)) - 1)
t.keys "S-TAB"
t.eq(point(), first)
t.keys "<backtab>"
t.ok(point() > first, "wrap to the last link")
t.keys "C-i"
t.eq(point(), first, "Tab fallback wraps to the first link")
local toml = page "TAB RET"
t.ok(toml:find("In settings.toml", 1, true), toml)
t.eq(page "C-c C-b", option)
t.eq(page "C-c C-f", toml)
t.lua [[ ned.modal.enter("special") ]]
t.eq(t.lua [[ return ned.keymap.lookup("TAB").cmd ]], "help.next_link")
t.lua [[ ned.modal.enter("normal") ]]
t.keys "q"
t.eq(t.lua "return ned.buffer.current().name", "scratch")

t.lua [[
  normal_keys = ned.keymap.set_many("normal", {
    q = ned.cmd.file.recent, RET = ned.cmd.move.down,
    TAB = ned.cmd.move.down, ["<backtab>"] = ned.cmd.move.up,
    ["C-c C-b"] = ned.cmd.move.left, ["C-c C-f"] = ned.cmd.move.right,
  })
]]
local guide = page "<f1> i help RET"
t.ok(guide:find("C-c C-b", 1, true) and guide:find("C-c C-f", 1, true), guide)
t.eq(t.lua [[ return ned.keymap.lookup("<backtab>").cmd ]], "help.previous_link")
local index = page "TAB RET"
t.ok(index:find("# Guides", 1, true), "follow the guide index link")
t.eq(page "C-c C-b", guide)
t.eq(page "C-c C-f", index)
t.keys "q"
t.eq(t.lua "return ned.buffer.current().name", "scratch")
t.eq(t.lua [[ return ned.keymap.lookup("q").cmd ]], "file.recent")

page "M-x settings.menu RET C-h i"
t.eq(t.lua [[ return ned.keymap.lookup("q").cmd ]], "menu.resume")
t.ok((page "q C-h C-h"):find("settings.menu is a command", 1, true), "describe the settings menu")
t.keys "q C-g"
t.lua [[ normal_keys:remove() ]]

t.keys "<f1> i help"
t.settle()
t.keys "M-a"
t.settle()
t.eq(t.lua "return ned.mode.current()", "results")
t.ok((page "RET"):find("# Help", 1, true), "visit the exported Help guide")
t.ok((page "TAB RET"):find("# Guides", 1, true), "follow its index link")
t.keys "q"

local reference = page "M-x keys.reference RET"
t.keys "k l"
t.eq(t.lua "return (ned.kill.get())", reference:match("^[^\n]+"))
t.keys "("
t.ok(point() > 0, "page down")
t.keys ")"
t.eq(point(), 0, "page up")
t.keys "TAB"
t.expect_echo "No links on this help page"
t.keys "q <f1> e t"
t.expect_echo "Messages is read-only"
t.eq(state(), "normal")
t.keys "q C-x C-b"
t.eq(state(), "special", "buffer list")
t.keys "q"
t.eq(t.lua [[ return ned.keymap.lookup("SPC o").cmd ]], "live.switch")
t.eq(t.lua [[ return ned.keymap.lookup("SPC a h").cmd ]], "buffer.list")
t.keys "SPC a h"
t.eq(state(), "special", "the buffers leader opens the buffer list")
t.keys "q"

t.scheme "emacs"
t.keys "<f1> v ui.theme RET"
t.settle()
t.eq(state(), "modeless")
t.eq(t.lua [[ return ned.keymap.lookup("l").cmd ]], "help.back")
t.eq(t.lua [[ return ned.keymap.lookup("r").cmd ]], "help.forward")
t.eq(t.lua [[ return ned.keymap.lookup("TAB").undefined ]], true)
t.lua [[ ned.opt.editing.select_on_move = true ]]
t.keys "M-f"
t.eq(t.ext("clip", "state").active, false, "modeless Help does not select automatically")
t.keys "M-x modal.insert RET"
t.eq(state(), "insert", "the explicit command in modeless Help")
