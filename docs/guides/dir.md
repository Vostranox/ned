<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# Directories

Run `\[dir.open]` to list a directory. Use `\<dir>\[list.visit]` to open an entry,
`\<dir>\[list.visit_other]` to open it in another window and `\<dir>\[dir.up]`
to go up a level. From a file, use `\[dir.or_file]` to open its directory with the
cursor on that file.

## Find a file

- Use `\<dir>\[dir.narrow]` to filter as you type. Submit an empty filter to clear it.
- Use `\<dir>\[dir.sort]` to switch between name order with directories first and
  modification date with the newest entry first. Use `\<dir>\[dir.details_toggle]`
  to hide or show details such as sizes and dates.
- Use `\<dir>\[dir.subtree_toggle]` to expand a directory in place or fold it again.
  Use `\<dir>\[dir.layout_toggle]` for a preview and, where available, the parent directory.
- To search below the marked directories, use `\<dir>\[dir.find_files]`. With no
  marked directories, ned asks where to search. At the `Fd` prompt, try `-t f -e rs`
  to list Rust files. Searches on a remote host need `fd` there.
- Refresh with `\<dir>\[dir.find_files_again]`. In search results this lets you
  revise the directories and query before searching again.
- Use `\[dir.jump_dwim]` to return to a directory whose listing is still open.
  For hidden listings in the switcher, see the `buffers` guide.

Each directory gets its own buffer by default. To reuse a buffer in the
same window, put this in `init.lua`. ned keeps listings open while you
edit names or another window shows them.

```lua
ned.opt.dir.reuse_buffer = true
```

## Copy or move several files

1. Use `\<dir>\[dir.mark]` on each file or on a selection of rows. To match a pattern,
   use `\<dir>\[dir.mark_regexp]` for names or `\<dir>\[dir.mark_containing]` for
   saved file contents.
2. Check the visible `*` marks. Use `\<dir>\[dir.unmark]` to remove one or
   `\<dir>\[dir.unmark_all]` to clear all marks and deletion flags.
3. Use `\<dir>\[dir.copy]` to copy or `\<dir>\[dir.rename]` to move the marked files.
   Choose an existing destination directory. For a single file you can also
   give a new name.

Hidden entries keep their marks. Copy, move and delete skip hidden marks.
If no `*` marks are visible, these commands act on the current entry.

When copying, press `!` at an overwrite prompt to replace all remaining
unchanged files. Dir asks before merging each directory. If a destination
file changes while you answer, Dir skips that merge and reports the conflict.

Create a destination with `\<dir>\[dir.create_directory]`. To gather files from several
open listings, mark the files, open the destination and use `\<dir>\[dir.yank_menu]`
to copy, move or link them there.

Use `\[dir.ops_log]` to check progress and failures. Use `\[dir.ops_cancel]` to stop
the current operation and drop queued ones. Completed changes remain in place.

## Edit names in the listing

Use `\<dir>\[list.edit_toggle]` to edit several names directly. You can also change
link targets and Unix permissions where shown. Use `\<list-edit>\[list.edit_commit]`
to apply the edits or `\<list-edit>\[list.edit_abort]` to discard them.
Clearing a name adds a deletion flag when you apply the edits.
Use `\<dir>\[dir.do_flagged_delete]` to review and confirm those deletions separately.

## Search inside files

Use `\<dir>\[dir.find_regexp]` to list matching lines from the saved files.
Use `\<dir>\[dir.find_replace_regexp]` to review replacements one by one, including
matches in unsaved edits. Both commands use the marked entries or the current entry
and search directories recursively.

## Run a command on marked files

Mark a few text files, then use `\<dir>\[dir.shell_command]`.
In a shell with `wc`, try `wc -l *` to count their lines together.
Use `wc -l ?` to run the command once per file. With neither placeholder, ned appends
one file name per command. Leave the placeholders unquoted.

To keep browsing while a longer command runs, use `\<dir>\[dir.async_shell_command]`.
Look for the output in a terminal. See the `terminals` guide to work with it.

## Delete files

Use `\<dir>\[dir.delete]` to delete the visible entries marked `*`, or the current
entry if no `*` marks are visible. For a separate deletion list, use
`\<dir>\[dir.flag_delete]` on each entry, then `\<dir>\[dir.do_flagged_delete]`
to review the visible `D` flags. Use `\<dir>\[dir.unmark]` to clear a flag.

Check the names and counts before confirming. Deleting a directory includes
all its contents, even files hidden by a filter. Deleting a symbolic link
removes only the link.

**Deletion is permanent by default.** To move files to the trash, open `\[settings.menu]`,
choose **All options** and then **dir**, and enable `dir.delete_by_moving_to_trash`.
Use `\[settings.save]` to keep the setting. It also applies to the file action
`\<actions:file>\[act.delete_file]`. In a directory listing the question starts
with **Trash** when this setting is on and **Delete** for permanent deletion.

With this setting on, ned uses the Recycle Bin on Windows, the Trash on macOS
and the freedesktop trash on Linux and other Unix systems. Remote files go to
the host's trash. If the move fails, ned reports the error and never falls
back to permanent deletion.

On macOS, moving a folder to the Trash can work even if a subfolder blocks
permanent deletion. Permanent deletion removes entries one by one, so a
permission error can leave a partly deleted tree.

## Pack and unpack files

- To pack marked files, use `\<dir>\[dir.compress_to]` and give the archive a name
  such as `backup.zip`. The extension sets the format. Packing needs `sh` and the
  corresponding programs, such as `zip` or `tar` and `gzip`.
- Use `\<dir>\[dir.compress]` to compress or expand each entry separately.
  Compressing `notes.txt` replaces it with `notes.txt.gz`. Compressing a directory
  creates a `.tar.gz` archive and keeps the directory.

## Browse an archive

Open an archive to browse it without unpacking it. ned reads ZIP, tar,
gzip-compressed tar and Zstandard-compressed tar directly. Install `bsdtar`
for 7z, RAR, xz or bzip2 tarballs and tar archives with GNU sparse entries
in PAX format.

- Use `\<archive>\[list.visit]` to enter a directory or open a file read-only.
  Use `\<archive>\[list.up]` to go up a level. Changing directories clears archive marks.
- To edit decoded text, use `\[buffer.read_only_toggle]` and save a separate
  copy. Raw byte views stay read-only. The archive stays unchanged.
- Use `\<archive>\[archive.mark]` to choose entries, then
  `\<archive>\[archive.extract]` to extract them. With no marks, ned extracts
  the current entry. Decline an overwrite to keep existing files and extract the rest.

You can browse tar archives larger than 4 GiB. ned opens individual files up to
512 MiB directly from the archive. Extract larger files first. If ned can't
extract a large file on a remote host, run `bsdtar` there.

## Keep a project tree open

Use `\[dir.side]` to open the tree. Expand a directory with `\<dir>\[dir.subtree_toggle]`
and open a file with `\<project-tree>\[dir.side_visit]`.
Run `\[dir.side]` again to hide the tree.

The tree follows the active file by default. Turn off `dir.side_follow` to stay where you are.
Use `\[dir.side_root]` to choose a different root.
