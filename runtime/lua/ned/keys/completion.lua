-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

ned.keymap.set_many("completion-popup", {
  -- completion.keys decides when RET accepts a candidate.
  ["RET"]       = ned.cmd.completion.accept,
  ["TAB"]       = ned.cmd.completion.accept,
  ["C-RET"]     = ned.cmd.completion.accept,
  ["<down>"]    = ned.cmd.completion.next,
  ["<up>"]      = ned.cmd.completion.previous,
  ["M-n"]       = ned.cmd.completion.next,
  ["M-p"]       = ned.cmd.completion.previous,
  ["<backtab>"] = ned.cmd.completion.previous,
  ["M-TAB"]     = ned.cmd.completion.expand,
  ["M-SPC"]     = ned.cmd.completion.insert_separator,
  ["C-h"]       = ned.cmd.completion.doc_toggle,
  ["C-g"]       = ned.cmd.complete.quit,

  ["<remap> <move.down>"]          = ned.cmd.completion.next,
  ["<remap> <move.up>"]            = ned.cmd.completion.previous,
  ["<remap> <move.page_down>"]     = ned.cmd.completion.page_next,
  ["<remap> <move.page_up>"]       = ned.cmd.completion.page_previous,
  ["<remap> <view.page_down>"]     = ned.cmd.completion.page_next,
  ["<remap> <view.page_up>"]       = ned.cmd.completion.page_previous,
  ["<remap> <move.buffer_start>"]  = ned.cmd.completion.first,
  ["<remap> <move.buffer_end>"]    = ned.cmd.completion.last,
  ["<remap> <keyboard.quit_dwim>"] = ned.cmd.complete.quit,
})

ned.keymap.set_many("completion-inline", {
  ["TAB"]   = ned.cmd.completion.inline_accept,
  ["C-RET"] = ned.cmd.completion.inline_accept,
  ["M-n"]   = ned.cmd.completion.inline_next,
  ["M-p"]   = ned.cmd.completion.inline_previous,
})
