-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

ned.opt.editing.word_style = "vim"

-- "motion" stops at foo|Bar. "visual" shows foo_Bar. "on" does both.
ned.opt.editing.subwords = "motion"

ned.opt.editing.select_on_move = true
ned.opt.editing.select_on_move_commands = {
  "move.word_next_start", "move.word_next_end", "move.word_previous_start",
}

-- The left and right arrows end a selection
ned.opt.editing.collapse_selection = true

ned.keymap.set("global", "M-f", "move.word_next_start")
ned.keymap.set("global", "M-e", "move.word_next_end")
ned.keymap.set("global", "M-b", "move.word_previous_start")
