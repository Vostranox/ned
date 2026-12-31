-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Key and character prompts consume one key before the input gate closes again.

local t = ned.test
t.area_keys()
t.config [[
  ned.command.define("test.char", {
    doc = "Read a character, wait, then insert it.",
    run = function(cx)
      local c = ned.prompt.char("Char: ")
      ned.sleep(30)
      cx.buffer:insert("(" .. c .. ")")
    end,
  })
  ned.command.define("test.key", {
    doc = "Read a key sequence and insert its name.",
    run = function(cx) cx.buffer:insert("<" .. ned.prompt.key("Key: ") .. ">") end,
  })
  ned.keymap.set("global", "<f5>", "test.char")
  ned.keymap.set("global", "<f6>", "test.key")
]]
t.keys "<f5>"
t.ok(t.screen():find("Char:", 1, true), "the prompt shows")
t.keys "q z"
t.expect_text("scratch", "")
t.advance(30)
t.expect_text("scratch", "(q)z", "z waited for the command that read q")

t.keys "<f6> C-x"
t.ok(t.screen():find("Key: C-x-", 1, true), "a prefix waits for the rest")
t.keys "C-f"
t.expect_text("scratch", "(q)z<C-x C-f>")
t.keys "<f6> <f7>"
t.expect_text("scratch", "(q)z<C-x C-f><<f7>>")
t.keys "<f5> C-g"
t.expect_echo "Cancelled"
