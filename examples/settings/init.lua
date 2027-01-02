-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Copy the parts you want to init.lua, then run M-x settings.reload.

ned.opt.keys.scheme = "emacs"
ned.opt.ui.theme = "catppuccin-mocha"  -- M-x theme.select previews them all
ned.opt.ui.line_numbers = "relative"
ned.opt.font.family = "monospace"
ned.opt.font.size = 12

-- Terminals and agents keep running when you close the last window
ned.opt.server.persistent = true

-- For one language
ned.option.set("editing.tab_width", 2, { mode = "lua" })

-- In a C++ buffer, type sc and press TAB.
ned.snippet.define { mode = "cpp", key = "sc", body = "static_cast<$1>($2)$0" }

-- On every save
ned.opt.whitespace.trim_on_save = true

-- After a save in one language
ned.on("buffer.saved", function(event)
  ned.message("%s is saved, now test it", event.buffer.name)
end, { mode = "python" })

-- Run M-x user.insert_date or press C-c i.
ned.command.define("user.insert_date", {
  doc = "Insert today's date at every cursor.",
  flags = { "requires_writable" },
  each = function(_, sel) sel:insert(os.date("%Y-%m-%d")) end,
})
ned.keymap.set("global", "C-c i", "user.insert_date")

-- Offered on Windows only
ned.command.define("user.show_in_explorer", {
  doc = "Show this file in Explorer.",
  systems = { "windows" },
  run = function(cx)
    local path = cx.buffer.path
    if not path then ned.user_error("This buffer has no file") end
    ned.job.run { "explorer.exe", "/select,", (path:gsub("/", "\\")) }
  end,
})
