-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- An ordinary init.lua. Keep what you need and run M-x settings.reload.

ned.opt.keys.scheme = "emacs"
ned.opt.ui.theme = "catppuccin-mocha"  -- M-x theme.select previews them all
ned.opt.ui.line_numbers = "relative"
ned.opt.font.family = "monospace"
ned.opt.font.size = 12

-- Terminals and agents keep running when you close the last window
ned.opt.server.persistent = true

-- For one language
ned.option.set("editing.tab_width", 2, { mode = "lua" })

-- Type sc and press TAB
ned.snippet.define { mode = "cpp", key = "sc", body = "static_cast<$1>($2)$0" }

-- On every save
ned.opt.whitespace.trim_on_save = true

-- After a save in one language
ned.on("buffer.saved", function(event)
  ned.message("%s is saved, now test it", event.buffer.name)
end, { mode = "python" })

-- Your own command: M-x user.insert_date or C-c i
ned.command.define("user.insert_date", {
  doc = "Insert today's date.",
  run = function(cx)
    cx.buffer:insert(cx.view:selections()[1].head, os.date("%Y-%m-%d"))
  end,
})
ned.keymap.set("global", "C-c i", "user.insert_date")

-- Offered on Windows only
ned.command.define("user.show_in_explorer", {
  doc = "Show this file in Explorer.",
  systems = { "windows" },
  run = function(cx)
    ned.job.run { "explorer.exe", "/select,", (cx.buffer.path:gsub("/", "\\")) }
  end,
})
