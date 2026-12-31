-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

ned.keymap.set_many("changed-on-disk", {
  ["C-c m a"] = ned.cmd.file.conflict_merge,
  ["C-c m b"] = ned.cmd.file.conflict_base,
  ["C-c m d"] = ned.cmd.file.conflict_diff,
  ["C-c m l"] = ned.cmd.file.conflict_take_disk,
  ["C-c m u"] = ned.cmd.file.conflict_keep_buffer,
})

ned.keymap.set_many("opened-by-program", {
  ["C-c C-c"] = ned.cmd.edit_session.finish,
  ["C-c C-k"] = ned.cmd.edit_session.cancel,
})

ned.keymap.set_many("auto-pairs", {
  -- An unbound <backspace> falls back to DEL.
  ["DEL"]                        = { cmd = ned.cmd.pairs.delete_backward, when = "pairs.between" },
  ["<remap> <edit.self_insert>"] = { cmd = ned.cmd.pairs.insert, when = "pairs.typed" },
})

ned.keymap.set_many("snippet-trigger", {
  ["TAB"] = { cmd = ned.cmd.snippet.expand, when = "snippet.expandable" },
})

ned.keymap.set_many("snippet-fields", {
  ["TAB"]                        = ned.cmd.snippet.next_field,
  ["<backtab>"]                  = ned.cmd.snippet.previous_field,
  ["C-g"]                        = ned.cmd.snippet.exit,
  -- Update mirrored fields in the same undo step.
  ["<remap> <edit.self_insert>"] = { cmd = ned.cmd.snippet.self_insert, when = "snippet.field_typing" },
})

ned.keymap.set_many("multiple-cursors", {
  ["C-'"] = ned.cmd.cursors.hide_unmatched_toggle,
  ["C-:"] = ned.cmd.cursors.repeat_command,
  ["C-g"] = ned.cmd.cursors.quit,
})

ned.keymap.set("only-cursor-lines", "C-g", ned.cmd.cursors.hide_unmatched_quit)

ned.keymap.set_many("indent-with-arrows", {
  ["<left>"]    = ned.cmd.edit.indent_rigidly_left,
  ["<right>"]   = ned.cmd.edit.indent_rigidly_right,
  ["S-<left>"]  = ned.cmd.edit.indent_rigidly_left_to_tab_stop,
  ["S-<right>"] = ned.cmd.edit.indent_rigidly_right_to_tab_stop,
})

ned.keymap.set_many("command-count", {
  ["0"]   = ned.cmd.prefix.digit,
  ["1"]   = ned.cmd.prefix.digit,
  ["2"]   = ned.cmd.prefix.digit,
  ["3"]   = ned.cmd.prefix.digit,
  ["4"]   = ned.cmd.prefix.digit,
  ["5"]   = ned.cmd.prefix.digit,
  ["6"]   = ned.cmd.prefix.digit,
  ["7"]   = ned.cmd.prefix.digit,
  ["8"]   = ned.cmd.prefix.digit,
  ["9"]   = ned.cmd.prefix.digit,
  ["-"]   = { cmd = ned.cmd.prefix.negative, when = "prefix.no_digits" },
  ["C-u"] = ned.cmd.prefix.universal,
})

-- After a macro stops, its remaining keys must not reach the buffer.
ned.keymap.set_many("macro-leftover-keys", {
  ["[printable]"] = ned.cmd.macro.discard_key,
  ["[t]"]         = ned.cmd.macro.discard_key,
})
