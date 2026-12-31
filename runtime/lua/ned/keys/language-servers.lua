-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

ned.keymap.set_many("diagnostic-list", {
  ["n"] = { cmd = ned.cmd.list.next, when = "list.browsing" },
  ["p"] = { cmd = ned.cmd.list.previous, when = "list.browsing" },
})

ned.keymap.set_many("language-server-list", {
  ["k"] = { cmd = ned.cmd.lsp.list_stop, when = "list.browsing" },
})

ned.keymap.set_many("diagnostic-prefix", {
  ["C"]   = ned.cmd.lsp.diagnostics_clear,
  ["C-w"] = ned.cmd.lsp.diagnostics_copy,
  ["c"]   = ned.cmd.lsp.diagnostics_check,
  ["f"]   = ned.cmd.lsp.code_action_quickfix,
  ["h"]   = ned.cmd.lsp.diagnostics_at_point,
  ["l"]   = ned.cmd.lsp.diagnostics_list,
  ["n"]   = ned.cmd.lsp.diagnostics_next,
  ["p"]   = ned.cmd.lsp.diagnostics_previous,
})
-- The title in the key hints.
ned.keymap.define("diagnostic-prefix", { doc = "diagnostics" })

ned.menu.define {
  name   = "lsp.menu",
  title  = "LSP",
  groups = {
    {
      { "t", "Retry server lookup", command = "lsp.retry_lookup", when = "lsp.lookup_unsuccessful" },
      { "r", "Restart the server", command = "lsp.restart" },
      { "s", "Shut the server down", command = "lsp.stop" },
      { "l", "Show the server's log", command = "lsp.log" },
      { "L", "List the servers", command = "lsp.list" },
      { "a", "Code actions…", command = "lsp.code_actions" },
      { "n", "Rename the symbol…", command = "lsp.rename" },
    },
  },
}
