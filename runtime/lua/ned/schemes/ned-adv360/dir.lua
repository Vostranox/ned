-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

return {
  dir = {
    ["h"] = ned.cmd.dir.up,
    ["i"] = ned.cmd.list.visit,
    ["RET"] = ned.cmd.list.visit_other,
    ["<backspace>"] = ned.cmd.list.preview,
    ["l"] = ned.cmd.clipboard.copy,
    ["v"] = ned.cmd.dir.git_menu,
    ["C-,"] = ned.cmd.dir.duplicate,

    -- Without the shared condition, these also work in the moment before editing begins.
    ["TAB"] = ned.cmd.dir.subtree_toggle,
    ["<backtab>"] = ned.cmd.dir.subtree_close,
    ["/"] = ned.cmd.dir.narrow,
    ["."] = ned.cmd.dir.find_files,
    ["g"] = ned.cmd.dir.find_files_again,
    ["s"] = ned.cmd.dir.sort,
    ["r"] = ned.cmd.dir.layout_toggle,
    ["y"] = ned.cmd.dir.yank_menu,
  },

  ["project-tree"] = {
    ["M-RET"] = ned.cmd.window.side_collapse,
    ["M-]"] = ned.cmd.window.side_next,
  },
}
