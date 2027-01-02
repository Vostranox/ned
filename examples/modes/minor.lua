-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- A buffer can have several minor modes. Turn each one on or off independently.
-- Writing mode hides line numbers and wraps long lines between words.

ned.mode.define_minor("writing", {
  lighter = " Writing",
  doc = "Hide the line numbers and wrap long lines between words.",
  keymap = { ["C-c C-w"] = "writing.count" },  -- only while it is on
  enable = function(buf)
    ned.option.set("ui.line_numbers", "off", { buffer = buf })
    ned.option.set("ui.word_wrap", true, { buffer = buf })
  end,
  disable = function(buf)
    -- Clear both buffer overrides so the inherited settings apply again.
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

-- Start with writing mode enabled in Markdown files.
ned.mode.globalize("writing", { predicate = { "markdown" } })
