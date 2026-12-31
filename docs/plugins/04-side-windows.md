<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# 4. Side windows

To show an outline while you edit a file, open it in a side window.
This example keeps the focus in your file and gives the outline 30 columns.

```lua
local buf = ned.list.create { name = "Outline", kind = "outline", text = "Introduction\n" }
local view = ned.display_buffer(buf, "side", {
  side = "left",          -- "left", "right" or "bottom"
  width = 30,             -- width in columns
  slot = 0,               -- windows of one side stack by slot, the lowest on top
  select = false,         -- whether it takes the focus
  no_other_window = true, -- window.other passes over it
})
```

- Drag the divider to change the width. Show the same buffer on the same side to reuse the window.
- Use `ned.window.side("left")` to find the panel. Check for `nil` before calling `view:close()`.
- With `no_other_window` set, `\[window.other]` skips the panel.
  Use `\[window.side_toggle]` to hide or restore the tab's side windows.

## Choose a side by buffer kind

To open outlines on the right, register a rule before displaying the buffer.
This works when the caller leaves the placement to ned.

```lua
ned.popup.match { kind = "outline", action = "side", side = "right", width = 40 }
local outline = ned.buffer.create { name = "*outline*", kind = "outline" }
ned.display_buffer(outline)
```

## Draw a file tree

Save the following module as `lua/bigtree.lua`. Pass `render` a list buffer, a table of open
directories such as `{ [1] = true }` and the number of a file to mark.
Use zero to clear the mark.

```lua
-- bench: a keyed section tree of 10 000 entries
local M = {}

-- Writes 100 directories of 99 files each, the files of the open ones only (`open[d]` is true for an open
-- directory d); the file numbered `changed` is marked.
function M.render(buf, open, changed)
  ned.section.render(buf, function(w)
    for d = 1, 100 do
      w:section("dir", d, function(w)
        w:heading(("dir_%03d/"):format(d), "bold")
        if open[d] then
          for f = 1, 99 do
            local i = (d - 1) * 100 + f
            local mark = i == changed and " *" or ""
            w:item(("  file_%05d.txt%s"):format(i, mark), { kind = "entry", data = i })
          end
        end
      end)
    end
  end)
end

return M
```

Change the table when the user opens or closes a directory, then render again.
Keep the directory identifiers stable across updates.

For real files, read directories in a task with `ned.fs.list`. Save the rows for the builder.
Cancel any watches when the panel closes. See [Async work and performance](05-async-and-performance.md)
for cancellation and timing.
