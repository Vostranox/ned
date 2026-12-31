<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# The mode line

Hover over a mark beside the buffer name to see what it means. The mode line follows
the selected window. Use `\[window.other]` to check a different window.

## Check before saving

- Click the dot beside the name to save the file. A spinner there means the file is loading or saving.
- A lock means read-only. Click it for editing options. A Git snapshot stays locked.
  Use `\<git-old-version>\[git.blob_visit_file]` to visit the working file.
- A warning means the file changed on disk while you were editing. Click to compare the two
  versions before you choose which to keep. See the `files` guide.

Enable `modeline.unsaved_count` to see how many files need saving when another file has edits.
Click the count or use `\[file.save_some]` to choose which to save.

## Switch tasks

- Click a tab to select it, scroll over the tabs to switch or middle-click a tab to close it.
- Set `modeline.spaces` to `"marks"` to see diamonds when you have several spaces.
  Click an open diamond to switch there or the filled one to choose from a list.
- Hover over an agent dot to see its name and state. Click to visit the session.
  Use `\[live.back]` to return. The eye means a connected Claude can see your selection.

## Check the project

Click the project name to open its root. Click the branch to list branches.
For a linked Git worktree, hover over the branch to see the path.

Click the error and warning counts for a list of diagnostics. If the language server's bolt
keeps spinning or shows an error, hover for details. Click it for actions.

## Set up the bar

By default, `modeline.show_state` is `"auto"`, which keeps terminal letters and shows `I` (insert)
and `S` (special) only if your keys or initial states offer normal state or a buffer is using it.
Choose `"always"` to show every state's letter or `"never"` to keep only notes such as `✗ 1`.

Special state is for buffers that show something to act on or read, such as Git status, folders,
lists, agents and manual pages. Letters run commands, and the state's keys come before the buffer's own keys.

To show tab names, count unsaved files and tint the cursor position, put this in `init.lua`.

```lua
ned.opt.modeline.tabs = "names"
ned.opt.modeline.unsaved_count = true
ned.face.set("modeline-position", { fg = "#8a9a90" })
```

Run `\[settings.reload]` to try it. To adjust the bar independently of text zoom, change
`modeline.text_size`. Search for `modeline` with `\[help.search]` for the other settings and faces.
