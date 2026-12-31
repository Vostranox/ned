<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# 2. Faces and decorations

To make directories stand out in a listing, define a face and apply it to each visible
directory name. A face sets the style. A decoration says where it appears.

Save this module in `lua/diredcolors/init.lua` under your configuration directory.

```lua
-- ~/.config/ned/lua/diredcolors/init.lua
local M = {}

function M.setup()
  ned.face.define("diredcolors.dir", { fg = "#7daea3", weight = "bold" })
  local ns = ned.decor.namespace("diredcolors")
  ned.decor.provider {
    namespace = ns,
    on_visible = function(view, first, last, version)
      local buf = view.buffer
      if buf.mode ~= "dir" then return end
      local list = {}
      for _, entry in ipairs(ned.dir.entries(buf, first, last)) do
        local name = entry.cols.name
        if entry.kind == "dir" and name then
          local from, to = entry.start + name[1], entry.start + name[2]
          list[#list + 1] = { from = from, to = to, face = "diredcolors.dir" }
        end
      end
      ns:set(buf, list, { lines = { first, last }, version = version })
    end,
  }
end

return M
```

Load it from `init.lua`.

```lua
-- in ~/.config/ned/init.lua
require("diredcolors").setup()
```

Run `\[settings.reload]` and open a directory with `\[dir.open]`.
Scroll down and back up. Check that directory names keep the colour and regular files
keep their usual appearance.

## Choose the range

- `ned.dir.entries` reads rows from the listing. The first line is 1.
  Use `ned.dir.entry_at` for a single entry.
- The name's column offsets are relative to the entry. Add `entry.start` to get byte
  positions in the buffer. Ranges start at zero and exclude the end.
- Check for a column before using it. Try colouring another column, then toggle details
  with `\<dir>\[dir.details_toggle]`.

## Update only the rows in view

Give your plugin a namespace so it can replace its decorations without clearing another
plugin's work. Pass the visible lines and the version supplied to `on_visible` back to `ns:set`.
An empty list clears old marks in that range.

Use data you already have in the callback. If you need to read files, do that
[in a task](05-async-and-performance.md) and save the results for the next draw.

To build a listing of your own, see [Lists and sections](03-lists-and-sections.md).
