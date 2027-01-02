<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# Files

Open a file with `\[file.find]` and save with `\[file.save]`.
For a new file, enter its name.

To save and work under another name, use `\[file.write]`.
It asks before replacing another file, even with a prefix. The first save uses the new
location's `.editorconfig` settings for trailing blanks and the final newline.

## Open at a line

Paste a location into the file prompt. Try `main.cpp:10:4` for the fourth character on line 10
or `main.cpp:10-14` to select those lines. You can also pass a location to `ned` in a shell.

Use `\[path.copy_full]` to copy the full path or `\[path.copy_name]` for the file name.
Both include the selected line range. Clear the selection to leave out line numbers.
See the `dir` guide to browse the surrounding directory.

## Read encrypted text

Install GnuPG and make sure `gpg` is on your PATH. Open a local `.gpg` file
from Dir or with `\[file.find]`. GnuPG handles any passphrase prompt.

ned opens decrypted text read-only and leaves it out of saved sessions.
If the text exceeds 64 MiB, ned refuses to open it. You can't create or save
encrypted files in ned.

Search with `\[search.forward]`. ned blocks commands that would list matches
in a separate buffer. Close the decrypted buffer with `\[buffer.kill]` when
you finish. Text you copied can remain on the clipboard or in the kill ring.

## Read a large file

Text files must be smaller than 4 GiB, both on disk and after decoding.
You can browse larger tar archives. See the `dir` guide.

You can start reading while a file loads. Searches cover only the text loaded so far.
Wait for the spinner beside the file name to stop before editing or searching the whole file.

If folding or structural movement is missing, look up `syntax.whole_tree_max_bytes`
in `\[help.search]`. A file can have syntax colours even when ned has no tree for the whole file.

## Save changes

- Use `\[file.save_some]` to choose which modified files to save. Resolve conflicts first.
- If the file changes on disk, click the mode line warning to compare versions.
  To overwrite, use `\[file.save]` and confirm. If the file changes again or becomes
  unreadable, ned stops the save and keeps your edits.
- If a save fails, check `\[messages.show]` for the error and the location of any recovery copy.
- If a remote connection drops or a privileged helper does not confirm a save,
  the write may already have finished. Check the file before retrying and keep
  your edited buffer open until you know which version is on disk.
- To edit a protected local file, use `\[file.sudo_edit]` and follow the permission prompt.
  Saving with `sudo` or the macOS dialog requires Perl.

By default, `whitespace.trim_on_save` removes trailing spaces and tabs and
extra blank lines at the end of a file. Markdown keeps them. Set
`whitespace.trim_skip_modes` to choose which modes keep them.
Use `\[whitespace.cleanup]` to clean up the selection or the whole buffer before saving.

## Fix text that looks wrong

Use `\[file.show_encoding]` to check the encoding and line endings.
If the text looks garbled, try `\[file.reopen_with_encoding]` to read the bytes again.
To convert text you can already read, use `\[file.set_encoding]`.

Saving keeps mixed line endings. To make them uniform, choose the ending you want
with `\[file.set_line_endings]`, even if the mode line already shows it.

To start new files with a UTF-8 byte-order mark and Windows line endings,
put this in `init.lua`. A project's `.editorconfig` can override these defaults.

```lua
ned.opt.files.encoding = "UTF-8 with BOM"
ned.opt.files.eol = "CRLF"
```

If ned shows raw bytes, use `\[file.set_encoding]` to decode them.
Undo skips the raw view. If you edited it first, decoding starts a new undo history.

For raw bytes, run `\[hex.find_file]` and use `\<hex>\[hex.goto_offset]` to jump to an offset.

## Open a remote file

1. Use `\[file.find]` and type `/ssh:`. Choose a host or enter a path such as
   `/ssh:me@host:~/notes`. For a different port, use `/ssh:me@host#2222:~/notes`.
2. Use `\<picker>\[completion.insert]` on a host to list its home directory.
   You can use a short name from `~/.ssh/config`.
3. If asked, enter your password in the prompt. Use `\<prompt>\[prompt.abort]` to cancel.

To edit a file as root over SSH, open `/ssh:me@host|sudo:host:/path` if `sudo` on the host
can run without a password.

Use `\[buffer.revert]` to pick up outside changes to an SSH file.
Install language servers on the remote host. See the `languages` guide.

## Open Linux files from Windows

In `\[file.find]`, type `/wsl:` to choose a distribution.
For example, `/wsl:Debian:~/` opens your Debian home directory.

Check `wsl.run_inside` to see which tools run in the distribution.
Include `compile` to run builds there. Use `\[terminal.new_wsl]` for a Linux shell.

## View images and PDFs

In an image, `\<image>\[image.zoom_in]` and `\[image.zoom_out]` zoom.
Running `ui.text_scale_up` or `ui.text_scale_down` by name changes the text size.

For PDFs, install Poppler's `pdftoppm` to render pages, `pdfinfo` to count
them and `pdftotext` to search. If needed, set `pdf.program` to the path
of `pdftoppm`. ned looks for the other tools beside it.
Use `\<pdf>\[pdf.fit_width]` to read across the page and
`\<pdf>\[pdf.search]` to find text.
