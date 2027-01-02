<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# Running the server

Run `ned FILE` in a shell. It opens the file in the running editor or starts one.
Use `ned +10:4 main.cpp` to jump to line 10, column 4. Both counts start at 1.
Use `ned -c FILE` for a new desktop window. In ned, that's a *frame*. You can split
a frame into several editor windows.

## Put the client on your path

- On macOS, move the app to Applications and open it. Run `\[server.link_cli]` to link `ned`
  in a directory on your `PATH`. This also works for a Linux source build.
  Use `\[server.unlink_cli]` to remove the link.
- On Windows, unpack the zip. In PowerShell in that directory, run `.\ned --register --dry-run`
  to preview the changes to Explorer, the Start menu and your Path.
  Run `.\ned --register` to apply them or `.\ned --unregister` to undo them.

Try `ned ping` while the editor is running. If startup fails, check `server.log` in
the state directory. Use `ned -h` for client commands and `ned-editor -h` for startup options.

## Keep a session open

By default, closing the last frame quits ned. Enable `server.persistent` to keep
buffers and terminals running. Use `ned -c` to return to the session.

Use `ned --daemon` to start the server without opening a window. Servers started
with `--daemon`, `--fg-daemon` or `server.autostart` stay running either way.
Standalone editors such as `ned-editor -Q` and `ned-editor --safe` always quit
when you close the last frame.

- Use `\[frame.new]` to open a new frame.
- Use `\[window.pop_out]` to move the current buffer to its own frame.
  Use `\[window.pop_in]` to bring it back.
- With persistence on, `\[editor.exit]` closes the current frame.
  Use `\[server.exit]` to quit the whole editor. Review the prompts about unsaved files
  and running programs.

From a shell, `ned call server.exit` asks in the current window. With no window open,
ned waits for saves and keeps unsaved text as recovery copies before exiting.

If it cannot write a copy, it stays open. A signal can interrupt the call before ned confirms recovery.

## Open a terminal from your window manager

Use `ned -c --terminal` for a shell in the current directory.
Leaving the shell closes its window if the terminal still has it to itself.
The last window follows the usual exit settings.
Add `--name quake` to name its buffer. If `quake` is taken, ned uses `quake<2>`.
To run a particular program there, put its command after `--`.

On Linux, give the frame a class so your window manager can place it.
For example, use this command to open a drop-down terminal.

```sh
ned -c --class com.local.quake --set frame.maximized=false --name quake --terminal
```

In Hyprland, match the class `com[.]local[.]quake` in a floating window rule.
Choose the height and position there. Repeat `--set` for more frame settings.
Check an option's scope with `\[help.describe_option]`.

On macOS and Windows, set `quick_terminal.key` for a shortcut that works outside ned.
Set `quick_terminal.name` to name the next quick terminal you create.
Try `\[quick_terminal.toggle]` inside ned. See `examples/settings/quick-terminal.lua`
for a macOS or Windows setup.

## Recover edits

After logout or a termination signal, look for a recovery notice at startup.
ned writes copies during shutdown. A forced kill, a native crash or power loss can leave no copy.
Copies stay for 30 days from the first start that announces them.
With `-Q`, ned neither writes nor restores recovery copies.

Run `\[file.recover_session]` and choose a session if prompted. Compare each draft
with the open buffer or the file on disk. To keep a draft for later, answer
no to both restoring and deleting it.

An untitled draft comes back as a new untitled document.
Recovery restores the encoding, byte-order mark and line endings along with the text.
Restoring a copy changes the buffer. Use `\[file.save]` to write it to disk.
Until you save, confirm closing the buffer or finish a clean shutdown, ned keeps
the restored copy on disk in case it stops again.

If a signal interrupts Git staging, look for `(not staged)` after the file name.
An edited hex view comes back as a draft of hex rows. Save those rows separately from the binary file.

## Restart the editor

Before restarting, save or close edited untitled documents and hex views.
With `-Q`, save all changes first.
`\[server.restart]` asks before stopping active work and restores the session.
It keeps notes typed in scratch even when `session.save_scratch` is off.
If a file changes on disk during restart, its copy waits for review.

See the `terminals` guide to use ned as a shell's editor or send output to a buffer.
Use `\[help.search]` to find `server.autostart` for starting at login.
