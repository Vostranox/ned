<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# Git

Use `\[git.status_dwim]` to see the current repository's changes.
You need Git 2.39.0 or later on the host that runs Git.
On Windows, check `wsl.run_inside` to see whether Git runs in WSL.

Click to place the cursor or drag to select text. Click a fold arrow in the
heading or left fringe, or double-click an expandable heading, to open or
close the section. Double-click a commit, a file without a fold, or a line
in a hunk to visit it. Middle-click to visit in another window.
In a log, click the *show more history* hint to load more commits.

## Stage and commit

1. In status, put the cursor on a file or hunk, or select just the lines you want.
   Use `\<git-page>\[git.stage]` to stage the change.
   To take it out of the index, use `\<git-page>\[git.unstage]`.
2. Open `\<git-page>\[git.commit]` and choose *Commit*.
3. Write the message. Use `\<opened-by-program>\[edit_session.finish]` to commit
   or `\<opened-by-program>\[edit_session.cancel]` to cancel.

While writing, use `\<git-commit-message>\[git.commit_toggle_diff]` to show or hide
the changes you’ll commit, in the message if Git included them or in another window.

Use `\<git-commit-message>\[git.commit_previous_message]` to recall an older message.
Run `git.commit_next_message` with `\[command.execute]` to move forward again.
Going past the newest message restores your original draft.

To act on several rows, mark each with `\<git-status>\[git.mark]`.
Marks take priority over the selection and current row.
Use `\<git-status>\[git.unmark_all]` to clear them.

## Discard changes or drop stashes

`\<git-page>\[git.discard]` removes changes from the working tree. For staged changes,
it also removes them from the index. **It deletes untracked files.**

On a stash row, `\<on-git-stash>\[git.stash_drop]` and *Discard* in Dispatch
act on marked stashes, selected stashes or the current stash, in that order.
They ignore marked files and hunks. On the *Stashes* heading with no marks
or selection, *Discard* asks whether to drop **all stashes**.

## Continue after a stop

Resolve the conflicts and stage the result, including any fixes in other files.
Reopen `\<git-page>\[git.rebase]`, `\<git-page>\[git.cherry_pick]` or
`\<git-page>\[git.revert]` and choose *Continue*.

- At a rebase *edit* stop, *Continue* folds staged changes into the commit.
  You can also use *Extend* or make a separate commit before continuing.
  If you split a commit, *Abort* returns to the original branch tip.
- *Apply* and *Revert changes* leave the result staged alongside anything already staged.
  *Skip* and *Abort* protect earlier edits even when the patch changes the same file.
- *Skip* and *Abort* leave unrelated unstaged changes alone during a cherry-pick or revert.
  They name edits at risk. Without Git's automatic merge tree, *Skip* can discard
  unstaged edits in an unresolved file without asking.

With `ned-adv360`, the rebase plan keeps the leader and the usual movement keys.
Use `\<git-rebase-plan>\[git.rebase_show_commit]` to see a commit.
To show it or scroll its window up, run `git.rebase_show_or_scroll_up` with `\[command.execute]`.

## Stage changes while editing

In a tracked file, the gutter shows changes since `HEAD` as you type. Staged lines appear dimmer.
If the gutter is off, use `\[git.gutter_toggle]` to enable it. If only the bars are hidden,
use `\[git.gutter_bars_show]`. The hunk commands also work with the bars hidden.

- Use `\<file-in-git>\[git.hunk_next]` and `\[git.hunk_previous]` to move between changes.
- Use `\<file-in-git>\[git.hunk_show]` to preview a hunk.
  In the preview, use `\<git-hunk-preview>\[git.peek_stage]` to stage it
  or `\<git-hunk-preview>\[git.peek_quit]` to close the preview.
- Use `\<file-in-git>\[git.hunk_unstage]` to unstage a hunk.
  See the `diffs` guide to compare revisions and resolve conflicts.

For wider bars and no gutter in Org files, put this in `init.lua`.

```lua
ned.opt.git.gutter_bar_width = 3
ned.option.set("git.gutter", false, { mode = "org" })
```

## Switch branches and share work

In Git status, open `\<git-page>\[git.branch]` to create or check out a branch.
Git menus apply only the settings you can see. If an action cannot use a setting,
the menu stays open and tells you which one to change.

To work on another branch while keeping your changes here,
open a worktree in its own space. See the `spaces` guide.

A hard reset asks before discarding uncommitted changes or overwriting untracked
files, including ignored files. This check stays on even with `git.confirm_rewrite`
off. If the branch, commit or a listed file changes while you decide, run the
command again to review what would be lost.

After a fetch, *Unpulled from* lists commits missing from your branch. If you
configured only a push remote, status checks the branch of the same name there.
Use `\<git-status>\[git.status_jump]` to find the section, `\<foldable-sections>\[fold.toggle]`
to expand it and `\<git-page>\[git.visit]` on a commit to inspect its changes.

Use `\<git-page>\[git.push]` to choose a destination. To push a branch and a tag together,
turn on `--atomic`, choose *explicit refspecs*, select the remote and enter both names
separated by a space, for example `main v1.0`. If either update fails, neither changes.

*Force with lease* checks that the remote refs still have the expected values.
*Force without lease* (`--force`) can overwrite someone else's work on every ref
you push, including tags. The `keys` guide shows how to change this menu.

## Inspect history

In status, open `\<git-page>\[git.log_menu]` and turn on *Show graph* to see
how branches connect. Choose *Follow renames in file logs* to include changes
under a file's earlier names. Use `\<menu>\[menu.save]` to keep the menu settings.

Use *Limit to files* (`--`) in Log, Diff or Create patches to choose paths.
In the Log menu, press `-p` for *Show diffs* to read patches under their commits.
Press `-s` for *Show diffstats* to see a summary by file. To trace lines, choose
`-L` and enter a range such as `1,20:README.md`.

To see advanced filters like *Show commits since* and *Show commits until*,
set the detail level for both Log menus in `init.lua`.

```lua
-- Set the detail level of Git log menus
ned.menus.edit("git.log_menu", {}, { detail = 7 })
ned.menus.edit("git.log_refresh", {}, { detail = 7 })
```

In a Git buffer, use the refresh menus directly or open `\<git-page>\[git.dispatch]`.

- In `\<git-page>\[git.log_refresh]` (*Log (change)*), choose *Toggle visibility* to show
  authors and dates beside commits and stashes. *Cycle style* switches between dates
  and ages. In a log you can also change the query.
- In `\<git-page>\[git.diff_refresh]` (*Diff (change)*), toggle *hunk refinement*
  or *syntax highlighting* in status, staging, a stash, a diff or a revision.
  These switches require `git.diff_text` set to `"syntax"`, the default.
  In a diff or revision you can also change the diff arguments.

Use `\<menu>\[menu.save]` in either refresh menu to keep its switches for future
refreshes, even from another Git view. Saving outside a file log leaves its
*Follow renames* setting alone.

To trace a line, run `\[git.blame_toggle]` in its file. The file stays read-only during blame.
Use `\<git-blame>\[git.blame_visit]` to see the commit's changes to this file or
`\<git-blame>\[git.blame_show_commit]` for the whole commit.
Use `\<git-blame>\[git.blame_quit]` to leave blame.

For a quick check while editing, use `\[blame.line_toggle]` to see each line's commit
in the echo area as you move. Use `\[git.file_dispatch]` to find more actions on the current file.

## Check a slow operation

Use `\<git-page>\[git.process_buffer]` to read Git's output.
If progress stops, check for a sign-in prompt.
Use `\<git-command-log>\[git.process_kill]` on the entry to stop the process.

Use `\<git-page>\[git.refresh]` to retry a failed status read.
For a large repository, turn off `git.refresh_hidden_status` to defer updates until
you return to status.
