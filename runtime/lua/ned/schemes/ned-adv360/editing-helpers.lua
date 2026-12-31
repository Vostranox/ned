-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

return {
  ["auto-pairs"] = {
    ["<backspace>"] = { cmd = ned.cmd.pairs.delete_backward, when = "pairs.between" },
  },

  ["multiple-cursors"] = {
    ["C-t"] = ned.cmd.cursors.quit,
    ["M-/"] = ned.cmd.cursors.hide_unmatched_toggle,
  },

  ["only-cursor-lines"] = {
    ["C-t"] = ned.cmd.cursors.hide_unmatched_quit,
  },

  ["command-count"] = {
    ["C-/"] = ned.cmd.prefix.universal,
  },
}
