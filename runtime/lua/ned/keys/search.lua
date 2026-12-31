-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local search = {
  ["<backspace>"] = ned.cmd.isearch.delete_char,
  -- End the search without closing the menu.
  ["ESC"]         = { cmd = ned.cmd.isearch.done, when = "menu.shown" },
  ["RET"]         = ned.cmd.isearch.exit,
  ["C-M-%"]       = { cmd = ned.cmd.isearch.query_replace, args = { true } },
  ["C-g"]         = ned.cmd.isearch.abort,
  ["C-j"]         = { cmd = ned.cmd.isearch.printing_char, args = { "\n" } },
  ["C-q"]         = ned.cmd.isearch.quote_char,
  ["C-r"]         = ned.cmd.isearch.repeat_backward,
  ["C-S-s"]       = ned.cmd.search.in_region,
  ["C-s"]         = ned.cmd.isearch.repeat_forward,
  ["C-w"]         = ned.cmd.isearch.yank_word_or_char,
  ["C-y"]         = ned.cmd.isearch.yank,
  ["DEL"]         = ned.cmd.isearch.delete_char,
  ["M-%"]         = ned.cmd.isearch.query_replace,
  ["M-<"]         = ned.cmd.isearch.first,
  ["M->"]         = ned.cmd.isearch.last,
  ["M-c"]         = ned.cmd.isearch.toggle_case,
  ["M-e"]         = ned.cmd.isearch.edit,
  ["M-n"]         = ned.cmd.isearch.history_next,
  ["M-p"]         = ned.cmd.isearch.history_previous,
  ["M-r"]         = ned.cmd.isearch.toggle_regexp,
  ["M-s SPC"]     = ned.cmd.isearch.toggle_lax,
  ["M-s c"]       = ned.cmd.isearch.toggle_case,
  ["M-s e"]       = ned.cmd.isearch.edit,
  ["M-s l"]       = ned.cmd.isearch.expand,
  ["M-s o"]       = ned.cmd.isearch.export,
  ["M-s r"]       = ned.cmd.isearch.toggle_regexp,
  ["M-y"]         = ned.cmd.isearch.yank_pop,
  ["SPC"]         = ned.cmd.isearch.printing_char,
  -- A menu reserves even letters outside the explicit ASCII bindings below.
  ["[t]"]         = { cmd = ned.cmd.isearch.printing_char, when = "menu.letter" },
  ["[printable]"] = ned.cmd.isearch.printing_char,
}
-- Modal bindings take precedence over [printable], so bind each character.
for code = 33, 126 do
  search[string.char(code)] = ned.cmd.isearch.printing_char
end
ned.keymap.set_many("search", search)

-- A key that ends the search must wait so its command runs at the match.
ned.keymap.set("search:pending", "[t]", ned.cmd.isearch.settle_other)

ned.keymap.set_many("prompt:search-matches", {
  ["RET"]     = ned.cmd.isearch.exit,
  ["<down>"]  = ned.cmd.isearch.next_line,
  ["<up>"]    = ned.cmd.isearch.previous_line,
  ["C-s"]     = ned.cmd.isearch.repeat_forward,
  ["C-r"]     = ned.cmd.isearch.repeat_backward,
  ["M-n"]     = ned.cmd.isearch.history_next,
  ["M-p"]     = ned.cmd.isearch.history_previous,
  ["M-c"]     = ned.cmd.isearch.toggle_case,
  ["M-r"]     = ned.cmd.isearch.toggle_regexp,
  ["M-%"]     = ned.cmd.isearch.query_replace,
  ["C-M-%"]   = { cmd = ned.cmd.isearch.query_replace, args = { true } },
  ["C-S-s"]   = ned.cmd.search.in_region,
  ["M-s SPC"] = ned.cmd.isearch.toggle_lax,
  ["M-s c"]   = ned.cmd.isearch.toggle_case,
  ["M-s l"]   = ned.cmd.isearch.expand,
  ["M-s o"]   = ned.cmd.isearch.export,
  ["M-s r"]   = ned.cmd.isearch.toggle_regexp,
  ["C-g"]     = ned.cmd.isearch.abort,

  ["<remap> <move.down>"]                       = ned.cmd.isearch.next_line,
  ["<remap> <move.up>"]                         = ned.cmd.isearch.previous_line,
  ["<remap> <move.buffer_start>"]               = ned.cmd.isearch.first,
  ["<remap> <move.buffer_end>"]                 = ned.cmd.isearch.last,
  ["<remap> <prompt.input_start>"]              = ned.cmd.isearch.first,
  ["<remap> <prompt.next_line_or_history>"]     = ned.cmd.isearch.next_line,
  ["<remap> <prompt.previous_line_or_history>"] = ned.cmd.isearch.previous_line,
})
