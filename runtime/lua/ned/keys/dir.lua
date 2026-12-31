-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

ned.keymap.set_many("dir", {
  -- Moving and opening
  ["n"]         = { cmd = ned.cmd.move.down, when = "list.browsing" },
  ["p"]         = { cmd = ned.cmd.move.up, when = "list.browsing" },
  [">"]         = { cmd = ned.cmd.dir.next_dirline, when = "list.browsing" },
  ["<"]         = { cmd = ned.cmd.dir.prev_dirline, when = "list.browsing" },
  ["j"]         = { cmd = ned.cmd.dir.goto_file, when = "list.browsing" },
  ["f"]         = { cmd = ned.cmd.list.visit, when = "list.browsing" },
  ["o"]         = { cmd = ned.cmd.list.visit_other, when = "list.browsing" },
  ["^"]         = { cmd = ned.cmd.dir.up, when = "list.browsing" },
  ["TAB"]       = { cmd = ned.cmd.dir.subtree_toggle, when = "list.browsing" },
  ["<backtab>"] = { cmd = ned.cmd.dir.subtree_close, when = "list.browsing" },
  ["$"]         = { cmd = ned.cmd.dir.hide_subdir, when = "list.browsing" },

  -- What is listed
  ["/"]       = { cmd = ned.cmd.dir.narrow, when = "list.browsing" },
  ["."]       = { cmd = ned.cmd.dir.find_files, when = "list.browsing" },
  ["g"]       = { cmd = ned.cmd.dir.find_files_again, when = "list.browsing" },
  ["s"]       = { cmd = ned.cmd.dir.sort, when = "list.browsing" },
  ["r"]       = { cmd = ned.cmd.dir.layout_toggle, when = "list.browsing" },
  ["("]       = { cmd = ned.cmd.dir.details_toggle, when = "list.browsing" },
  ["C-x M-o"] = { cmd = ned.cmd.dir.omit_mode, when = "list.browsing" },

  -- Marking
  ["m"]   = { cmd = ned.cmd.dir.mark, when = "list.browsing" },
  ["u"]   = { cmd = ned.cmd.dir.unmark, when = "list.browsing" },
  ["U"]   = { cmd = ned.cmd.dir.unmark_all, when = "list.browsing" },
  ["t"]   = { cmd = ned.cmd.dir.toggle_marks, when = "list.browsing" },
  ["* m"] = { cmd = ned.cmd.dir.mark, when = "list.browsing" },
  ["* u"] = { cmd = ned.cmd.dir.unmark, when = "list.browsing" },
  ["* !"] = { cmd = ned.cmd.dir.unmark_all, when = "list.browsing" },
  ["* t"] = { cmd = ned.cmd.dir.toggle_marks, when = "list.browsing" },
  ["* c"] = { cmd = ned.cmd.dir.change_marks, when = "list.browsing" },
  ["* /"] = { cmd = ned.cmd.dir.mark_directories, when = "list.browsing" },
  ["* @"] = { cmd = ned.cmd.dir.mark_symlinks, when = "list.browsing" },
  ["* %"] = { cmd = ned.cmd.dir.mark_regexp, when = "list.browsing" },
  ["% m"] = { cmd = ned.cmd.dir.mark_regexp, when = "list.browsing" },
  ["% g"] = { cmd = ned.cmd.dir.mark_containing, when = "list.browsing" },

  -- Working on files
  ["C"]       = { cmd = ned.cmd.dir.copy, when = "list.browsing" },
  ["R"]       = { cmd = ned.cmd.dir.rename, when = "list.browsing" },
  ["% r"]     = { cmd = ned.cmd.dir.rename_regexp, when = "list.browsing" },
  ["% R"]     = { cmd = ned.cmd.dir.rename_regexp, when = "list.browsing" },
  ["D"]       = { cmd = ned.cmd.dir.delete, when = "list.browsing" },
  ["d"]       = { cmd = ned.cmd.dir.flag_delete, when = "list.browsing" },
  ["x"]       = { cmd = ned.cmd.dir.do_flagged_delete, when = "list.browsing" },
  ["+"]       = { cmd = ned.cmd.dir.create_directory, when = "list.browsing" },
  ["M-+"]     = { cmd = ned.cmd.dir.create_file, when = "list.browsing" },
  ["y"]       = { cmd = ned.cmd.dir.yank_menu, when = "list.browsing" },
  ["S"]       = { cmd = ned.cmd.dir.symlink, when = "list.browsing" },
  ["Y"]       = { cmd = ned.cmd.dir.relsymlink, when = "list.browsing" },
  ["H"]       = { cmd = ned.cmd.dir.hardlink, when = "list.browsing" },
  ["M"]       = { cmd = ned.cmd.dir.chmod, when = "list.browsing" },
  ["O"]       = { cmd = ned.cmd.dir.chown, when = "list.browsing" },
  ["G"]       = { cmd = ned.cmd.dir.chgrp, when = "list.browsing" },
  ["T"]       = { cmd = ned.cmd.dir.touch, when = "list.browsing" },
  ["c"]       = { cmd = ned.cmd.dir.compress_to, when = "list.browsing" },
  ["Z"]       = { cmd = ned.cmd.dir.compress, when = "list.browsing" },
  ["!"]       = { cmd = ned.cmd.dir.shell_command, when = "list.browsing" },
  ["&"]       = { cmd = ned.cmd.dir.async_shell_command, when = "list.browsing" },
  ["A"]       = { cmd = ned.cmd.dir.find_regexp, when = "list.browsing" },
  ["Q"]       = { cmd = ned.cmd.dir.find_replace_regexp, when = "list.browsing" },
  ["C-x C-q"] = ned.cmd.list.edit_toggle,

  -- Copying names
  ["w"]                        = { cmd = ned.cmd.dir.copy_name, when = "list.browsing" },
  ["W"]                        = { cmd = ned.cmd.dir.copy_dir, when = "list.browsing" },
  ["<remap> <path.copy_name>"] = { cmd = ned.cmd.dir.copy_name, when = "list.browsing" },
  ["<remap> <path.copy_dir>"]  = { cmd = ned.cmd.dir.copy_dir, when = "list.browsing" },
  ["<remap> <path.copy_full>"] = { cmd = ned.cmd.dir.copy_full, when = "list.browsing" },
})

ned.keymap.set_many("project-tree", {
  ["RET"] = { cmd = ned.cmd.dir.side_visit, when = "list.browsing" },
  ["q"]   = { cmd = ned.cmd.dir.side, when = "list.browsing" },
})

ned.keymap.set_many("archive", {
  ["C"] = { cmd = ned.cmd.archive.extract, when = "list.browsing" },
  ["U"] = { cmd = ned.cmd.archive.unmark_all, when = "list.browsing" },
  ["^"] = { cmd = ned.cmd.list.up, when = "list.browsing" },
  ["e"] = { cmd = ned.cmd.list.visit, when = "list.browsing" },
  ["f"] = { cmd = ned.cmd.list.visit, when = "list.browsing" },
  ["m"] = { cmd = ned.cmd.archive.mark, when = "list.browsing" },
  ["n"] = { cmd = ned.cmd.move.down, when = "list.browsing" },
  ["o"] = { cmd = ned.cmd.list.visit_other, when = "list.browsing" },
  ["p"] = { cmd = ned.cmd.move.up, when = "list.browsing" },
  ["s"] = { cmd = ned.cmd.archive.sort, when = "list.browsing" },
  ["u"] = { cmd = ned.cmd.archive.unmark, when = "list.browsing" },
})

-- Keep the toggle key the same in `dir` and `dir-edit`.
ned.keymap.set("dir-edit", "C-x C-q", ned.cmd.list.edit_toggle)

ned.menu.define {
  name   = "dir.yank",
  title  = "Yank marked files",
  groups = {
    {
      title = "Select yank operation on marked files",
      { "c", "Copy here", command = "dir.yank_copy" },
      { "r", "Move here", command = "dir.yank_move" },
      { "s", "Symlink here", command = "dir.yank_symlink" },
      { "y", "Relative symlink here", command = "dir.yank_relative_symlink" },
      { "h", "Hardlink here", command = "dir.yank_hardlink" },
    },
  },
}
