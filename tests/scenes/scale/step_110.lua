-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 64x14

-- At 110% text scale, prose, code and box drawing grow while the mode line and echo keep their size.

local t = ned.test
t.area_keys()
t.lua [[ ned.opt.modeline.path = "name" ]]
t.file(
  "letters.txt",
  table.concat({
    "The quick brown fox jumps over the lazy dog.",
    "iiiiiiiiii mmmmmmmmmm WWWWWWWWWW 0123456789",
    "fn main() { let width = 80 * 8.4; } // ->",
    "┌──────┬──────┐ ▏▎▍▌▋▊▉█ ░▒▓",
    "│ cell │ edge │ \"quotes\" — dash…",
    "└──────┴──────┘",
    "",
  }, "\n")
)
t.open "letters.txt"
t.keys "C-n C-n C-e M-b C-SPC C-n"
t.lua [[ ned.keymap.set("global", "C-+", "ui.text_scale_adjust") ]]
t.keys "C-+ 0 +"
t.expect_echo_match "^Text scale 110%%"
