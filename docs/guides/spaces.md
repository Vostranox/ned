<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# Spaces

Use `\[space.switch]` to give a project its own tabs, windows and jump history.
Pick a space or type a new name. Open the project's files and arrange the windows.
Switch back to your previous space with the same command.

## Arrange two files side by side

1. Open the first file and use `\[window.split_right]`. Use `\[window.other]` to move between windows.
2. In the other window, open the second file with `\[file.find]`.
3. To put that layout aside, use `\[tab.rename]` to name the tab, then `\[tab.new]`
   to start another one. Use `\[tab.switch]` to return by name.

To keep only the current window in a tab, use `\[window.delete_others]`.
The files stay open. To compare their contents line by line, see the `diffs` guide.

## Keep projects apart

Use `\[space.new]` to start with one scratch window. Terminals, builds and agents keep running
when you leave a space. Use `\[space.rename]` to label it or `\[space.kill]` to remove it
and keep its buffers.

By default, `\[buffer.switch]` lists this space's buffers first, followed by the others.
To limit that picker, `\[terminal.switch]` and `\[buffer.list]` to the current space,
put this in `init.lua`.

```lua
ned.opt.space.buffers = "own"
```

You can still use `\[live.switch]` to find terminals and agents across all spaces.
Showing a buffer in a space adds it there. A buffer can belong to several spaces.
Use `\[space.add_buffer]` to share it or `\[space.move_buffer]` to move it.
See the `buffers` guide for hidden buffers.

## Give a Git worktree its own space

1. In Git status, use `\<git-page>\[git.worktree]` and enable *In a space*.
2. Create a worktree. Its status opens in a space named after the branch.
3. To return later, choose *Visit worktree* with *In a space* enabled.
   You can rename the space and still reach it this way.

The switch applies to one run. To keep it on by default, set `git.worktree_space`
to `true`. This also gives `\[agents.new_worktree]` its own space.
See the `modeline` guide to show the current space's name.
