-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

return {
  page = {
    ["+"] = ned.cmd.move.buffer_start,
    ["-"] = ned.cmd.move.buffer_end,
  },

  ["undo-tree"] = {
    ["C-t"] = ned.cmd.undo_tree.quit,
    ["H"] = ned.cmd.undo_tree.stem_root,
    ["I"] = ned.cmd.undo_tree.stem_end,
    ["h"] = ned.cmd.undo_tree.backward,
    ["i"] = ned.cmd.undo_tree.forward,

    ["<remap> <move.down>"] = ned.cmd.undo_tree.next,
    ["<remap> <move.up>"] = ned.cmd.undo_tree.previous,
    ["<remap> <keyboard.quit_dwim>"] = ned.cmd.undo_tree.quit,
  },
}
