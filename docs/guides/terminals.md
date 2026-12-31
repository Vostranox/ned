<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# Terminals and shells

## Open and switch terminals

Use `\[terminal.new_here]` for a shell in this window and directory.
Use `\[terminal.toggle]` for the project's full-width terminal.
Set `terminal.shell` for interactive shells and `shell.program` for builds and shell commands.

- Use `\[terminal.switch]` to choose a terminal and `\[live.back]` to return to your file.
  In the switcher, use `\<picker>\[picker.preview_toggle]` to check the screen.
- While typing in a terminal, use the leader followed by `\<leader:terminal-input>\[buffer.rename]` to name it
  or by `\<leader:terminal-input>\[terminal.zoom]` to enlarge it. Zoom again to restore your windows.
- While typing in a terminal, use `\<terminal-input>\[terminal.paste_clipboard]` to paste from the clipboard.
- To send keys directly to a program, use `\<terminal-input>\[terminal.passthrough_toggle]`.
  Use `\<terminal-passthrough>\[terminal.passthrough_toggle]` to leave passthrough.

Only keys bound in `terminal-passthrough` reach ned during passthrough.
To paste from the clipboard there, put this in `init.lua`.

```lua
ned.keymap.set("terminal-passthrough", "C-S-v", ned.cmd.terminal.paste_clipboard)
```

## Send code from a file

Select the code or put the cursor on a line. With multiple cursors, only the primary selection
goes to the terminal or fills a compile or shell prompt. A rectangle includes just its columns.

- Use `\[terminal.send]` to paste it into a ned terminal. Focus stays in your file.
  Without bracketed paste, ned drops a single line's ending and refuses to paste several lines.
- Use `\[terminal.send_target]` to pick the project's recipient.
- Use `\[terminal.send_region]` to run the selection or current line in the default terminal.

## Edit a command before running it

At an integrated shell prompt, use `\<terminal-input>\[terminal.copy_mode]` to enter copy state.
Move to the character you want to edit. By default, the insert keys open the line editor there.
To turn this off, set `ned.opt.terminal.line_mode = false` in `init.lua`.

While typing in the terminal, use the leader followed by
`\<leader:terminal-input>\[terminal.edit_input]` to edit from the end of the line with either setting.
Use `\<prompt>\[prompt.submit]` to run the line or `\[prompt.abort]` to restore it.
Use `\<terminal-line-edit>\[terminal.line_to_shell]` for shell completion.

If the shell doesn't report a prompt, check the echo area and `terminal.shell_integration`.

## Copy output or visit an error

1. Use `\<terminal-input>\[terminal.copy_mode]` to move, search and copy.
2. Use `\<terminal-copy>\[terminal.prompt_previous]` to find an earlier prompt
   and `\<terminal-copy>\[terminal.select_output]` to select its output.

While typing in the terminal, use the leader followed by
`\<leader:terminal-input>\[terminal.screen_to_buffer]` to save the screen in a buffer
or `\<leader:terminal-input>\[terminal.history_to_buffer]` to include the whole history.

For compiler output, use `\[terminal.to_compile]` on a command or run it in the terminal
for the last command. Use `\[locus.next]` to visit the next diagnostic.

Use `\[compile.recompile]` to run the command again in its original directory.

## Call ned from a shell

`ned --wait FILE` and `ned -` start ned if you have a display. Without one, start ned
on your desktop first.

- Use `ned --wait FILE` when another program needs an editor. Finish with
  `\<opened-by-program>\[edit_session.finish]`. Closing the buffer or quitting also finishes
  the edit if you saved the original file and made no further changes.
- Pipe output into a buffer with `git status --short | ned - --title changes`.
- With ned running, use `ned cd` to open the shell's directory or give it another path.
- In Bash, run `eval "$(ned shell-init bash)"` after your aliases. It replaces any `e` alias.
  Use `e notes.txt` to open a file. For a file named like a command, `e help` and `e ./help` both work.

Pipe one `path:line:column: text` per result to `ned locations --title results`.
Count lines and columns from 1. You can omit the column. Keep the space before the message.
Use `\[locus.next]` to step through the list.

If a name ends in `:12`, give the column too so ned can tell where the name ends.
If the name contains `:12:` followed by a space or looks like a full position such as
`:12:3:notes.txt`, use `ned call locations.show` with an absolute path and positions
counted from 0. This example lists line 3, column 4.

```sh
ned call locations.show '{"title":"results","items":[{"path":"/work/part:12: notes.txt","line":2,"col":3}]}'
```

## Match the shell to your project

At a shell prompt, use `\[terminal.cd_to_editor]` to move to the directory of the
last editor window you worked in. Run `ned pwd` to print the selected window's directory.

On Windows, open a file in WSL and run `\[terminal.new_wsl]` for a shell in that distribution.
To use Linux terminals by default there, include `"terminal"` in `wsl.run_inside`.
See the `files` guide for WSL paths.

## Use an external terminal

Look up `terminal.external` with `\[help.search]` for a tmux example.
Change the pane name in the actions you use. Set `terminal.target` to `"external"` to send
commands there. Try `\[terminal.dir]` to check the directory.

## When a program ends

In copy state, use `\<terminal-copy>\[terminal.quit]` to close an exited terminal
or `\[terminal.restart]` to run its program again.
To keep a shell's output after exit, turn off `terminal.kill_buffer_on_exit`.
