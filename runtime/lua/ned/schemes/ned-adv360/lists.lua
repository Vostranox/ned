-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

return {
  list = {
    ["a"] = { cmd = ned.cmd.move.down, when = "list.browsing" },
    ["e"] = { cmd = ned.cmd.move.up, when = "list.browsing" },
    [","] = { cmd = ned.cmd.list.next, when = "list.browsing" },
    ["."] = { cmd = ned.cmd.list.previous, when = "list.browsing" },
    ["+"] = { cmd = ned.cmd.list.first, when = "list.browsing" },
    ["-"] = { cmd = ned.cmd.list.last, when = "list.browsing" },
    ["h"] = { cmd = ned.cmd.list.up, when = "list.browsing" },
    ["i"] = { cmd = ned.cmd.list.visit, when = "list.browsing" },
    ["l"] = { cmd = ned.cmd.edit.copy_region, when = "list.browsing" },
    ["<backspace>"] = { cmd = ned.cmd.list.preview, when = "list.browsing" },
    ["M-a"] = ned.cmd.list.edit_toggle,
  },

  ["buffer-list"] = {
    ["RET"] = ned.cmd.list.visit_other,
    ["<backspace>"] = ned.cmd.list.preview,
    ["i"] = ned.cmd.list.visit,
    [","] = { cmd = ned.cmd.buffer_list.next, when = "list.browsing" },
    ["."] = { cmd = ned.cmd.buffer_list.previous, when = "list.browsing" },
  },

  ["compile-output"] = {
    ["<backspace>"] = ned.cmd.list.preview,
    ["."] = ned.cmd.locus.previous_no_select,
    [","] = ned.cmd.locus.next_no_select,
    ["l"] = ned.cmd.clipboard.copy,
    ["t"] = { cmd = ned.cmd.compile.send_input, when = "compile.runs" },
  },

  results = {
    ["M-{"] = ned.cmd.list.next_file,
    ["M-}"] = ned.cmd.list.previous_file,
    [","] = { cmd = ned.cmd.list.next, when = "results.items" },
    ["."] = { cmd = ned.cmd.list.previous, when = "results.items" },
  },

  ["list-edit"] = {
    ["M-a"] = ned.cmd.list.edit_abort,
  },
}
