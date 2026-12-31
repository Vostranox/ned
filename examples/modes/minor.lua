-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A minor mode is an extra you switch on and off, in any file and beside other minor modes.
-- This one is for writing: no line numbers, and long lines wrap between words.

ned.mode.define_minor("writing", {
  lighter = " Writing",
  doc = "Hide the line numbers and wrap long lines between words.",
  keymap = { ["C-c C-w"] = "writing.count" },  -- only while it is on
  enable = function(buf)
    ned.option.set("ui.line_numbers", "off", { buffer = buf })
    ned.option.set("ui.word_wrap", true, { buffer = buf })
  end,
  disable = function(buf)
    ned.option.reset("ui.line_numbers", { buffer = buf })
    ned.option.reset("ui.word_wrap", { buffer = buf })
  end,
})

ned.command.define("writing.toggle", {
  doc = "Switch the writing mode on or off in this buffer.",
  run = function(cx)
    local on = false
    for _, name in ipairs(ned.mode.minors(cx.buffer)) do
      on = on or name == "writing"
    end
    ned.mode.minor("writing", not on, cx.buffer)
  end,
})

ned.command.define("writing.count", {
  doc = "Say how many words this buffer has.",
  run = function(cx)
    local _, words = cx.buffer:text():gsub("%S+", "")
    ned.message("%d words", words)
  end,
})

-- Always on in Markdown files
ned.mode.globalize("writing", { predicate = { "markdown" } })
