-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Bindings and aliases scale prefix arguments even when the target command is remapped.

local t = ned.test
t.area_keys()
local ok, err = t.config [[
  ned.command.define("user.record", {
    doc = "Record the prefix argument.",
    run = function(cx) seen = { cx.prefix, cx.prefix_raw } end,
  })
  ned.keymap.set("global", "C-c k", { cmd = "edit.kill_word", prefix = -1 })
  ned.keymap.set("global", "C-c n", { cmd = "user.record", prefix = -1 })
  ned.keymap.set("global", "C-c u", { cmd = "user.record", prefix = "C-u" })
  ned.keymap.set("global", "C-c r", "user.record")
  ned.command.alias("user.kill_word_backward", "edit.kill_word", { prefix = -1 })
  ned.command.alias("user.record_twice", "user.record", { prefix = 2, doc = "Record twice the prefix." })
  ned.command.define("user.say", {
    doc = "Record the argument and the prefix argument.",
    args = { { text = "Say: " } },
    run = function(cx, said) seen = { cx.prefix, said } end,
  })
  ned.command.alias("user.say_x", "user.say", { prefix = 2, args = { "x" } })
  -- The test scheme remaps `edit.newline` to `edit.electric_newline`: the key keeps its scale.
  ned.keymap.set("global", "C-c l", { cmd = "edit.newline", prefix = 3 })
]]
t.ok(ok, err)

local function seen()
  return t.lua "return seen[1]"
end

t.keys "C-c n"
t.eq(seen(), -1, "-1 without a prefix")
t.keys "C-u 3 C-c n"
t.eq(seen(), -3, "C-u 3 scaled by -1")
t.keys "C-u - C-c n"
t.eq(seen(), 1, "a lone - scaled by -1")
t.keys "C-c r"
t.eq(seen(), 1, "an unscaled binding runs with none")

t.keys "C-c u"
t.eq(seen(), 4, "a C-u's value")
t.eq(t.lua "return type(seen[2])", "table", "a raw C-u")
t.keys "C-u C-c u"
t.eq(seen(), 16, "C-u C-u")

t.type "one two three four"
t.keys "C-c k"
t.expect_text("scratch", "one two three ")
t.keys "C-u 2 C-c k"
t.expect_text("scratch", "one ")

t.type "five six"
t.keys "M-x"
t.type "user.kill_word_backward"
t.keys "RET"
t.expect_text("scratch", "one five ")
local flags = t.lua [[
  local d = ned.command.describe("user.kill_word_backward")
  for _, f in ipairs(d.flags) do if f == "kill" then return true end end
  return false
]]
t.eq(flags, true, "the alias keeps edit.kill_word's kill flag")
t.keys "C-u 3 M-x"
t.type "user.record_twice"
t.keys "RET"
t.eq(seen(), 6, "the alias doubles C-u 3")
t.eq(t.lua [[ return ned.command.describe("user.record_twice").doc ]], "Record twice the prefix.")

t.keys "C-u 3 M-x"
t.type "user.say_x"
t.keys "RET"
t.eq(seen(), 6, "the alias doubles C-u 3")
t.eq(t.lua "return seen[2]", "x", "the alias's argument")

local function newlines()
  return t.lua [[
    local text = ned.buffer.get("scratch"):text()
    return select(2, text:gsub("\n", ""))
  ]]
end
local before = newlines()
t.keys "C-c l"
t.eq(newlines() - before, 3, "edit.newline remapped, scaled by 3")

local back = t.lua [[
  local scaled = ned.keymap.get("global", "C-c n")
  local named = ned.keymap.get("list", "g")
  local plain = ned.keymap.get("global", "C-c r")
  return { scaled.cmd, scaled.prefix, named.cmd, named.when, plain }
]]
t.eq(back[1], "user.record")
t.eq(back[2], -1, "the scale reads back")
t.eq(back[3], "list.refresh")
t.eq(back[4], "list.browsing", "the predicate's name reads back")
t.eq(back[5], "user.record", "an unscaled binding reads back as its name")

local bad = t.lua [[
  local ok, e = pcall(ned.keymap.set, "global", "C-c x", { cmd = "user.record", prefix = "M-x" })
  return tostring(e)
]]
t.ok(bad:find("`prefix` is a whole number or \"C%-u\"", 1) ~= nil, bad)
local missing = t.lua [[
  local ok, e = pcall(ned.command.alias, "user.nothing", "no.such_command", { prefix = 2 })
  return tostring(e)
]]
t.ok(missing:find("no command `no.such_command`", 1, true) ~= nil, missing)

-- `ned.cmd` resolves its handles through `__index`: the table itself stays empty.
t.eq(t.lua "return type(ned.cmd) == 'table' and next(ned.cmd) == nil", true, "ned.cmd is an empty table")
