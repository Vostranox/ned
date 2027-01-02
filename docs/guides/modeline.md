<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# The mode line

Hover over a mark beside the buffer name to see what it means. The mode line follows
the selected window. Use `\[window.other]` to check a different window.

## Check before saving

- Click the dot beside the name to save the file. A spinner there means the file is loading or saving.
- A lock means read-only. Click it for editing options. A Git snapshot stays locked.
  Use `\<git-old-version>\[git.blob_visit_file]` to visit the working file.
- A warning means the file changed on disk while you were editing. Click to compare the two
  versions before you choose which to keep. See the `files` guide.
- Click the encoding to reopen or save the file in another encoding.
  Click the line ending (such as `LF`) to change it.

Enable `modeline.unsaved_count` to see a count when other files have unsaved edits.
Click the count or use `\[file.save_some]` to choose which to save.

## Switch tasks

- Click the buffer name to go back to the previous buffer. Right-click it to go forward.
- Click a tab to select it, scroll over the tabs to switch or middle-click a tab to close it.
- Set `modeline.spaces` to `"marks"` to see diamonds when you have several spaces.
  Click an open diamond to switch there or the filled one to choose from a list.
  Choose `"names"` to add the current space's name unless it's `main`.
- Hover over an agent dot to see its name and state. Click to visit the session.
  Use `\[live.back]` to return. Choose which dots to show with `modeline.agent_states`.
  The eye means a connected Claude can see your selection.

## Check the project

Click the project name to open its root. Click the branch to list branches.
For a linked Git worktree, hover over the branch to see the path.

Click the error and warning counts for a list of diagnostics. If the language server's bolt
keeps spinning or shows an error, hover for details. Click it for actions.

## Set up the bar

By default, `modeline.show_state` is `"auto"`. It keeps terminal letters and shows `I`
(insert) and `S` (special) only when normal state is available or in use.
Choose `"always"` to show every state's letter or `"never"` to hide the letters
and keep notes such as `✗ 1`.

In special state, letters run commands. These keys take priority over the buffer's
own keys. You'll see this state in Git status, directories, lists and manual pages.

To show tab names, count unsaved files and tint the cursor position, put this in `init.lua`.

```lua
ned.opt.modeline.tabs = "names"
ned.opt.modeline.unsaved_count = true
ned.face.set("modeline-position", { fg = "#8a9a90" })
```

Run `\[settings.reload]` to try it. To adjust the bar independently of text zoom, change
`modeline.text_size`. Search for `modeline` with `\[help.search]` for the other settings and faces.
