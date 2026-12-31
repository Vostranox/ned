<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# Help

`\[help.search]` searches commands, options, keys, faces, modes, Lua functions, guides, examples and keymaps.
Type a few words, a name or a key. For example, search for `inactive regions` to find
`editing.inactive_regions`.

- Click a chip to narrow the results, or cycle through them with
  `\<picker:help-search>\[picker.chip_next]`. Choose *Guides* to browse by topic.
- Use `\<prompt>\[prompt.submit]` to open a result. A command's page lists its keys.
  An option's page shows its value and where it came from.
- On an option's page, click `init.lua` or `settings.toml` for the form to put in that file.
  Click a guide excerpt to read the whole section.
- Go back with `\<help-page>\[help.back]` and forward with `\[help.forward]`.
  Close the page with `\<help-page>\[window.quit]`. The `index` page lists the guides.

With `ned-adv360`, Help opens in normal state (`N`). Move and select text as in a file.
Use `\<normal>\[clipboard.copy]` to copy the selection.
Use `\<help-page-in-normal>\[help.next_link]` and `\[help.previous_link]` to move between links
and `\<help-page>\[button.press]` to follow one.

## Follow an example

Search for `project.root_markers`. The option's page has an example to copy.
Use `\[edit.yank]` in `init.lua` to insert the code. The `projects` guide shows how to change
the list for a nested project.

To browse the results beside your file, open the actions with `\<prompt>\[act.at_point]`
and use `\<actions>\[prompt.export]`. In the list, use `\<results>\[list.next]`
and `\<results>\[list.previous]` to preview each page.

## Find a key

Use `\[help.describe_bindings]` to see which keys work in this window.
For one key, use `\[help.describe_key]` and press it.
If you know the command, `\[help.where_is]` finds its keys.

To open the search on options, put this in `init.lua`.

```lua
-- Search the options
ned.keymap.set("global", "<f2>", { cmd = "help.search", args = { "options" } })
```

## Trace a binding

In the window where the key behaved unexpectedly, use `\[help.describe_key]` and
repeat the whole sequence. Check the map and source file.
Use `\[help.describe_keymap]` to see the other bindings in that map.

For example, a key that moves through a directory listing can do something different
in a text file. To change only the directory binding, see the `keys` guide.

## Check a problem

- Use `\[help.describe_mode]` to check which modes are active.
  To see the keys for the current mode, open `\[help.search]` with an empty query
  and look under *Keys of this mode*.
- In Lua or TOML, use `\[help.at_point]` on a name to see its help.
- If a key surprised you, `\[help.lossage]` shows recent keys and the commands they ran.
- Check `\[messages.show]` for errors. Run `\[startup.report]` for load times and errors from startup.
