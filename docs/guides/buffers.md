<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# Buffers

Use `\[buffer.switch]` to return to an open file. Type part of the name and use
`\<prompt>\[prompt.submit]` to visit it. If two files have the same name, check the directory beside it.

A buffer holds a file, a scratch document or the contents of a tool such as Help.
Use `\[buffer.describe]` to see its role, kind and visibility.

## Find a hidden buffer

The switcher usually lists files and hides scratch and tool buffers.
To include a group's hidden buffers, enter its narrowing key followed by a space.
If the key itself is a space, use it alone.

Your narrowing keys are \{buffers.narrow_keys}.

- Try the *Other* group to find Help, Messages, directory listings and search results.
- For terminals and agents, use `\[terminal.switch]`.
- Use `\[prefix.universal]` before `\[buffer.switch]` to include recent files, bookmarks and projects.
- With `space.buffers` set to `"own"`, check which space you are in.
  See the `spaces` guide to share a buffer between spaces.

To list terminals and agents alongside files, put this in `init.lua`.

```lua
ned.opt.buffers.visibility = { tool = "hidden", scratch = "hidden", terminal = "listed", agent = "listed" }
```

Use `\[buffer.set_visibility]` to change just one buffer.
For different groups and shortcuts, look up `buffers.groups` and `buffers.narrow_keys`
with `\[help.search]`.

## Save or close several buffers

Open `\[buffer.list]`. To list only matches from the switcher, use
`\<prompt>\[act.at_point]` and then `\<actions>\[prompt.export]` there.

1. In the list, use `\<buffer-list>\[list.preview]` to preview a buffer in another window.
2. Use `\<buffer-list>\[buffer_list.mark_save]` to mark a buffer for saving
   or `\<buffer-list>\[buffer_list.mark_kill]` to mark it for closing.
3. Use `\<buffer-list>\[buffer_list.unmark]` to clear one,
   then `\<buffer-list>\[buffer_list.execute]` to carry out the marked actions.

For a single buffer, use `\[buffer.kill]`.
To close buffers outside the windows, use `\[buffer.kill_others]`.
Check `buffers.kill_others_keep` for what it keeps.

To keep a particular buffer across cleanups, use `\[buffer.set_property]` to turn on `keep`.
To close a related set such as build logs, use `\[buffer.kill_matching]`,
choose the group and enter a pattern for the names.

## Give a buffer a name

Use `\[buffer.rename]` in the buffer or on its row in the switcher. Clear the name to
restore the automatic one. Renaming a buffer leaves its role and kind alone.

To hide the bottom popup and return to it later, use `\[popup.toggle]`.
