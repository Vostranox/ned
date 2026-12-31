-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

ned.keymap.set_many("menu", {
  ["<down>"]  = ned.cmd.menu.next_item,
  ["<up>"]    = ned.cmd.menu.previous_item,
  ["C-n"]     = ned.cmd.menu.next_item,
  ["C-p"]     = ned.cmd.menu.previous_item,
  ["M-RET"]   = ned.cmd.menu.push_item,
  ["<next>"]  = ned.cmd.menu.scroll_up,
  ["<prior>"] = ned.cmd.menu.scroll_down,
  ["C-v"]     = ned.cmd.menu.scroll_up,
  ["C-M-v"]   = ned.cmd.menu.scroll_down,
  ["C-s"]     = ned.cmd.menu.isearch_forward,
  ["C-r"]     = ned.cmd.menu.isearch_backward,
  ["C-h"]     = ned.cmd.menu.help,
  -- A menu item bound to q takes precedence.
  ["q"]       = ned.cmd.menu.quit,
  ["ESC"]     = ned.cmd.menu.quit,
  ["C-g"]     = ned.cmd.menu.quit,
  ["C-q"]     = ned.cmd.menu.quit_all,

  ["C-x s"]   = ned.cmd.menu.set,
  ["C-x C-s"] = ned.cmd.menu.save,
  ["C-x C-k"] = ned.cmd.menu.reset,
  ["C-x n"]   = ned.cmd.menu.history_next,
  ["C-x p"]   = ned.cmd.menu.history_previous,
  ["C-M-n"]   = ned.cmd.menu.history_next,
  ["C-M-p"]   = ned.cmd.menu.history_previous,

  -- isearch.done keeps the menu open. isearch.exit runs the match.
  ["<remap> <isearch.done>"] = ned.cmd.menu.isearch_done,
  ["<remap> <isearch.exit>"] = ned.cmd.menu.isearch_exit,
})

-- After moving to an item, RET runs it even if the menu binds RET.
ned.keymap.set_many("menu-navigation", {
  ["RET"]    = ned.cmd.menu.push_item,
  ["M-RET"]  = ned.cmd.menu.push_item,
  ["<down>"] = ned.cmd.menu.next_item,
  ["<up>"]   = ned.cmd.menu.previous_item,
  ["C-n"]    = ned.cmd.menu.next_item,
  ["C-p"]    = ned.cmd.menu.previous_item,
  ["C-s"]    = ned.cmd.menu.isearch_forward,
  ["C-r"]    = ned.cmd.menu.isearch_backward,
  -- Keep the selected item on an ignored letter. Explicit menu keys still win.
  ["[printable]"] = { cmd = "undefined", when = "menu.letter" },
})

ned.keymap.set_many("help-page-from-menu", {
  ["<remap> <help.quit>"]   = ned.cmd.menu.resume,
  ["<remap> <window.quit>"] = ned.cmd.menu.resume,
})
