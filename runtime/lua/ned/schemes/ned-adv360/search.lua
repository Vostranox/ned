-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

return {
  search = {
    ["C-a"] = ned.cmd.isearch.history_next,
    ["C-d"] = ned.cmd.isearch.jump_label,
    ["C-e"] = ned.cmd.isearch.history_previous,
    ["C-f"] = ned.cmd.isearch.expand,
    ["C-S-f"] = ned.cmd.isearch.history_pick,
    ["C-t"] = ned.cmd.isearch.abort,
    ["C-u"] = ned.cmd.isearch.yank,
    ["C-S-u"] = ned.cmd.isearch.yank_pop,
    ["M-a"] = ned.cmd.isearch.export,
    ["M-o"] = ned.cmd.isearch.cursors_all,
    ["M-t"] = ned.cmd.isearch.query_replace,
    ["M-<"] = ned.cmd.isearch.last,
    ["M->"] = ned.cmd.isearch.first,
    ["C-M-a"] = ned.cmd.isearch.last,
    ["C-M-e"] = ned.cmd.isearch.first,
  },

  ["prompt:search-matches"] = {
    ["C-f"] = ned.cmd.isearch.expand,
    ["C-t"] = ned.cmd.isearch.abort,
    ["M-a"] = ned.cmd.isearch.export,
    ["M-o"] = ned.cmd.isearch.cursors_all,
    ["M-t"] = ned.cmd.isearch.query_replace,
  },
}
