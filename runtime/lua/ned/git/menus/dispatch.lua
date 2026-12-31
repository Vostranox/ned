-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- `binding` follows changes to the key in Git buffers.

return {
  ["git.dispatch"] = {
    title = "Dispatch",
    groups = {
      {
        title = "Menus and commands",
        { "A", "Cherry-pick", id = "git.cherry_pick", binding = "A" },
        { "b", "Branch", id = "git.branch", binding = "b" },
        { "B", "Bisect", menu = "git.bisect" },
        { "c", "Commit", id = "git.commit", binding = "c" },
        { "C", "Clone", id = "git.clone", binding = "C" },
        { "d", "Diff", id = "git.diff", binding = "d" },
        { "D", "Diff (change)", id = "git.diff_change", binding = "D" },
        { "e", "Compare at point", id = "git.compare_at_point", binding = "e" },
        { "E", "Compare", menu = "git.compare" },
        { "f", "Fetch", id = "git.fetch", binding = "f" },
        { "F", "Pull", id = "git.pull", binding = "F" },
        { "h", "Help", command = "help.describe_mode" },
        { "H", "Section info", id = "git.section_info", binding = "H", when = "git" },
      },
      {
        { "i", "Ignore", id = "git.ignore", binding = "i" },
        { "I", "Init", id = "git.init", binding = "I" },
        { "j", "Jump to section", command = "git.status_jump", when = "status" },
        { "j", "Display status", command = "git.status_dwim", when = "not_status" },
        { "J", "Display buffer", id = "git.display_buffer", binding = "J" },
        { "l", "Log", id = "git.log", binding = "l" },
        { "L", "Log (change)", id = "git.log_change", binding = "L" },
        { "m", "Merge", id = "git.merge", binding = "m" },
        { "M", "Remote", id = "git.remote", binding = "M" },
        { "o", "Submodule", id = "git.submodule", binding = "o" },
        { "O", "Subtree", id = "git.subtree", binding = "O" },
        { "P", "Push", id = "git.push", binding = "P" },
        { "Q", "Command", command = "git.run_git_here" },
      },
      {
        { "r", "Rebase", id = "git.rebase", binding = "r" },
        { "t", "Tag", id = "git.tag", binding = "t" },
        { "T", "Notes", id = "git.notes", binding = "T" },
        { "V", "Revert", id = "git.revert", binding = "V" },
        { "w", "Apply patches", menu = "git.am" },
        { "W", "Patches", menu = "git.patch" },
        { "X", "Reset", id = "git.reset", binding = "X" },
        { "y", "Show refs", menu = "git.show_refs" },
        { "Y", "Cherries", id = "git.cherries", binding = "Y" },
        { "z", "Stash", id = "git.stash", binding = "z" },
        { "Z", "Worktree", id = "git.worktree", binding = "Z" },
        { "!", "Run", id = "git.run", binding = "!" },
      },
      {
        title = "Applying changes",
        when = "changes",
        { "a", "Apply", command = "git.apply" },
        { "3", "3-way apply", command = "git.apply_3way" },
        { "v", "Reverse", id = "git.reverse", binding = "v" },
        { "k", "Discard", id = "git.discard", binding = "k" },
      },
      {
        when = "changes",
        { "s", "Stage", id = "git.stage", binding = "s" },
        { "N", "Intent to add", command = "git.stage_intent_to_add" },
        { "u", "Unstage", id = "git.unstage", binding = "u" },
      },
      {
        when = "git",
        { "S", "Stage all", id = "git.stage_all", binding = "S" },
        { "G", "Stage everything", command = "git.stage_all_untracked" },
        { "U", "Unstage all", id = "git.unstage_all", binding = "U" },
      },
      {
        title = "Essential commands",
        when = "git",
        { "\\[git.refresh]", "Refresh current buffer", id = "git.refresh_current_buffer" },
        { "\\[git.quit]", "Quit buffer", id = "git.quit_buffer" },
        { "\\[fold.toggle]", "Toggle section at point", id = "git.toggle_section_at_point" },
        { "\\[git.visit]", "Visit thing at point", id = "git.visit_thing_at_point", fallback = "git.visit_other" },
      },
      {
        when = "git",
        { "\\[help.describe_mode]", "Show all key bindings", id = "git.all_bindings" },
      },
    },
  },
}
