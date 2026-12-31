<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# 3. Lists and sections

Use a list to jump from search results to files. Try this in a directory with files
`a.rs` and `b.rs`. Run the block with `\[lua.eval_region]`.

```lua
-- A mode `todo-list` deriving from `list`, with what its items do.
ned.list.define("todo-list", {
  visit = function(buf, item, how)
    local t = item.data
    ned.list.visit_target(buf, item.id, how) -- the standard visit of the item's `target`
    ned.message("visited %s:%d", t.file, t.line)
  end,
  up = function(buf) ned.message("nothing above") end,
  skip = { "prompt" }, -- skip prompt items when moving through the list
})

local buf = ned.list.create { name = "*todo*", mode = "todo-list", text = "a.rs:3: TODO x\nb.rs:9: TODO y\n" }
ned.list.items(buf):set {
  { line = 1, kind = "match", target = { file = "a.rs", line = 3 }, data = { file = "a.rs", line = 3 } },
  { line = 2, kind = "match", target = { file = "b.rs", line = 9 }, data = { file = "b.rs", line = 9 } },
}
ned.list.show(buf, "other")                  -- "here", "other" or "popup"
```

Use `\<list>\[list.next]` and `\[list.previous]` to move between items.
Use `\<list>\[list.visit_other]` to open a match in another window.
Check the echo area for the file and line.

- `line` counts from one. Use `from` and `to` for a byte range.
- `target` tells `ned.list.visit_target` where to go. Put extra information for callbacks
  in `data`.
- For a custom click action, add a `click(buf, item, event)` callback to the mode.
  Return `true` to handle the click or `false` to keep the default action.

## Group results under headings

For a list with foldable groups, give each section a stable name such as a file path.
The section's type and name let ned recognize it after a refresh.

```lua
local function render(buf, groups)
  ned.section.render(buf, function(w)
    for _, group in ipairs(groups) do
      w:section("group", group.name, function(w)
        w:heading(group.name .. ":", "bold")
        for _, entry in ipairs(group.entries) do
          w:item("  " .. entry.text, { kind = "entry", data = entry })
        end
      end, { hidden = group.folded, keymap = "foldable-sections" })
    end
  end)
end
```

Call `render` with a list buffer and an array of groups. Give each group a `name`
and an array of `entries`. Each entry needs `text`.

Use `\<foldable-sections>\[fold.toggle]` to fold one group. Change the entries in the table and use
`\<list>\[list.refresh]` to run the builder again. Check that the group stays folded.

For a large tree, draw the children of open groups only.
See [Side windows](04-side-windows.md) for an example.
