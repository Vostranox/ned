-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

return {
  ["git.notes"] = {
    title = "Notes",
    arguments_when = "not_notes_merging",
    switches = {
      { "-n", "--dry-run", "Dry run (Prune only)" },
    },
    options = {
      { "-r", "--ref=", "Manipulate ref", source = "git-notes" },
      { "-s", "--strategy=", "Merge strategy", choices = { "manual", "ours", "theirs", "union", "cat_sort_uniq" } },
    },
    groups = {
      {
        title = "Configure local settings",
        -- Leave c free for Commit merge while a notes merge is pending.
        { "c", id = "core.notesRef", variable = { config = "core.notesRef", read = true }, when = "not_notes_merging" },
        { "d", id = "notes.displayRef", variable = { config = "notes.displayRef", read = true, multi = true } },
      },
      {
        title = "Configure global settings",
        { "C", id = "global.core.notesRef", variable = { config = "core.notesRef", read = true, global = true } },
        { "D", id = "global.notes.displayRef", variable = { config = "notes.displayRef", read = true, multi = true, global = true } },
      },
      {
        title = "Actions",
        when = "not_notes_merging",
        { "T", "Edit", command = "git.notes_edit", inapt = "git_notes_dry_run" },
        { "r", "Remove", command = "git.notes_remove", inapt = "git_notes_dry_run" },
        { "m", "Merge", command = "git.notes_merge", inapt = "git_notes_dry_run" },
        { "p", "Prune", command = "git.notes_prune" },
      },
      {
        title = "Actions",
        when = "notes_merging",
        { "c", "Commit merge", command = "git.notes_merge_commit" },
        { "a", "Abort merge", command = "git.notes_merge_abort" },
      },
    },
  },
}
