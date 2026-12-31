<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# Searching

Use `\[search.forward]` and start typing. Step through matches with
`\<search>\[isearch.repeat_forward]` and `\[isearch.repeat_backward]`.
Use `\<search>\[isearch.exit]` to stay at the match.

- To go back to the start, use `\<search>\[isearch.abort]`.
  If the query stopped matching, the first abort removes the part that failed.
- To search a selection, select the text and run `\[search.in_region]`.
- To search for copied text, use `\<search>\[isearch.yank]` during a search.
  Use `\<search>\[isearch.yank_pop]` to try an older copy.

## Jump to a visible line

Use `\[jump.line]` and type a line's label to jump to its indentation.
If you already know the line number, start with a digit instead.

During a search, use `\<search>\[isearch.jump_label]` to label the matches on screen.
Type a label to end the search at that match.

## Review matches

Use `\<search>\[isearch.expand]` to pick a matching line in a floating card.
Move through the list with `\<prompt:search-matches>\[isearch.next_line]` and `\[isearch.previous_line]`.

To edit every match together, use `\<search>\[isearch.cursors_all]`.
Use `\[keyboard.quit_dwim]` to clear a selection, then again to leave multiple cursors.

To review replacements, use `\<search>\[isearch.query_replace]`.
To keep the matches in a buffer, use `\<search>\[isearch.export]`.

## Search a project

Use `\[grep.project]` to search text or `\[file.find_project]` for file names.
You can pass flags to the search tool after the query. For example, try `needle -tlisp`
in a project with Lisp files.

1. Use `\<picker:file-search>\[prompt.refine]` to hold the query in a chip.
   This also starts a one-character text search. Otherwise, text searches start at two characters.
2. Type a filter to narrow the results. Try `^src/` to keep paths under the project's
   `src` folder or `!^src/` to leave them out. Check `regex.syntax` for the pattern rules.
3. Use `\<prompt>\[prompt.submit]` to open a result.
   Use `\<picker:file-search>\[prompt.history_previous]` on your next search to recall the query and filter.

Project searches open in a floating card. Grep groups matching lines by file.
To preview the selection beside the list, put this in `init.lua`.

```lua
ned.opt.picker.preview = "right"
```

For matching lines below the prompt, set `prompt.layout` to `"list"`.
The `"inline"` layout shows matching files beside the input. See the `display` guide
to change just one picker.

## Keep results open

In a project search, use `\<prompt>\[act.at_point]` and choose `\<actions>\[prompt.export]`.
In the results buffer, use `\[command.execute]` and enter `list.next_file` to move to the next file.
Use `\<results>\[list.visit_other]` to visit a match in another window.

Use `\<results>\[list.refresh]` to repeat the search with the filter.
To look outside the project, use `\[file.locate]` to search the system index.
See the `symbols` guide to search by definition.
