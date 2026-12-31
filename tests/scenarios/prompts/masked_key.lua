-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Password keystrokes stay private even when a transient map or a pending command reads them.

local t = ned.test
t.scheme "emacs"
local ok, err = t.config [[
  ned.keymap.set("global", "<f3>", "macro.start")
  ned.keymap.set("global", "<f4>", "macro.end")
  ned.keymap.set("global", "<f5>", "edit.insert_next_key")
  ned.keymap.set("global", "<f9> a", "undo.undo")
  ned.keymap.set("global", "<f9> r", "command.repeat")
  ned.keymap.set("global", "<f9> u", "keymap.undefined")
  ned.keymap.set("global", "<f6>", "prefix.universal")
  ned.keymap.set("global", "<f7>", "act.at_point")
  ned.keymap.set("global", "<f8>", "test.mark")
  ned.keymap.set("global", "<f10>", "command.history_pick")
  ned.command.define("test.mark", {
    doc = "Insert the mark it reads.",
    args = { { text = "Mark: " } },
    each = function(cx, sel, mark) sel:insert(mark) end,
  })
]]
t.ok(ok, err)
t.open(t.file("a.c", "one\n"))

local function ask()
  t.lua [[
    task = ned.spawn(function() secret = ned.prompt.text { prompt = "Password: ", masked = true } end)
  ]]
  t.settle()
  t.eq(t.buffer "Minibuf-1", "Password: ")
end

local function gone()
  t.lua "task:cancel()"
  t.settle()
end

t.keys "<f6> 3"
ask()
t.keys "a b c RET"
t.settle()
t.eq(t.lua "return secret", "abc")
ask()
t.keys "<f6> 3 a RET"
t.settle()
t.eq(t.lua "return secret", "aaa", "an argument typed in the prompt still works there")

local function messages() return t.buffer "Messages" or t.buffer "*Messages*" or "" end

local function lossage()
  t.lua [[ ned.spawn(function() ned.command.run("help.lossage") end) ]]
  t.settle()
  local text = t.buffer "Help" or ""
  t.lua [[ ned.window.current():set_buffer(ned.buffer.get("a.c")) ]]
  t.settle()
  return text
end

t.keys "<f5> M-j"
t.expect_echo "M-j is no character"
t.keys "<f9> k"
t.expect_echo "<f9> k is undefined"
t.keys "<f6> <f9> l"
t.expect_echo "<f9> l is undefined"

ask()
t.keys "<f5> M-w"
t.settle()
t.keys "<f9> z"
t.settle()
t.keys "<f6> <f9> x"
t.settle()
t.type "a"
t.keys "<f9> r <f9> y"
t.settle()
t.keys "<f9> u"
t.settle()
t.keys "<f7>"
t.settle()
t.ok(t.screen():find("Act on", 1, true), t.screen())
t.keys "A"
t.settle()
t.ok(t.screen():find("Act on", 1, true), t.screen())
t.keys "C-g"
t.settle()
t.type "pw"
t.keys "RET"
t.settle()
t.eq(t.lua "return secret", "aapw", "the prompt went on")
local log = messages()
local shown = {}
for _, key in ipairs { "M-j", "M-w", "k", "l", "z", "x", "y", "u", "A" } do
  if log:find("[\n ]" .. key:gsub("%-", "%%-") .. " is ") then
    shown[#shown + 1] = key
  end
end
t.eq(table.concat(shown, " "), "M-j k l", "the keys that Messages names:\n" .. log)
t.ok(log:find("The key is no character", 1, true), log)
t.ok(log:find("The key is undefined", 1, true), log)

t.keys "<f3>"
ask()
t.type "h"
t.keys "<f5>"
t.settle()
t.ok(t.screen():find("Insert key:", 1, true), t.screen())
gone()
t.ok(not t.screen():find("Password", 1, true), t.screen())
t.keys "M-v"
t.settle()
t.keys "<right> <f4>"
t.settle()
t.expect_text("a.c", "one\n")
t.eq(t.lua "return ned.macro.last()", "<right>", "the macro has no key of the password")
local keys = lossage()
t.ok(keys:find("<f3>", 1, true), keys)
t.ok(not keys:find("M-v", 1, true), keys)
t.ok(not messages():find("M-v", 1, true), messages())

t.keys "<right>"
t.type "f"
ask()
t.type "q"
t.keys "<f9> r"
t.settle()
t.eq(t.buffer "Minibuf-1", "Password: **")
gone()
t.type "r"
t.expect_text("a.c", "ofrne\n")
t.keys "<backspace> <f9> r"
t.settle()
t.expect_text("a.c", "one\n")
ask()
t.type "s"
gone()
t.keys "<f9> r"
t.settle()
t.expect_text("a.c", "ne\n")

ask()
t.keys "<f8>"
t.type "hidden"
t.keys "RET"
t.settle()
t.eq(t.buffer "Minibuf-1", "Password: ******")
gone()
t.keys "<f10>"
t.settle()
t.ok(not t.screen():find("hidden", 1, true), t.screen())
