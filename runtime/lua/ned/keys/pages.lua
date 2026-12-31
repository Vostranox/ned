-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Modal Help also uses these before the state's keys.
ned.keymap.__page_actions = {
  ["RET"] = ned.cmd.button.press,
  ["q"]   = ned.cmd.window.quit,
}
ned.keymap.set_many("page", ned.keymap.__page_actions)

ned.keymap.set_many("page", {
  ["<"]                          = ned.cmd.move.buffer_start,
  [">"]                          = ned.cmd.move.buffer_end,
  ["?"]                          = ned.cmd.help.describe_mode,
  ["g"]                          = ned.cmd.buffer.revert,
  ["h"]                          = ned.cmd.help.describe_mode,
  ["<remap> <edit.self_insert>"] = "undefined",
})

ned.keymap.set_many("foldable-sections", {
  ["M-n"] = ned.cmd.section.forward_sibling,
  ["M-p"] = ned.cmd.section.backward_sibling,
  ["TAB"] = ned.cmd.fold.toggle,
  ["^"]   = ned.cmd.section.up,
  ["n"]   = ned.cmd.section.forward,
  ["p"]   = ned.cmd.section.backward,
})

ned.keymap.set_many("undo-tree", {
  ["n"]       = ned.cmd.undo_tree.next,
  ["p"]       = ned.cmd.undo_tree.previous,
  ["b"]       = ned.cmd.undo_tree.backward,
  ["f"]       = ned.cmd.undo_tree.forward,
  ["<down>"]  = ned.cmd.undo_tree.next,
  ["<up>"]    = ned.cmd.undo_tree.previous,
  ["<left>"]  = ned.cmd.undo_tree.backward,
  ["<right>"] = ned.cmd.undo_tree.forward,
  ["a"]       = ned.cmd.undo_tree.stem_root,
  ["e"]       = ned.cmd.undo_tree.stem_end,
  ["w"]       = ned.cmd.undo_tree.next_root,
  ["l"]       = ned.cmd.undo_tree.goto_last_saved,
  ["r"]       = ned.cmd.undo_tree.goto_next_saved,
  ["m"]       = ned.cmd.undo_tree.diff_mark,
  ["u"]       = ned.cmd.undo_tree.diff_unmark,
  ["d"]       = ned.cmd.undo_tree.diff,
  ["E"]       = ned.cmd.undo_tree.compare,
  ["RET"]     = ned.cmd.undo_tree.confirm,
  ["q"]       = ned.cmd.undo_tree.quit,
  ["C-g"]     = ned.cmd.undo_tree.quit,

  ["<remap> <file.save>"] = ned.cmd.undo_tree.save,
})

ned.keymap.set_many("package-updates", {
  ["C-c C-c"] = ned.cmd.pkg.update_apply,
  ["C-c C-k"] = ned.cmd.pkg.update_discard,
})

-- Quitting leaves the trust decision open.
ned.keymap.set_many("project-trust", {
  ["C-c C-c"] = ned.cmd.project.trust,
  ["C-c C-k"] = ned.cmd.project.deny,
})
