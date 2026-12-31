-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
local config = t.lua "return ned.dirs.config"
t.file(config .. "/keys/before.lua", [[
  return { inherits = "ned-adv360", initial_states = { text = "insert" } }
]])
t.scheme "before"
assert(t.config [[
  ned.face.define("user.writing", { fg = "#ff0000" })
  ned.modal.state {
    name = "writing", kind = "insert", cursor = { "bar", 3 }, ime = false,
    indicator = { "W", "user.writing" }, on_enter = function() entered = true end,
  }
  ned.modal.initial_state { text = "writing", code = "insert" }
  ned.keys.set("global", "<f7>", ned.cmd.keyboard.quit_dwim)
  ned.keys.set("prompt", "<f7>", ned.cmd.prompt.abort)
  ned.opt.keys.interrupt_keys = { "<f7>" }
]])
t.open(t.file("before.txt", "A\nB\n"))
t.eq(t.lua "return ned.modal.current()", "writing")
t.eq(t.lua "return entered", true)
t.keys "M-x keys.export RET mine RET"
t.settle()
t.file(config .. "/init.lua", "")
t.keys "M-x settings.reload RET"
t.settle()
t.open(t.file("without.txt", "A\nB\n"))
t.eq(t.lua "return ned.modal.current()", "insert", "the original personal rule is gone")
t.keys "M-x settings.change RET keys.scheme RET mine RET"
t.settle()
t.open(t.file("after.txt", "A\nB\n"))
t.keys "x"
t.eq(t.buffer("after.txt"), "xA\nB\n", "typing must not delete a line")
t.eq(t.lua "return ned.modal.current()", "writing")
t.eq(t.lua "return ned.modal.info().cursor", "bar")
t.eq(t.lua "return ned.modal.info().ime", false)
t.eq(t.lua [[return table.concat(ned.opt.keys.interrupt_keys, ",")]], "<f7>")
t.open(t.file("sample.lua", "return 1\n"))
t.eq(t.lua "return ned.modal.current()", "insert", "the rule for the built-in state survived too")
