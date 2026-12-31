<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# Themes

Use `\[theme.select]` and move through the list to preview themes.
Use `\<prompt>\[prompt.submit]` to choose one or `\[prompt.abort]` to keep the previous colours.
Run `\[settings.save]` to keep your choice after restarting.

## Make your own theme

Create `themes/dusk.toml` in your configuration directory. Start with a theme you like
and change a few colours. Here the background becomes a deeper blue.

```toml
# themes/dusk.toml: Catppuccin Mocha on a deeper blue
[theme]
name = "dusk"
kind = "dark"
inherits = "catppuccin-mocha"

[palette]
"bg" = "#202840"
"accent" = "#e0af68"
```

1. Run `\[theme.check]` on the file. Check `\[messages.show]` for line numbers if a name or colour is wrong.
2. Choose `dusk` with `\[theme.select]`. Edit the file and save it in ned to see the changes.
3. To select it from `init.lua`, set `ned.opt.ui.theme` to `"dusk"`.

## Choose what to change

Put the cursor on the text and use `\[help.describe_position]` to find its face.
Look up the face with `\[help.describe_face]`. For the mode line, see the `modeline` guide.

- For a colour used in several places, change the palette. Try `fg` for text, `fg-dim` for hints
  or `bg-alt` for popups and the mode line.
- For added lines in a diff, change `diff-added-bg`. Use `diff-removed-bg` for removed lines.
- To colour a particular syntax capture, add a `[syntax]` section.
  For example, `"keyword.control" = { fg = "magenta" }` uses the palette's magenta for control keywords.
- For one face, add an entry under `[faces]`. Use `ned.face.set` in `init.lua` to apply
  a change across themes.

## Bring over colours from another editor

For a palette of your own, start with `inherits = "neutral"`.
Copy the background, foreground and accent colours into `[palette]` first.
Use `#rrggbb` for a solid colour.

Open a source file and compare comments, strings and keywords.
Adjust the matching palette entries, then use `\[help.describe_position]` to check any text
that still differs.

## Make highlighted text readable

Check a selection, a search match and a diff. If comments disappear against highlights,
raise `ui.minimum_contrast`. Use `\[help.search]` to find its range and default.

A face can supply a second text colour with `distant_fg` for backgrounds too close to its
usual colour. Run `\[theme.check]` again after changing the palette and review its contrast warnings.
