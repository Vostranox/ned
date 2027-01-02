<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# Help

Press `\[help.search]` and type a name, a key or a few words. Try `inactive regions`
to find the `editing.inactive_regions` option.

- Click a category or press `\<picker:help-search>\[picker.chip_next]` to narrow the results.
  Choose *Guides* to browse by topic.
- Press `\<prompt>\[prompt.submit]` to open the selected page. A command's page lists its keys.
  An option's page shows its value and where it was set.
- Go back with `\<help-page>\[help.back]` or forward with `\[help.forward]`.
  Close Help with `\<help-page>\[window.quit]`. The `index` page lists every guide.

With `ned-adv360`, Help opens in normal state (`N`). Move and select text as in a file.
Use `\<normal>\[clipboard.copy]` to copy the selection.
Use `\<help-page-in-normal>\[help.next_link]` and `\[help.previous_link]` to move between links
and `\<help-page>\[button.press]` to follow one.

## Copy a setting

Search for `project.root_markers` and open the option. Choose `init.lua` or `settings.toml`
to see the example for that file. Click *Copy*, then use `\[edit.yank]` in the chosen file.
Follow the guide excerpt to read about nested projects in the `projects` guide.

## Keep the results open

To browse the results beside your file, open the actions with `\<prompt>\[act.at_point]`
and use `\<actions>\[prompt.export]`. In the list, use `\<results>\[list.next]`
and `\<results>\[list.previous]` to preview each page.

## Find or trace a shortcut

- To see all the keys that work in this window, use `\[help.describe_bindings]`.
- If you know the command, use `\[help.where_is]` to find its shortcuts.
- If a key did something unexpected, use `\[help.describe_key]` in that same window
  and repeat the whole sequence. Check the keymap and source file.
  Use `\[help.describe_keymap]` to see the other bindings in that map.
- To review recent keys and the commands they ran, use `\[help.lossage]`.

A key can do different things in a directory listing and a text file.
The `keys` guide shows how to change a binding in just one keymap.

To open the search on options, put this in `init.lua`.

```lua
-- Search the options
ned.keymap.set("global", "<f2>", { cmd = "help.search", args = { "options" } })
```

## Check a problem

- Use `\[help.describe_mode]` to check which modes are active.
  To see the keys for the current mode, open `\[help.search]` with an empty query
  and look under *Keys of this mode*.
- In Lua or TOML, use `\[help.at_point]` on a name to see its help.
- Check `\[messages.show]` for errors. Run `\[startup.report]` for load times and errors from startup.
