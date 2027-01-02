-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- On Linux, use a window manager rule (docs/guides/server.md).
if ned.os == "macos" or ned.os == "windows" then
  ned.opt.quick_terminal.key = "C-`"
  ned.opt.quick_terminal.name = "quake"
  ned.opt.quick_terminal.position = "top"
  ned.opt.quick_terminal.size = 55          -- percent of the screen
  ned.opt.quick_terminal.frame_options = {
    "frame.opacity=70", "frame.padding_y=6", "frame.padding_balance=true", "font.size=11",
  }
end
