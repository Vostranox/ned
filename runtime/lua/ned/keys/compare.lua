-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

ned.keymap.set_many("comparison-in-normal", {
  ["C"] = ned.cmd.compare.copy_hunk,
  ["R"] = ned.cmd.compare.revert_hunk,
  ["|"] = ned.cmd.compare.layout_toggle,
  ["~"] = ned.cmd.compare.swap,
  ["q"] = ned.cmd.compare["end"],
  ["Q"] = ned.cmd.compare["end"],

  ["<remap> <move.paragraph_forward>"]  = ned.cmd.compare.next_hunk,
  ["<remap> <move.paragraph_backward>"] = ned.cmd.compare.previous_hunk,
  ["<remap> <undo.undo>"]               = ned.cmd.compare.undo,
  ["<remap> <undo.redo>"]               = ned.cmd.compare.redo,
})

-- Old lines are read-only, so this key also works in insert state.
ned.keymap.set_many("on-compare-old-line", {
  ["RET"] = ned.cmd.compare.visit_old_line,
})

ned.keymap.set_many("merge-conflicts-in-normal", {
  ["m"]                                 = ned.cmd.conflict.menu,
  ["<remap> <move.paragraph_forward>"]  = ned.cmd.conflict.next,
  ["<remap> <move.paragraph_backward>"] = ned.cmd.conflict.previous,
})

ned.keymap.set_many("merge-view-in-normal", {
  ["<remap> <move.paragraph_forward>"]  = ned.cmd.conflict.merge_next,
  ["<remap> <move.paragraph_backward>"] = ned.cmd.conflict.merge_previous,
})

-- Undo in a read-only pane affects the file below.
ned.keymap.set_many("merge-view-versions-in-normal", {
  ["C"]                   = ned.cmd.conflict.merge_take,
  ["q"]                   = ned.cmd.conflict.merge_view,
  ["<remap> <undo.undo>"] = ned.cmd.compare.undo,
  ["<remap> <undo.redo>"] = ned.cmd.compare.redo,
})

ned.menu.define {
  name   = "conflict",
  title  = "Resolve the conflict",
  groups = {
    {
      title = "Keep",
      { "o", "Ours", command = "conflict.keep_ours" },
      { "t", "Theirs", command = "conflict.keep_theirs" },
      { "b", "Both", command = "conflict.keep_both" },
      { "B", "Base", command = "conflict.keep_base", inapt = "conflict.no_base" },
      { "c", "The version at point", command = "conflict.keep_current", inapt = "conflict.no_version" },
    },
    {
      title = "Merge",
      { "=", "Merge view", command = "conflict.merge_view" },
    },
  },
}
