<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# 4. Side windows

Select this block in a Lua buffer and run `\[lua.eval_region]`. It opens a
30-column outline on the left and keeps the focus in your file.

```lua
local buf = ned.list.create { name = "Outline", kind = "outline", text = "Introduction\n" }
local view = ned.display_buffer(buf, "side", {
  side = "left",  -- "left", "right", "top" or "bottom"
  width = 30,
  slot = 0,
  select = false,
  no_other_window = true,
})
```

- Drag the divider to change the width. Show the same buffer on the same side to reuse the window.
- Use `ned.window.side("left")` to find the panel. Check for `nil` before calling `view:close()`.
- With `no_other_window` set, `\[window.other]` skips the panel.
  Use `\[window.side_toggle]` to hide or restore the tab's side windows.

## Choose a side by buffer kind

To open outlines on the right, register a rule before displaying the buffer.
The first matching rule takes precedence over the placement passed to `ned.display_buffer`.

```lua
ned.popup.match { kind = "outline", action = "side", side = "right", width = 40 }
local outline = ned.buffer.create { name = "*outline*", kind = "outline" }
ned.display_buffer(outline)
```

## Draw a file tree

Save this module as `lua/bigtree.lua` in your configuration directory.
It draws 100 directories but only lists files under the open ones.

```lua
-- bench: a keyed section tree of 10 000 entries
local M = {}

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

Run this block with `\[lua.eval_region]` to expand the first directory and mark
file 8. Pass `0` to clear the mark.

```lua
local tree = ned.list.create { name = "Files" }
require("bigtree").render(tree, { [1] = true }, 8)
ned.display_buffer(tree, "side", { side = "left", width = 30 })
```

For real files, call `ned.fs.list` in a task and save the rows for the builder.
Update the table and render again when a directory opens or closes.
See [Async work and performance](05-async-and-performance.md) for cancellation and timing.
