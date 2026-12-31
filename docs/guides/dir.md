<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# Directories

Run `\[dir.open]` to list a directory. Use `\<dir>\[list.visit]` to open an entry,
`\<dir>\[list.visit_other]` to open it in another window and `\<dir>\[dir.up]`
to go up a level.

## Find a file

- Use `\<dir>\[dir.narrow]` to shorten the list and `\<dir>\[dir.sort]` to change its order.
- Use `\<dir>\[dir.details_toggle]` to see permissions, sizes and dates.
  Refresh with `\<dir>\[dir.find_files_again]`.
- Use `\[dir.jump_dwim]` to return to a directory you visited earlier.
  For hidden listings in the switcher, see the `buffers` guide.

## Copy or move several files

1. Use `\<dir>\[dir.mark]` on each file. To select by name, use
   `\<dir>\[dir.mark_regexp]`. To search inside the files, use `\<dir>\[dir.mark_containing]`.
2. Use `\<dir>\[dir.unmark]` to remove an entry
   or `\<dir>\[dir.unmark_all]` to start over.
3. Use `\<dir>\[dir.copy]` to copy the marked files or `\<dir>\[dir.rename]`
   to move them. With no marks, these work on the current entry.

Create a destination with `\<dir>\[dir.create_directory]`.
To stop a running file operation and drop queued ones, run `\[dir.ops_cancel]`.

## Run a command on marked files

Mark a few text files, then use `\<dir>\[dir.shell_command]`.
In a shell with `wc`, try `wc -l *` to count their lines together.
Use `?` in place of `*` to run a command once per file.

To keep browsing while a longer command runs, use `\<dir>\[dir.async_shell_command]`.
Look for the output in a terminal. See the `terminals` guide to work with it.

## Delete files

Use `\<dir>\[dir.delete]` and check the names before confirming.
For a separate deletion list, use `\<dir>\[dir.flag_delete]` on each entry,
then `\<dir>\[dir.do_flagged_delete]`.

Check `dir.delete_by_moving_to_trash` with `\[help.search]` to see when files go to the trash.

## Pack and unpack files

- To pack marked files, use `\<dir>\[dir.compress_to]` and give the archive a name
  such as `backup.zip`. The extension sets the format.
- Open an archive to browse its contents. Use `\<archive>\[list.visit]` to read a member.
- Use `\<archive>\[archive.mark]` to choose members, then
  `\<archive>\[archive.extract]` to write them to a directory.

## Keep a project tree open

Use `\[dir.side]` to open the tree. Expand a directory with `\<dir>\[dir.subtree_toggle]`
and open a file with `\<project-tree>\[dir.side_visit]`.
Run `\[dir.side]` again to hide the tree.

The tree follows the active file by default. Turn off `dir.side_follow` to stay where you are.
To reuse one buffer when browsing directories, put this in `init.lua`.

```lua
ned.opt.dir.reuse_buffer = true
```
