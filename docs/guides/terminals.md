<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# Terminals and shells

## Open and switch terminals

Use `\[terminal.new_here]` for a shell in this window and directory.
Use `\[terminal.toggle]` for the project's full-width terminal.
Set `terminal.shell` for interactive shells and `shell.program` for builds and shell commands.

- Use `\[terminal.switch]` to choose a terminal and `\[live.back]` to return to your file.
  In the switcher, use `\<picker>\[picker.preview_toggle]` to check the screen.
- In terminal input, press the leader (`keys.leader_alt`), then `\<leader:terminal-input>\[buffer.rename]` to
  name the terminal or `\<leader:terminal-input>\[terminal.zoom]` to fill the tab. Zoom again to restore your windows.
- Paste from the clipboard with `\<terminal-input>\[terminal.paste_clipboard]`.
- To send keys directly to a program, use `\<terminal-input>\[terminal.passthrough_toggle]`.
  Use `\<terminal-passthrough>\[terminal.passthrough_toggle]` to leave passthrough.

Only keys bound in `terminal-passthrough` reach ned during passthrough.
To paste from the clipboard there, put this in `init.lua`.

```lua
-- Paste from the clipboard in terminal passthrough mode
ned.keymap.set("terminal-passthrough", "C-S-v", ned.cmd.terminal.paste_clipboard)
```

## Answer an async shell command

Run `\[shell.async_project]` in the project root or `\[shell.async_here]` in the current directory.
The output opens in copy state. When the program asks a question, use
`\<shell-output>\[shell.send_input]` and press Return to send one line. The Password prompt
masks what you type and keeps it out of input history.

For direct keyboard input, use `\<terminal-copy>\[terminal.char_mode]`. A program such as sudo
may show nothing as you type a password. Use `\<terminal-input>\[terminal.copy_mode]` to return to copy state.

## Send code from a file

Select the code or put the cursor on a line. With multiple cursors, only the primary selection
goes to the terminal or fills a compile or shell prompt. A rectangle includes just its columns.

- Use `\[terminal.send]` to paste it into a ned terminal. Focus stays in your file.
  Without bracketed paste, ned drops a single line's ending and refuses to paste several lines.
- Use `\[terminal.send_target]` to pick the project's recipient.
- Use `\[terminal.send_region]` to run the selection or current line in the default terminal.

## Edit a command before running it

At a shell prompt, use `\<terminal-input>\[terminal.copy_mode]` to enter copy state.
Move to the character you want to edit. By default, the insert keys open the line editor there.
To turn this off, set `ned.opt.terminal.line_mode = false` in `init.lua`.

While typing in the terminal, use the leader followed by
`\<leader:terminal-input>\[terminal.edit_input]` to edit from the end of the line with either setting.
Use `\<prompt>\[prompt.submit]` to run the line or `\[prompt.abort]` to restore it.
Use `\<terminal-line-edit>\[terminal.line_to_shell]` for shell completion.

The line editor needs shell integration. It works in Bash, Zsh, fish and, on Windows,
PowerShell. If ned can't find the prompt, check `terminal.shell_integration` and start a new shell.

## Copy output or visit an error

With shell integration, Alt-click a command's output to copy it. To copy the
last command's output from the keyboard, press the terminal leader followed
by `\<leader:terminal-input>\[terminal.copy_output]`.

To select earlier output with the keyboard, follow these steps.

1. Use `\<terminal-input>\[terminal.copy_mode]` to move, search and copy.
2. Use `\<terminal-copy>\[terminal.prompt_previous]` to find an earlier prompt
   and `\<terminal-copy>\[terminal.select_output]` to select its output.
3. Use `\<terminal-copy>\[terminal.copy_region]` to copy the selection and resume typing
   in the shell, or `\<terminal-copy>\[terminal.char_mode]` to return without copying.

While typing in the terminal, use the leader followed by
`\<leader:terminal-input>\[terminal.screen_to_buffer]` to save the screen in a buffer
or `\<leader:terminal-input>\[terminal.history_to_buffer]` to include the whole history.

Each capture replaces the earlier capture in the same buffer.

Use `\[terminal.to_compile]` to open the last command and its output in a compilation buffer.
In copy state it uses the command at the cursor. Jump to the next diagnostic with `\[locus.next]`.
The first time you use `\[compile.recompile]` on that output, ned shows the command
for review before running it in its original directory.

## Call ned from a shell

`ned --wait FILE` and `ned -` start ned if you have a display. From a shell without
a display, you can send files and text to an editor already running on your desktop.

- Use `ned --wait FILE` when another program needs an editor. Finish with
  `\<opened-by-program>\[edit_session.finish]`. Closing the buffer or quitting also finishes
  the edit if you saved the original file and made no further changes.
- Pipe output into a buffer with `git status --short | ned - --title changes`.
  A running daemon without a display keeps the buffer in its parked workspace.
  Run `ned -c` in a desktop terminal and confirm the restart to see that workspace.
  A daemon without a display refuses piped text if it is exiting or was started
  with `-Q`, which skips saving state across restarts.
- With ned running, use `ned cd` to open the shell's directory or give it another path.
- In Bash, run `eval "$(ned shell-init bash)"` after your aliases. It replaces any `e` alias.
  Use `e notes.txt` to open a file and `cdn` to switch to the selected window's directory.
  For a file named like a command, `e help` and `e ./help` both work.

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

By default, a shell's buffer closes on exit. Turn off `terminal.kill_buffer_on_exit`
to keep the output. In copy state, use `\<terminal-copy>\[terminal.quit]` to close the
exited terminal or `\<terminal-copy>\[terminal.restart]` to run its program again.
