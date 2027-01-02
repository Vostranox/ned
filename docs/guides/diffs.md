<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# Diffs

To compare a file with its last committed version (`HEAD`), run `\[compare.with_head]`.
By default, your buffer appears on the right, including unsaved edits.
The committed version on the left stays read-only.

To finish, use `\<comparison>\[compare.end]` (`\<comparison-in-normal>\[compare.end]`).
The keys in parentheses work in normal and special states.

## Choose what to compare

- Use `\[compare.with_index]` to compare with a read-only copy of the staged version.
  If a manual comparison is open, the first use closes it. Run it again
  to compare with the index.
- Use `\[compare.with_revision]` to choose a branch, tag or commit.
- Use `\[compare.files]` for any two files or `\[compare.buffers]` for two buffers.
  Choose the old version first and the new one second.
- To compare two open windows, select the old version, then the new one, then accept both
  defaults in `\[compare.buffers]`.

Use `\<comparison>\[compare.layout_toggle]` (`\<comparison-in-normal>\[compare.layout_toggle]`) to switch
between side-by-side and inline layouts. Inline shows removed lines above their
replacements. Use `\<on-compare-old-line>\[compare.visit_old_line]` on a removed
line to see it side by side.
To start in inline mode, put this in `init.lua`.

```lua
ned.opt.compare.layout = "inline"
```

Enable `compare.inline_head` to see changes against `HEAD` automatically in tracked files.
Use `compare.end` to turn this off for the current buffer and `\[compare.with_head]` to resume.

## Apply part of a change

Each block of changes is a hunk. Move between them with
`\<comparison>\[compare.next_hunk]` and `\[compare.previous_hunk]`
(`\<comparison-in-normal>\[compare.next_hunk]` and `\[compare.previous_hunk]`).

- To take the other version, use `\<comparison>\[compare.revert_hunk]`
  (`\<comparison-in-normal>\[compare.revert_hunk]`).
- To send your version to the other side, use `\<comparison>\[compare.copy_hunk]`
  (`\<comparison-in-normal>\[compare.copy_hunk]`). The destination must be writable.
- To undo a copy, run `compare.undo` (`\<comparison-in-normal>\[compare.undo]`) in the window where you made it.

## Stage part of a change

Use `\[git.compare_stage]` to compare a tracked file with an editable copy of
the Git index. To stage a change, copy a hunk into the index or edit the index
directly in the side-by-side layout. Run `compare.undo` in the window where
you started the change.

If converting the displayed text back to bytes would lose data, the index
stays read-only. You can still edit and stage the working file.

If Git refuses the edit, a filter changes it or you close the comparison before Git finishes,
look for your text in an unsaved buffer such as `a.txt (not staged)`. Editing that copy stages nothing.

## Edit a Git diff

Git status and diff buffers use `git.side_by_side`. By default, hunks appear
side by side when the window has at least 170 text columns and unified
otherwise. Set `git.side_by_side_min_width` to change the threshold.
Use `\<git-page>\[diff.side_by_side]` to switch layouts for this buffer.

To edit the working tree from Git status, place the cursor on an unstaged
hunk. In a Git diff, the new side must be the working tree. To edit staged
changes, select the file with `\[git.compare_stage]`.

1. Use `\<git-status>\[diff.edit_toggle]` in status or `\<git-diff>\[diff.edit_toggle]` in a Git diff.
2. Edit lines across one or more hunks. Typing updates the files' buffers too.
3. Use `\<git-diff-edit>\[diff.edit_toggle]` to save the files and finish
   or `\<git-diff-edit>\[diff.edit_abort]` to undo the edits and finish.

If a line cannot be applied, the diff stays open and ned waits to save the files.
Correct the line and try again, or copy the text you want to keep before aborting.
If you changed a file separately, ned can refuse to undo the diff edits to protect
those changes.

## Resolve a merge conflict

Open the unmerged file. In `emacs`, use `\<merge-conflicts>\[conflict.next]` to find a conflict
and run `conflict.menu` by name. In `ned-adv360`, use `\<merge-conflicts-in-normal>\[conflict.next]`
and `\<merge-conflicts-in-normal>\[conflict.menu]` in normal or special state.
Pick a version, keep both or edit the text yourself.

1. For more context, choose *Merge view*. The two versions appear above the file.
2. Take an upper pane's version with `conflict.merge_take`
   (`\<merge-view-versions-in-normal>\[conflict.merge_take]`). To keep both versions,
   take one and then the other. The second goes after the first.
   Use `compare.undo` (`\<merge-view-versions-in-normal>\[compare.undo]`) to undo a choice.
3. Use `conflict.merge_next` (`\<merge-view-in-normal>\[conflict.merge_next]`) to move all three windows
   to the next conflict.

After you remove the last conflict markers, review the result before saving and staging.
See the `git` guide for the commit.
