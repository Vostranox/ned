-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

return {
  ["git.patch_create"] = {
    title = "Create patches",
    switches = {
      { "C-m r", "--rfc", "RFC subject prefix" },
      { "C-m l", "--cover-letter", "Add cover letter" },
      { "-b", "--ignore-space-change", "Ignore whitespace changes", detail = 7 },
      { "-w", "--ignore-all-space", "Ignore all whitespace", detail = 7 },
    },
    options = {
      { "C-m C-r", "--in-reply-to=", "In reply to", detail = 6 },
      { "C-m s", "--thread=", "Thread style", choices = { "deep", "shallow" }, detail = 6 },
      { "C-m C-f", "--from=", "From", detail = 6, source = "git-people" },
      { "C-m C-t", "--to=", "To", detail = 6, source = "git-people" },
      { "C-m C-c", "--cc=", "CC", detail = 6, source = "git-people" },
      { "C-m b", "--base=", "Insert base commit", source = "git-recent-revisions" },
      { "C-m v", "--reroll-count=", "Reroll count" },
      { "C-m d i", "--interdiff=", "Insert interdiff", detail = 5, source = "git-recent-revisions" },
      { "C-m d r", "--range-diff=", "Insert range-diff", source = "git-recent-revisions" },
      { "C-m p", "--subject-prefix=", "Subject prefix" },
      {
        "C-m D",
        "--cover-from-description=",
        "Use branch description",
        choices = { "message", "subject", "auto", "none" },
        detail = 5,
      },
      { "C-m n", "--notes=", "Insert commentary from notes", detail = 5, source = "git-notes" },
      { "C-m o", "--output-directory=", "Output directory", source = "existing-directory" },
      { "-U", "--unified=", "Context lines" },
      { "-M", "--find-renames=", "Detect renames" },
      { "-C", "--find-copies=", "Detect copies" },
      { "-A", "--diff-algorithm=", "Diff algorithm", choices = { "default", "minimal", "patience", "histogram" } },
      { "--", "--", "Limit to files", files = true, source = "git-files" },
    },
    groups = {
      {
        title = "Actions",
        { "c", "Create patches", command = "git.patch_create" },
      },
    },
  },

  ["git.patch_apply"] = {
    title = "Apply patch",
    switches = {
      { "-i", "--index", "Also apply to index" },
      { "-c", "--cached", "Only apply to index" },
      { "-3", "--3way", "Fall back on 3way merge" },
    },
    groups = {
      {
        title = "Actions",
        { "a", "Apply patch", command = "git.patch_apply" },
      },
    },
  },
}
