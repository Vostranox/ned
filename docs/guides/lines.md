<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# Lines, rows and the text's size

Use `\[view.toggle_truncate_lines]` to fit each line on one row. Run it again to wrap long lines.
Use `\[view.scroll_right]` and `\[view.scroll_left]` to see text beyond the edge.

## Move through wrapped lines

A line ends at a newline or the end of the buffer. A row is the part you see on one screen line.
A long paragraph can fill many rows.

- Use `\[move.visual_line_start]` and `\[move.visual_line_end]` to move to the ends of a row.
- Use `\[view.visual_line_mode]` to wrap at words. It also makes keys bound to
  `move.line_start` and `move.line_end` move by row. Running either command by name
  still moves to the start or end of the whole line.
- With truncation off, `\[view.toggle_word_wrap]` also makes movement and killing text follow
  wrapped rows. Turn word wrapping off to work with whole lines again.

The marks at the edges are thin shapes scaled to the fringe. Arrows show where a line wraps.
Chevrons point towards text outside the window. Wrapping at words hides the wrap arrows.

## Read code

- Set `ui.line_numbers` to `"absolute"` to see file positions beside every line.
  Use `"relative"` to count how far to move.
- Enable `ui.indent_guides` to trace nested blocks. The brighter guide marks the block around the cursor.
- To move by parts of an identifier such as `HTTPServer`, set `editing.subwords` to `"motion"`.
  Use `"visual"` to show the boundary without changing movement.

## Zoom

Use `\[ui.text_scale_up]` and `\[ui.text_scale_down]` to resize the text in all windows.
Use `\[ui.text_scale_reset]` to return to normal. To change the starting size, see the `display` guide.

## Break a line in code

Enable `editing.auto_pairs` to insert a closing brace as you type the opening one.
With this setting on, use `\[edit.electric_newline]` between the braces to open an indented line.

In a block comment, the same command continues the comment prefix.
Use `\[edit.newline_no_comment]` to skip it once.
Set `editing.comment_continue` to `"all"` to continue line comments too.

## Insert a snippet

Put this in `init.lua` and run `\[settings.reload]`.

```lua
ned.snippet.define{ mode = "cpp", key = "sc", body = "static_cast<$1>($2)" }
```

1. In a C++ file, type `sc` and use `\<snippet-trigger>\[snippet.expand]`.
2. Type the target type. Use `\<snippet-fields>\[snippet.next_field]` to move to the expression.
   Use `\<snippet-fields>\[snippet.previous_field]` to go back.
3. Use `\<snippet-fields>\[snippet.exit]` to leave the fields.

Omit `mode` to use a snippet everywhere. For VS Code snippets, put the JSON file under
`snippets/` in your configuration directory. Name it after the mode or use `all.json`.

Use `\[help.search]` to find snippet settings, automatic pairs and commands such as
`edit.count_words`.
