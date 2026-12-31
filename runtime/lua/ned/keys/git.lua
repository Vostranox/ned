-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

ned.keymap.set_many("git-page", {
  -- Moving and visiting
  ["{"]     = ned.cmd.diff.previous_file,
  ["}"]     = ned.cmd.diff.next_file,
  ["M-{"]   = ned.cmd.diff.previous_file,
  ["M-}"]   = ned.cmd.diff.next_file,
  ["RET"]   = ned.cmd.git.visit,
  ["C-RET"] = ned.cmd.git.visit_worktree,
  ["M-1"]   = ned.cmd.git.section_level_1,
  ["M-2"]   = ned.cmd.git.section_level_2,
  ["M-3"]   = ned.cmd.git.section_level_3,
  ["M-4"]   = ned.cmd.git.section_level_4,

  -- Changes
  ["s"] = ned.cmd.git.stage,
  ["S"] = ned.cmd.git.stage_all,
  ["u"] = ned.cmd.git.unstage,
  ["U"] = ned.cmd.git.unstage_all,
  ["k"] = ned.cmd.git.discard,
  ["v"] = ned.cmd.git.reverse,
  ["K"] = ned.cmd.git.file_untrack,
  ["R"] = ned.cmd.git.file_rename,

  -- The page
  ["g"]   = ned.cmd.git.refresh,
  ["q"]   = ned.cmd.git.quit,
  ["M-q"] = ned.cmd.git.quit_kill,
  ["M-Q"] = ned.cmd.git.quit_kill_all,
  ["$"]   = ned.cmd.git.process_buffer,
  ["C-w"] = ned.cmd.git.copy_section_value,
  ["M-w"] = ned.cmd.git.copy_hash,
  ["M-W"] = ned.cmd.git.copy_short_hash,

  -- Commands and menus
  ["A"]       = ned.cmd.git.cherry_pick,
  ["B"]       = ned.cmd.git.bisect,
  ["b"]       = ned.cmd.git.branch,
  ["C"]       = ned.cmd.git.clone,
  ["c"]       = ned.cmd.git.commit,
  ["D"]       = ned.cmd.git.diff_refresh,
  ["d"]       = ned.cmd.git.diff,
  ["E"]       = ned.cmd.git.compare,
  ["e"]       = ned.cmd.git.compare_dwim,
  ["F"]       = ned.cmd.git.pull,
  ["f"]       = ned.cmd.git.fetch,
  ["H"]       = ned.cmd.git.describe_section,
  ["h"]       = ned.cmd.git.dispatch,
  ["?"]       = ned.cmd.git.dispatch,
  ["C-c C-c"] = ned.cmd.git.dispatch,
  ["I"]       = ned.cmd.git.init,
  ["i"]       = ned.cmd.git.gitignore,
  ["J"]       = ned.cmd.git.display_repository_buffer,
  ["L"]       = ned.cmd.git.log_refresh,
  ["l"]       = ned.cmd.git.log_menu,
  ["M"]       = ned.cmd.git.remote,
  ["m"]       = ned.cmd.git.merge,
  ["O"]       = ned.cmd.git.subtree,
  ["o"]       = ned.cmd.git.submodule,
  ["'"]       = ned.cmd.git.submodule,
  ["P"]       = ned.cmd.git.push,
  ["r"]       = ned.cmd.git.rebase,
  ["T"]       = ned.cmd.git.notes,
  ["t"]       = ned.cmd.git.tag,
  ["V"]       = ned.cmd.git.revert,
  ["W"]       = ned.cmd.git.patch,
  ["w"]       = ned.cmd.git.am,
  ["X"]       = ned.cmd.git.reset,
  ["x"]       = ned.cmd.git.reset_quickly,
  ["Y"]       = ned.cmd.git.cherry,
  ["y"]       = ned.cmd.git.show_refs,
  ["Z"]       = ned.cmd.git.worktree,
  ["%"]       = ned.cmd.git.worktree,
  ["z"]       = ned.cmd.git.stash,
  [">"]       = ned.cmd.git.sparse_checkout,
  ["!"]       = ned.cmd.git.run,
  [":"]       = ned.cmd.git.run_git_here,
  ["Q"]       = ned.cmd.git.run_git_here,
  ["|"]       = ned.cmd.diff.side_by_side,
})

ned.keymap.set_many("git-status", {
  ["C-x C-q"] = ned.cmd.diff.edit_toggle,
  ["j"]       = ned.cmd.git.status_jump,
  -- m merges, u and U unstage.
  [";"]       = ned.cmd.git.mark,
  ["M-u"]     = ned.cmd.git.unmark,
  ["M-U"]     = ned.cmd.git.unmark_all,
})

ned.keymap.set_many("git-diff", {
  ["C-x C-q"] = ned.cmd.diff.edit_toggle,
})

-- Keep the side switch in sync with git-diff-edit.
ned.keymap.set("git-side-by-side", "M-d", ned.cmd.diff.other_side)

-- edit_toggle tries to save the files when editing ends.
ned.keymap.set_many("git-diff-edit", {
  ["C-x C-s"] = ned.cmd.diff.edit_toggle,
  ["C-c C-c"] = ned.cmd.diff.edit_toggle,
  ["C-x C-q"] = ned.cmd.diff.edit_toggle,
  ["C-c C-k"] = ned.cmd.diff.edit_abort,
  ["M-d"]     = ned.cmd.diff.other_side,
  ["C-g"]     = ned.cmd.keyboard.quit_dwim,
})

-- In insert state these letters still enter text.
ned.keymap.set_many("git-diff-edit-in-normal", {
  ["n"]   = ned.cmd.section.forward,
  ["p"]   = ned.cmd.section.backward,
  ["TAB"] = ned.cmd.fold.toggle,
  ["s"]   = ned.cmd.git.stage,
  ["u"]   = ned.cmd.git.unstage,
  ["RET"] = ned.cmd.git.visit,
})

ned.keymap.set_many("git-log", {
  ["+"] = ned.cmd.git.log_double_limit,
  ["-"] = ned.cmd.git.log_half_limit,
  ["="] = ned.cmd.git.log_toggle_limit,
})

ned.keymap.set_many("git-log-select", {
  ["."]       = ned.cmd.git.log_select_pick,
  ["e"]       = ned.cmd.git.log_select_pick,
  ["C-c C-c"] = ned.cmd.git.log_select_pick,
  ["q"]       = ned.cmd.git.log_select_quit,
  ["C-c C-k"] = ned.cmd.git.log_select_quit,
})

ned.keymap.set("git-command-log", "k", ned.cmd.git.process_kill)

ned.keymap.set_many("on-git-hunk", {
  ["C-x C-q"] = ned.cmd.diff.edit_toggle,
  ["a"]       = ned.cmd.git.apply,
})

ned.keymap.set("on-git-file", "a", ned.cmd.git.apply)

ned.keymap.set_many("on-git-stash", {
  ["A"] = ned.cmd.git.stash_pop,
  ["a"] = ned.cmd.git.stash_apply,
  ["k"] = ned.cmd.git.stash_drop,
})

-- Git waits for the todo list, so require an explicit finish or abort.
ned.keymap.set_many("git-rebase-plan", {
  ["n"]   = ned.cmd.move.down,
  ["p"]   = ned.cmd.move.up,
  ["RET"] = ned.cmd.git.rebase_show_commit,
  ["SPC"] = ned.cmd.git.rebase_show_or_scroll_up,
  ["DEL"] = ned.cmd.git.rebase_show_or_scroll_down,

  ["c"]   = ned.cmd.git.rebase_pick,
  ["r"]   = ned.cmd.git.rebase_reword,
  ["w"]   = ned.cmd.git.rebase_reword,
  ["e"]   = ned.cmd.git.rebase_edit_line,
  ["m"]   = ned.cmd.git.rebase_edit_line,
  ["s"]   = ned.cmd.git.rebase_squash,
  ["S"]   = ned.cmd.git.rebase_squish,
  ["f"]   = ned.cmd.git.rebase_fixup,
  ["A"]   = ned.cmd.git.rebase_alter,
  ["F"]   = ned.cmd.git.rebase_alter,
  ["d"]   = ned.cmd.git.rebase_drop,
  ["k"]   = ned.cmd.git.rebase_kill_line,
  ["C-k"] = ned.cmd.git.rebase_kill_line,

  ["b"]   = ned.cmd.git.rebase_break,
  ["x"]   = ned.cmd.git.rebase_exec,
  ["l"]   = ned.cmd.git.rebase_label,
  ["t"]   = ned.cmd.git.rebase_reset,
  ["u"]   = ned.cmd.git.rebase_update_ref,
  ["y"]   = ned.cmd.git.rebase_insert,
  ["z"]   = ned.cmd.git.rebase_noop,
  ["M M"] = ned.cmd.git.rebase_merge,
  ["M t"] = ned.cmd.git.rebase_merge_toggle_editmsg,

  ["M-n"]      = ned.cmd.git.rebase_move_down,
  ["M-p"]      = ned.cmd.git.rebase_move_up,
  ["M-<down>"] = ned.cmd.git.rebase_move_down,
  ["M-<up>"]   = ned.cmd.git.rebase_move_up,
  ["C-x C-t"]  = ned.cmd.git.rebase_move_up,

  ["<remap> <window.quit>"]          = "undefined",
  ["<remap> <window.quit_and_kill>"] = "undefined",
})

-- Finish and cancel come from opened-by-program.
ned.keymap.set_many("git-commit-message", {
  ["M-p"]     = ned.cmd.git.commit_previous_message,
  ["M-n"]     = ned.cmd.git.commit_next_message,
  ["C-c d"]   = ned.cmd.git.commit_toggle_diff,
  ["C-c C-s"] = ned.cmd.git.commit_signoff,
  ["C-c C-w"] = ned.cmd.git.commit_insert_revision,
})

ned.keymap.set_many("git-blame", {
  ["RET"] = ned.cmd.git.blame_visit,
  ["n"]   = ned.cmd.git.blame_next_chunk,
  ["p"]   = ned.cmd.git.blame_previous_chunk,
  ["M-w"] = ned.cmd.blame.copy_hash,
  ["q"]   = ned.cmd.git.blame_quit,
  ["B"]   = ned.cmd.git.blame_menu,
})

ned.keymap.set_many("git-old-version", {
  ["RET"] = ned.cmd.git.blob_visit_file,
  ["q"]   = ned.cmd.window.quit,
})

ned.keymap.set("file-in-git", "C-x v", ned.keymap.ref("git-hunk-prefix"))

ned.keymap.set_many("git-hunk-prefix", {
  ["*"] = ned.cmd.git.hunk_show,
  ["R"] = ned.cmd.git.hunk_revert_to_head,
  ["S"] = ned.cmd.git.hunk_stage,
  ["["] = ned.cmd.git.hunk_previous,
  ["]"] = ned.cmd.git.hunk_next,
  ["n"] = ned.cmd.git.hunk_revert,
  ["t"] = ned.cmd.git.hunk_toggle_staged,
  ["u"] = ned.cmd.git.hunk_unstage,
  ["{"] = ned.cmd.git.hunk_show_previous,
  ["}"] = ned.cmd.git.hunk_show_next,
})
-- The title in the key hints.
ned.keymap.define("git-hunk-prefix", { doc = "git-gutter" })

-- Opening a preview ends the repeat group.
ned.keys.repeats {
  ["*"] = { cmd = ned.cmd.git.hunk_show, repeats = false },
  ["R"] = ned.cmd.git.hunk_revert_to_head,
  ["S"] = ned.cmd.git.hunk_stage,
  ["["] = ned.cmd.git.hunk_previous,
  ["]"] = ned.cmd.git.hunk_next,
  ["n"] = ned.cmd.git.hunk_revert,
  ["t"] = ned.cmd.git.hunk_toggle_staged,
  ["u"] = ned.cmd.git.hunk_unstage,
  ["{"] = { cmd = ned.cmd.git.hunk_show_previous, repeats = false },
  ["}"] = { cmd = ned.cmd.git.hunk_show_next, repeats = false },
}

-- Only take the paging keys when the preview cuts off removed lines.
local cut = "vc.hunk_cut"
ned.keymap.set_many("git-hunk-preview", {
  ["*"]       = ned.cmd.git.hunk_show,
  ["ESC"]     = ned.cmd.git.peek_quit,
  ["<next>"]  = { cmd = ned.cmd.git.peek_page_down, when = cut },
  ["<prior>"] = { cmd = ned.cmd.git.peek_page_up, when = cut },
  ["C-v"]     = { cmd = ned.cmd.git.peek_page_down, when = cut },
  ["C-g"]     = ned.cmd.git.peek_quit,
  ["M-v"]     = { cmd = ned.cmd.git.peek_page_up, when = cut },
  ["R"]       = { cmd = ned.cmd.git.hunk_revert_to_head, repeats = false },
  ["S"]       = ned.cmd.git.peek_stage,
  ["["]       = ned.cmd.git.hunk_show_previous,
  ["]"]       = ned.cmd.git.hunk_show_next,
  ["a"]       = ned.cmd.git.hunk_show_all,
  ["c"]       = ned.cmd.git.peek_copy,
  ["e"]       = ned.cmd.git.hunk_compare,
  ["n"]       = ned.cmd.git.hunk_show_next,
  ["p"]       = ned.cmd.git.hunk_show_previous,
  ["q"]       = ned.cmd.git.peek_quit,
  ["r"]       = ned.cmd.git.peek_revert,
  ["t"]       = ned.cmd.git.peek_toggle_staged,
  ["u"]       = ned.cmd.git.peek_unstage,
  ["{"]       = ned.cmd.git.hunk_show_previous,
  ["}"]       = ned.cmd.git.hunk_show_next,
})
