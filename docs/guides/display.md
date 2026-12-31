<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# Fonts and display

Use `\[font.select]` to choose an installed font. The current family comes first, followed by
fixed-width fonts. Adjust the size in points with `\[settings.menu]`.
Use `\[settings.save]` to keep your choice.

## Choose a font for prose

Set `font.prose_family` to use a different font for prose, including Markdown previews.
For example, add these lines to `init.lua` and run `\[settings.reload]`.

```lua
ned.opt.font.family = "monospace"
ned.opt.font.size = 12
ned.opt.font.prose_family = "Noto Sans"
```

- To enlarge the text temporarily, see the `lines` guide.
- If letters look wrong in one language, check `font.fallback_lang`.
  For example, `"ja"` prefers Japanese forms when choosing a fallback font.
- On an LCD, try subpixel smoothing with `font.antialiasing`.
  If you see coloured edges, check `font.subpixel_order` or switch back to grayscale.

## Compare small text with and without hinting

Where supported, `font.hinting` fits letters to the pixel grid. To try small text without
hinting, add this to `settings.toml` and restart ned. If the file already has a `[font]`
section, change `hinting` there.

```toml
# settings.toml with font hinting off
[font]
hinting = false
```

## Preview a file before opening it

Use `\[file.recent]` to pick a file from a floating list. Move through the matches and
use `\<picker>\[picker.preview_toggle]` to show or hide a preview.
Use `\<prompt>\[prompt.abort]` to return to your file or `\[prompt.submit]` to open the selection.

To type a path on the bottom line, use `\[file.find]`. To put another command there,
add its name to `prompt.command_layouts` in `init.lua`.

```lua
ned.opt.prompt.command_layouts = { ["command.execute"] = "inline" }
```

To move all the new floating pickers to the bottom line, use `ned.opt.prompt.layout = "inline"`.
Use `"list"` for rows below the input. Your command entries take precedence.
The Live and agent switchers and send targets keep their floats unless you name them too.

See `examples/settings/floating-pickers.lua` to change the size, row count and previews.

## Make result text larger

In a floating picker, `completion-path` controls the directory beside a file name.
A height of `1.0` gives it the size of the main text.

```lua
ned.face.set("completion-path", { height = 1.0 })
```

Change `completion-doc` to adjust command descriptions separately. See the `themes` guide
to change colours.

## Adjust a window

To see through the background of one frame, open it from a shell with
`ned -c --set frame.opacity=85`.

For a setup that also requests a glass effect, see `examples/settings/transparency.lua`.
See the `server` guide for giving a frame its own settings.

## Find an item in a menu

Use `\<menu>\[menu.isearch_forward]` and type part of the label.
Use `\<search>\[isearch.exit]` to choose the match immediately.
For help on an item, use `\<menu>\[menu.help]` followed by its key.
