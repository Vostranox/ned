<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# Searching

Use `\[search.forward]` and start typing. Selected text becomes the query.
Step through matches with
`\<search>\[isearch.repeat_forward]` and `\[isearch.repeat_backward]`.
Use `\<search>\[isearch.exit]` to stay at the match.

- To go back to the start, use `\<search>\[isearch.abort]`.
  If the query stopped matching, the first abort removes the part that failed.
- Use `\[search.in_region]` to search inside the primary selection. If it's
  empty, ned uses the first nonempty selection in the buffer.
- To search for copied text, use `\<search>\[isearch.yank]` during a search.
  Use `\<search>\[isearch.yank_pop]` to try an older copy.

## Jump to a visible line

Use `\[jump.line]` and type a line's label to jump to its indentation.
If you already know the line number, start with a digit instead.

During a search, use `\<search>\[isearch.jump_label]` to label the matches on screen.
Type a label to end the search at that match.

## Review matches

Use `\<search>\[isearch.expand]` to list the matching lines. Move between them
with `\<prompt:search-matches>\[isearch.next_line]` and `\[isearch.previous_line]`.
Run `\<search>\[isearch.expand]` again to collapse the list.

To edit every match together, use `\<search>\[isearch.cursors_all]`.
Use `\[keyboard.quit_dwim]` to clear a selection, then again to leave multiple cursors.

Use `\<search>\[isearch.query_replace]` to review replacements from the
current match. Searches within a selection stop at its end. For other
searches, enable `search.replace_whole_buffer` to start at the top instead.
This also makes direct replacements ignore selections. Otherwise they
follow the selection rule for `search.in_region`.

Use `\[replace.regexp]` to replace all matches in one change. To review them
first, use `\[replace.query_regexp]`. At any match, use
`\<question:replace>\[question.all]` to replace the rest. If a Lua expression
fails, ned keeps the edits you already approved and skips the batch in that buffer.

To keep the matches in a buffer, use `\<search>\[isearch.export]`.

In those results or the ones from `\[search.lines]`, use `\<list>\[list.edit_toggle]`
to edit matching lines. Typing updates the source buffer. Use
`\<list-edit>\[list.edit_commit]` to finish or `\[list.edit_abort]` to undo the edits.
If the source changed and ned refuses a line, the results stay open. Copy any
text you want to keep before discarding it.

## Search a project

- In `\[grep.project]`, try `needle -t rust` to search Rust files for `needle`.
- In `\[file.find_project]`, try `test -e rs` to find Rust files whose names match `test`.

Put flags after the query. Local searches are built in. Remote searches
and some flags need `rg` or `fd` on the machine where the files live.

1. Use `\<picker:file-search>\[prompt.refine]` to keep the query and start a filter.
   This also runs a one-character text search. Otherwise, text searches start at two characters.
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

To edit matching lines, use `\<list>\[list.edit_toggle]` and commit with
`\<list-edit>\[list.edit_commit]`. **By default this also saves other edits
in the affected buffers.**
Turn off `grep.auto_save` to review the buffers before saving.

If a file changed on disk or a link now points elsewhere, ned refuses those
edits and still applies the others. Check `\[messages.show]` for the reasons
and refresh the search before retrying.

Use `\<results>\[list.refresh]` to repeat the search with the filter.
To look outside the project, use `\[file.locate]` to search the system index.
See the `symbols` guide to search by definition.
