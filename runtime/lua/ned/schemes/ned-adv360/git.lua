-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

return {
  ["git-page"] = {
    ["RET"] = ned.cmd.git.visit_other,
    ["<backspace>"] = ned.cmd.git.preview,
    [","] = ned.cmd.git.section_next,
    ["."] = ned.cmd.git.section_previous,
    ["M-{"] = ned.cmd.diff.next_file,
    ["M-}"] = ned.cmd.diff.previous_file,
    -- C-m is distinct from RET, which stays free for visits.
    ["C-m o"] = ned.cmd.git.conflict_keep_upper,
    ["C-m t"] = ned.cmd.git.conflict_keep_lower,
    ["C-m b"] = ned.cmd.git.conflict_keep_both,
    ["C-m B"] = ned.cmd.git.conflict_keep_base,
    ["C-m c"] = ned.cmd.git.conflict_keep_current,
    ["C-m a"] = ned.cmd.git.conflict_keep_all,
  },

  ["git-diff"] = {
    ["M-a"] = ned.cmd.diff.edit_toggle,
  },

  -- A second M-a discards edits to the diff.
  ["git-diff-edit"] = {
    ["M-a"] = ned.cmd.diff.edit_abort,
  },

  ["git-diff-edit-in-normal"] = {
    ["RET"] = ned.cmd.git.visit_other,
    [","] = ned.cmd.git.section_next,
    ["."] = ned.cmd.git.section_previous,
  },

  ["on-git-hunk"] = {
    ["/"] = ned.cmd.diff.refine_hunk,
    ["M-a"] = ned.cmd.diff.edit_toggle,
  },

  ["git-rebase-plan"] = {
    ["M-a"] = ned.cmd.git.rebase_move_down,
    ["M-e"] = ned.cmd.git.rebase_move_up,
  },

  ["git-blame"] = {
    ["M-RET"] = ned.cmd.git.blame_show_commit,
    [","] = ned.cmd.git.blame_next_chunk,
    ["."] = ned.cmd.git.blame_previous_chunk,
    ["w"] = ned.cmd.blame.copy_hash,
    ["C-w"] = ned.cmd.git.blame_copy_short_hash,
  },

  diff = {
    [","] = ned.cmd.diff.hunk_next,
    ["."] = ned.cmd.diff.hunk_previous,
    ["/"] = ned.cmd.diff.refine_hunk,
  },

  ["file-in-git"] = {
    ["C-M-/"] = ned.cmd.git.hunk_compare,
    ["C-M-,"] = ned.cmd.git.hunk_next,
    ["C-M-."] = ned.cmd.git.hunk_previous,
  },

  ["git-hunk-prefix"] = {
    [","] = ned.cmd.git.hunk_next,
    ["."] = ned.cmd.git.hunk_previous,
    ["["] = ned.cmd.git.hunk_next,
    ["]"] = ned.cmd.git.hunk_previous,
  },

  -- Repeat the movement keys here so they still work after staging or reverting.
  repeats = {
    {
      [","] = ned.cmd.git.hunk_next,
      ["."] = ned.cmd.git.hunk_previous,
      ["["] = ned.cmd.git.hunk_next,
      ["]"] = ned.cmd.git.hunk_previous,
      ["*"] = { cmd = ned.cmd.git.hunk_show, repeats = false },
      ["R"] = ned.cmd.git.hunk_revert_to_head,
      ["S"] = ned.cmd.git.hunk_stage,
      ["n"] = ned.cmd.git.hunk_revert,
      ["t"] = ned.cmd.git.hunk_toggle_staged,
      ["u"] = ned.cmd.git.hunk_unstage,
      ["{"] = { cmd = ned.cmd.git.hunk_show_previous, repeats = false },
      ["}"] = { cmd = ned.cmd.git.hunk_show_next, repeats = false },
    },
    -- The last group that has a command wins, so only these four repeat after moving.
    {
      [","] = ned.cmd.git.hunk_next,
      ["."] = ned.cmd.git.hunk_previous,
      ["["] = ned.cmd.git.hunk_next,
      ["]"] = ned.cmd.git.hunk_previous,
    },
  },
}
