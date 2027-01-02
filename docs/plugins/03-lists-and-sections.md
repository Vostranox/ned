<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# 3. Lists and sections

To jump from a list to a file, give each row a target. Create a Lua file beside
`a.rs` and `b.rs` in a test directory. Give those files at least three and nine
lines respectively. Select the following block and run `\[lua.eval_region]`.

```lua
ned.list.define("todo-list", {
  visit = function(buf, item, how)
    ned.list.visit_target(buf, item.id, how)
    ned.message("visited %s", item.data)
  end,
})

local buf = ned.list.create {
  name = "*todo*", mode = "todo-list",
  text = "a.rs:3: TODO x\nb.rs:9: TODO y\n",
}
ned.list.items(buf):set {
  { line = 1, target = { file = "a.rs", line = 3 }, data = "a.rs:3" },
  { line = 2, target = { file = "b.rs", line = 9 }, data = "b.rs:9" },
}
ned.list.show(buf, "other")  -- "here", "other" or "popup"
```

Use `\<list>\[list.next]` and `\[list.previous]` to move between items.
Use `\<list>\[list.visit_other]` to open a match in another window.
Check the echo area for the file and line.

- The outer `line` is the row in the list. The target's `line` is the destination
  in the file. Both start at one. Use `from` and `to` for a byte range in the list.
- `target` tells `ned.list.visit_target` where to go. Put extra information for callbacks
  in `data`.
- For a custom click action, add a `click(buf, item, event)` callback to the mode.
  Return `true` to handle the click or `false` to keep the default action.

## Group results under headings

Run this second block on its own. Each group uses the file name as a stable
identifier so ned can remember which groups you folded.

```lua
local buf = ned.list.create { name = "*grouped*" }
local groups = {
  { name = "a.rs", entries = { "TODO x", "TODO z" } },
  { name = "b.rs", entries = { "TODO y" } },
}
ned.section.render(buf, function(w)
  for _, group in ipairs(groups) do
    w:section("group", group.name, function(w)
      w:heading(group.name .. ":", "bold")
      for _, text in ipairs(group.entries) do
        w:item("  " .. text, { kind = "entry" })
      end
    end, { keymap = "foldable-sections" })
  end
end)
ned.list.show(buf, "other")
```

On a heading, use `\<foldable-sections>\[fold.toggle]` to fold the group.
Use `\<list>\[list.refresh]` to run the builder again. Check that the group stays folded.

For a large tree, draw the children of open groups only.
See [Side windows](04-side-windows.md) for an example.
