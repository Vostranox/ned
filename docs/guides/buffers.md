<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# Buffers

A buffer holds a file, a scratch document or the contents of a tool such as Help.
To return to an open file, use `\[buffer.switch]`, type part of its name and press
`\<prompt>\[prompt.submit]`. If two files share a name, check their directories.
Use `\[buffer.describe]` to see a buffer's role, kind and visibility.

## Find a hidden buffer

The switcher lists files and hides scratch and tool buffers by default.
To search a group including its hidden buffers, type the group's shortcut
and a space. If the shortcut itself is a space, press it once.

Your narrowing keys are \{buffers.narrow_keys}.

- Try the *Other* group to find Help, Messages, directory listings and search results.
- For terminals and agents, use `\[terminal.switch]`.
- Use `\[prefix.universal]` before `\[buffer.switch]` to include recent files, bookmarks and projects.
- With `space.buffers` set to `"own"`, check which space you are in.
  See the `spaces` guide to share a buffer between spaces.

To list terminals and agents alongside files, put this in `init.lua`.

```lua
-- Choose which buffers appear in lists
ned.opt.buffers.visibility = {
  tool = "hidden", scratch = "hidden",
  terminal = "listed", agent = "listed",
}
```

Use `\[buffer.set_visibility]` to change just one buffer.
For different groups and shortcuts, look up `buffers.groups` and `buffers.narrow_keys`
with `\[help.search]`.

## Save or close several buffers

Open `\[buffer.list]`. To work with a shorter list, narrow the results in
`\[buffer.switch]` and export them with `\<prompt>\[act.at_point]` followed by
`\<actions>\[prompt.export]`.

1. In the list, use `\<buffer-list>\[list.preview]` to preview a buffer in another window.
2. Use `\<buffer-list>\[buffer_list.mark_save]` to mark a buffer for saving
   or `\<buffer-list>\[buffer_list.mark_kill]` to mark it for closing.
3. To clear a mark, use `\<buffer-list>\[buffer_list.unmark]`.
4. Use `\<buffer-list>\[buffer_list.execute]` to carry out the marked actions.

## Hide or close buffers

- Use `\[popup.toggle]` to hide the bottom popup or bring it back.
- Use `\[buffer.kill]` to close a single buffer.
- Use `\[buffer.kill_matching]` to close a group such as build logs.
  Choose the group and enter a pattern for the names.
- Use `\[buffer.kill_others]` to close buffers that no window shows.
  Set `buffers.kill_others_keep` to control the exceptions. To protect one
  buffer from this command, use `\[buffer.set_property]` and turn on `keep`.

## Give a buffer a name

Use `\[buffer.rename]` in the buffer or on its row in the switcher. Clear the name to
restore the automatic one. Renaming a buffer leaves its file, role and kind unchanged.
