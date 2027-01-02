<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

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
-- Use an inline command picker
ned.opt.prompt.command_layouts = { ["command.execute"] = "inline" }
```

To change the default for all pickers, set `ned.opt.prompt.layout` in `init.lua`.

- `"auto"` keeps text and path prompts inline and opens pickers in a floating window.
- `"inline"` shows matches beside the input.
- `"list"` shows matches below the input.
- `"float"` shows a panel near the top of the frame.

Use `\<picker>\[prompt.layout_toggle]` to switch between the panel and a list.
Entries in `prompt.command_layouts` take priority. Live and agent switchers and the picker
for send targets stay in a floating panel unless you give them individual entries.
Shell and compile prompts default to `"echo"`, which follows `prompt.layout` but
uses a list under `"float"`. To float the project compile prompt too, add
`["compile.project"] = "float"` to `prompt.command_layouts`.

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
