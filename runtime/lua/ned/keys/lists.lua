-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Rows with list.browsing stop working while you edit the list, so that you can type.
ned.keymap.set_many("list", {
  ["R"]   = { cmd = ned.cmd.buffer.rename, when = "jobs.browsing" },
  ["/"]   = { cmd = ned.cmd.list.refine, when = "list.browsing" },
  ["ESC"] = { cmd = ned.cmd.keyboard.quit_dwim, when = "list.browsing" },
  ["RET"] = { cmd = ned.cmd.list.visit_other, when = "list.browsing" },
  ["C-g"] = ned.cmd.keyboard.quit_dwim,
  ["g"]   = { cmd = ned.cmd.list.refresh, when = "list.browsing" },
  ["q"]   = { cmd = ned.cmd.window.quit, when = "list.browsing" },
})

ned.keymap.set_many("buffer-list", {
  ["R"]   = { cmd = ned.cmd.buffer.rename, when = "list.browsing" },
  ["d"]   = ned.cmd.buffer_list.mark_kill,
  ["k"]   = ned.cmd.buffer_list.mark_kill,
  ["s"]   = ned.cmd.buffer_list.mark_save,
  ["u"]   = ned.cmd.buffer_list.unmark,
  ["M-u"] = ned.cmd.buffer_list.unmark_backward,
  ["DEL"] = ned.cmd.buffer_list.unmark_backward,
  ["U"]   = ned.cmd.buffer_list.unmark_all,
  ["t"]   = ned.cmd.buffer_list.toggle_marks,
  ["* !"] = ned.cmd.buffer_list.unmark_all,
  ["* t"] = ned.cmd.buffer_list.toggle_marks,
  ["* u"] = ned.cmd.buffer_list.unmark,
  ["x"]   = ned.cmd.buffer_list.execute,
})

ned.keymap.set_many("compile-output", {
  ["<backtab>"] = { cmd = ned.cmd.compile.previous_message, when = "list.browsing" },
  ["C-c C-c"]   = { cmd = ned.cmd.list.visit_other, when = "list.browsing" },
  -- Without compile.runs, a results list could stop a build in another buffer.
  ["C-c C-k"]   = { cmd = ned.cmd.compile.kill, when = "compile.runs" },
  ["C-c C-s"]   = { cmd = ned.cmd.compile.send_input, when = "compile.runs" },
  ["C-c RET"]   = { cmd = ned.cmd.compile.open_link, when = "list.browsing" },
  ["TAB"]       = { cmd = ned.cmd.compile.next_message, when = "list.browsing" },
  ["g"]         = { cmd = ned.cmd.compile.recompile, when = "compile.runs" },
  ["n"]         = { cmd = ned.cmd.locus.next_no_select, when = "list.browsing" },
  ["p"]         = { cmd = ned.cmd.locus.previous_no_select, when = "list.browsing" },
})

-- With compilation output, results.items leaves navigation to compile-output.
ned.keymap.set_many("results", {
  ["n"]       = { cmd = ned.cmd.list.next, when = "results.items" },
  ["p"]       = { cmd = ned.cmd.list.previous, when = "results.items" },
  ["g"]       = { cmd = ned.cmd.list.refresh, when = "grep.reruns" },
  ["C-c C-o"] = { cmd = ned.cmd.list.toggle_context, when = "list.browsing" },
  ["{"]       = { cmd = ned.cmd.list.previous_file, when = "list.browsing" },
  ["}"]       = { cmd = ned.cmd.list.next_file, when = "list.browsing" },
  ["M-{"]     = ned.cmd.list.previous_file,
  ["M-}"]     = ned.cmd.list.next_file,
  ["C-o"]     = { cmd = ned.cmd.list.preview, when = "list.browsing" },
  ["e"]       = { cmd = ned.cmd.list.edit_toggle, when = "list.browsing" },
  ["o"]       = { cmd = ned.cmd.list.visit_other, when = "list.browsing" },
  ["r"]       = { cmd = ned.cmd.results.rename_buffer, when = "list.browsing" },
})

ned.keymap.set_many("list-edit", {
  ["C-c C-c"] = ned.cmd.list.edit_commit,
  ["C-c C-k"] = ned.cmd.list.edit_abort,
  ["C-g"]     = ned.cmd.keyboard.quit_dwim,
  ["C-x C-s"] = ned.cmd.list.edit_commit,
})

-- Bind permission letters explicitly so modal commands don't take them.
ned.keymap.set_many("fixed-width-field", {
  ["[printable]"] = ned.cmd.list.edit_overwrite,
  ["r"]           = ned.cmd.list.edit_overwrite,
  ["w"]           = ned.cmd.list.edit_overwrite,
  ["x"]           = ned.cmd.list.edit_overwrite,
  ["s"]           = ned.cmd.list.edit_overwrite,
  ["S"]           = ned.cmd.list.edit_overwrite,
  ["t"]           = ned.cmd.list.edit_overwrite,
  ["T"]           = ned.cmd.list.edit_overwrite,
  ["-"]           = ned.cmd.list.edit_overwrite,
  ["SPC"]         = ned.cmd.list.edit_overwrite,

  ["<remap> <edit.delete_backward_char>"] = ned.cmd.list.edit_overwrite_clear_backward,
  ["<remap> <edit.delete_backward_dwim>"] = ned.cmd.list.edit_overwrite_clear_backward,
  ["<remap> <edit.delete_char>"]          = ned.cmd.list.edit_overwrite_clear,
  ["<remap> <edit.delete_forward_dwim>"]  = ned.cmd.list.edit_overwrite_clear,
})
