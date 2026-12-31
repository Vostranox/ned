<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# Diffs

To compare a file with its last commit, open the file and run `\[compare.with_head]`.
Edit your file on the right. The revision on the left stays read-only.

To finish, use `\<comparison>\[compare.end]` (`\<comparison-in-normal>\[compare.end]`).
The keys in parentheses work in normal and special states.

## Choose what to compare

- Use `\[compare.with_index]` to compare with the staged version or `\[compare.with_revision]`
  to choose a branch, tag or commit.
- Use `\[compare.files]` for any two files or `\[compare.buffers]` for two buffers.
  Choose the old version first and the new one second.
- To compare two open windows, select the old version, then the new one, then accept both
  defaults in `\[compare.buffers]`.

Use `\<comparison>\[compare.layout_toggle]` (`\<comparison-in-normal>\[compare.layout_toggle]`) to switch
between side by side and inline. Inline shows removed lines above their replacements. In either scheme,
`\<on-compare-old-line>\[compare.visit_old_line]` on a removed line opens it side by side.
To start in inline mode, put this in `init.lua`.

```lua
ned.opt.compare.layout = "inline"
```

Enable `compare.inline_head` to see changes against `HEAD` as you open tracked files.

## Apply part of a change

Each block of changes is a hunk. Move between them with
`\<comparison>\[compare.next_hunk]` and `\[compare.previous_hunk]`
(`\<comparison-in-normal>\[compare.next_hunk]` and `\[compare.previous_hunk]`).

- To take the other version, use `\<comparison>\[compare.revert_hunk]`
  (`\<comparison-in-normal>\[compare.revert_hunk]`).
- To send your version to the other side, use `\<comparison>\[compare.copy_hunk]`
  (`\<comparison-in-normal>\[compare.copy_hunk]`). The destination must be writable.
- To undo a copy, run `compare.undo` (`\<comparison-in-normal>\[compare.undo]`) in the window where you made it.

To stage hunks one at a time, run `\[git.compare_stage]` on a tracked file.
In the working file's window, copy a hunk into the index. It takes effect immediately.

If Git refuses the edit, a filter changes it or you close the comparison before Git finishes,
look for your text in an unsaved buffer such as `a.txt (not staged)`. Editing that copy stages nothing.

## Edit a Git diff

In Git status, use `\<git-page>\[diff.side_by_side]` to switch between side by side and unified layouts.

In a Git diff, use `\<git-diff>\[diff.edit_toggle]` on a working tree hunk.
Typing changes the file's buffer too. Use `\<git-diff-edit>\[diff.edit_toggle]` to save
or `\<git-diff-edit>\[diff.edit_abort]` to undo the edits and leave.

## Resolve a merge conflict

Open the unmerged file. In `emacs`, use `\<merge-conflicts>\[conflict.next]` to find a conflict
and run `conflict.menu` by name. In `ned-adv360`, use `\<merge-conflicts-in-normal>\[conflict.next]`
and `\<merge-conflicts-in-normal>\[conflict.menu]` in normal or special state.
Pick a version, keep both or edit the text yourself.

1. For more context, choose *Merge view*. The two versions appear above the file.
2. Take an upper pane's version with `conflict.merge_take`
   (`\<merge-view-versions-in-normal>\[conflict.merge_take]`).
   Use `compare.undo` (`\<merge-view-versions-in-normal>\[compare.undo]`) to undo a choice.
3. Use `conflict.merge_next` (`\<merge-view-in-normal>\[conflict.merge_next]`) to move all three windows
   to the next conflict.

After you remove the last conflict markers, review the result before saving and staging.
See the `git` guide for the commit.
