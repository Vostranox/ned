-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "ned-adv360"
t.open(t.file("text.txt", "alpha\nbeta\n"))
t.keys "<f3> t Z ESC <f4> C-x C-k n tag RET C-x C-k b x y"
t.keys "x"
t.eq(t.buffer "text.txt", "ZZalpha\nbeta\n", "the confirmed key runs in normal state")
t.keys "t x ESC"
t.ok(t.buffer("text.txt"):find("x", 1, true), "x still inserts text")

t.keys "C-x C-k b <f5> C-x C-k b <f6> M-x macro.save RET"
t.settle()
local path = t.lua "return ned.dirs.config" .. "/macros.lua"
local file = assert(io.open(path, "rb"))
local saved = file:read("a")
file:close()
t.keys "M-x macro.delete RET tag RET"
t.settle()
t.file(path, saved)
t.keys "M-x settings.reload RET"
t.settle()
for _, key in ipairs { "x", "<f5>", "<f6>" } do
  t.eq(t.lua(('return ned.keymap.lookup(%q).cmd'):format(key)), "macro.tag", key)
end

local function definition()
  return t.lua [[ return ned.command.describe("macro.tag").doc ]]
end
local original = definition()
for _, stop in ipairs { "C-g", "C-x C-s n" } do
  t.keys "<f3> t z ESC <f4> C-x C-k b tag RET"
  t.keys(stop)
  t.eq(definition(), original, "cancelling the binding keeps the saved recording")
end

local config = t.lua "return ned.dirs.config"
t.file(config .. "/init.lua", [[ ned.keymap.set("global", "<f7>", "buffer.revert") ]])
t.file(path, [[ned.macro.define("partial", "C-a", { key = {{"global", "<f8>"}, {"global", "<f7> a"}, {"global", "<f9>"}} })
]])
t.keys "M-x settings.reload RET"
t.settle()
t.expect_messages "macro `partial` not bound to global <f7> a"
for _, key in ipairs { "<f8>", "<f9>" } do
  t.eq(t.lua(('return ned.keymap.lookup(%q).cmd'):format(key)), "macro.partial", key)
end
t.keys "M-x macro.delete RET partial RET"
t.settle()
t.eq(t.lua [[return ned.command.describe("macro.partial") == nil]], true)
