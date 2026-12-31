-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Prompt histories keep answers newest first, including older duplicates.

local t = ned.test
t.area_keys()
t.config [[
  ned.command.define("test.ask", {
    doc = "Ask for a word with history and insert it.",
    run = function(cx)
      cx.buffer:insert(ned.prompt.text { prompt = "Word: ", history = "test-words" } .. ";")
    end,
  })
  ned.keymap.set("global", "<f5>", "test.ask")
]]
t.keys "<f5> one RET <f5> two RET <f5> one RET"
t.expect_text("scratch", "one;two;one;")

t.keys "<f5> x M-p"
t.ok(t.screen():find("\none[^\n]* Word"), "the newest entry, the label its tag: " .. t.screen())
t.keys "M-p"
t.ok(t.screen():find("\ntwo [^\n]* Word"), "an older one")
t.keys "M-p"
t.ok(t.screen():find("\none [^\n]* Word"), "the older duplicate stays")
t.keys "M-p"
t.expect_echo "Beginning of history; no preceding item"
t.keys "M-n M-n M-n"
t.ok(t.screen():find("\nx [^\n]* Word"), "back to the own input")
t.keys "M-n"
t.expect_echo "End of history; no default available"
t.keys "M-p RET"
t.expect_text("scratch", "one;two;one;one;")
