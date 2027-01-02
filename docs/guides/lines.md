<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# Lines, rows and the text's size

Use `\[view.toggle_truncate_lines]` to cut off long lines at the window edge.
Scroll the text left with `\[view.scroll_left]` to see more, then right with
`\[view.scroll_right]` to return. Toggle truncation again to wrap lines.

## Move through wrapped lines

One line of text can wrap across several screen rows. Use
`\[move.visual_line_start]` and `\[move.visual_line_end]` to reach either end of a row.

Use `\[view.visual_line_mode]` to turn off truncation and wrap at words.
With word wrapping active, the keys for `move.line_start`, `move.line_end`
and `edit.kill_line` act on the current row. Run the commands by name to
work with the whole line. If truncation is already off, `\[view.toggle_word_wrap]`
switches between wrapping at words and wrapping at the window edge.

Arrows mark wrapped lines unless you wrap at words. Chevrons point towards
text outside the window.

## Read code

- Set `ui.line_numbers` to `"absolute"` to see line numbers.
  Use `"relative"` to count lines from the cursor.
- Enable `ui.indent_guides` to trace nested blocks. The brighter guide marks the block around the cursor.
- To move by parts of an identifier such as `HTTPServer`, set `editing.subwords` to `"motion"`.
  Use `"visual"` to show the boundary or `"on"` to do both.
  The `"whitespace"` word style ignores these boundaries when moving.

## Zoom

Use `\[ui.text_scale_up]` and `\[ui.text_scale_down]` to resize the text in all windows.
Use `\[ui.text_scale_reset]` to return to normal. To change the starting size, see the `display` guide.

## Break a line in code

Enable `editing.auto_pairs` to insert a closing brace as you type the opening one.
With this setting on, use `\[edit.electric_newline]` between the braces to open an indented line.

In a block comment, the same command repeats the comment prefix.
Use `\[edit.newline_no_comment]` to skip it once.
Set `editing.comment_continue` to `"all"` to continue line comments that
start a line, or `"off"` to stop repeating prefixes.

## Indent at several cursors

Use `\[edit.indent_for_tab]` to reindent the selected lines at each cursor.
Cursors without a selection follow the mode's Tab behavior. In Python, repeating
the command cycles indentation levels once per line, even with two cursors on it.
In a Makefile, each such cursor advances to the next tab stop.

To use Tab and Shift-Tab to shift selected lines by one level, put this in `init.lua`.
Each line shifts once. At cursors without a selection, Tab inserts whitespace to the
next tab stop and Shift-Tab outdents the current line.

```lua
-- Indent and outdent a selection
ned.keys.set("global", "TAB", ned.cmd.edit.indent_selection)
ned.keys.set("global", "<backtab>", ned.cmd.edit.outdent_lines)
```

## Insert a snippet

Put this in `init.lua` and run `\[settings.reload]`.

```lua
-- Define a C++ static_cast snippet
ned.snippet.define{ mode = "cpp", key = "sc", body = "static_cast<$1>($2)" }
```

1. In a C++ file, type `sc` and use `\<snippet-trigger>\[snippet.expand]`.
2. Type the target type. Use `\<snippet-fields>\[snippet.next_field]` to move to the expression.
   Use `\<snippet-fields>\[snippet.previous_field]` to go back.
3. Use `\<snippet-fields>\[snippet.exit]` to finish all snippets and keep your cursors.

Omit `mode` to use a snippet in every mode. For VS Code snippets, put the JSON file under
`snippets/` in your configuration directory. Name it after the mode or use `all.json`.

## Use snippets at several cursors

- To expand different keys at once, use `\<snippet-trigger>\[snippet.expand]`.
  If only secondary cursors follow snippet keys, run `snippet.expand` by name
  with `\[command.execute]`. The primary cursor wins if keys overlap.
- Choosing a snippet from the completion popup expands it at each matching prefix.
- `\<snippet-fields>\[snippet.next_field]` advances the remaining snippets
  even after the primary cursor reaches its final stop.

To use the same snippet at every cursor, run `snippet.insert` with `\[command.execute]`.
It replaces each active selection. Use `$TM_SELECTED_TEXT` in the body to
include each selection's own text. A rectangle gets one expansion per row.
