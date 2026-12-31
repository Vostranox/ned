<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# 1. A first plugin

To greet the current buffer by name, create `lua/hello/init.lua` in your configuration directory.
Keep the module's commands, options, faces and new keymaps under its own name.
It can also bind keys in ned's own places, such as `global`.

```lua
-- ~/.config/ned/lua/hello/init.lua
local M = {}

function M.setup(opts)
  opts = opts or {}

  ned.option.define {
    name = "hello.greeting",
    type = ned.t.string,
    default = opts.greeting or "Hello",
    doc = "What `hello.greet` says before the buffer's name.",
    scopes = { "global", "mode", "buffer" },
  }

  ned.face.define("hello.name", { fg = "#7fbbb3", weight = "bold" })

  ned.command.define("hello.greet", {
    doc = "Greet the current buffer in the echo area.",
    run = function(cx)
      ned.message("%s, %s!", ned.opt.hello.greeting, cx.buffer.name)
    end,
  })

  ned.keymap.set("global", "C-S-h", "hello.greet")
end

return M
```

## Run the command

Call the module from `init.lua`.

```lua
require("hello").setup { greeting = "Hi" }
```

Save both files and run `\[settings.reload]`. Open `notes.md` and choose `hello.greet`
with `\[command.execute]`. Look for `Hi, notes.md!` in the echo area.
Use `\[help.where_is]` to check the binding.

If loading fails, use `\[messages.show]` to find the file and line.
After editing the module, reload and try the command again.

## Change the greeting by mode

Add these lines after the setup call in `init.lua` and reload.

```lua
ned.opt.hello.greeting = "Good morning"               -- everywhere
ned.option.set("hello.greeting", "Moin", { mode = "markdown" })   -- in Markdown buffers
```

Run the command in a Markdown file, then a Rust file.
The mode's value wins over the global one. A buffer value wins over both.

## Try the face

Open a buffer that starts with `Hello`. Run `\[lua.eval_expression]` and enter this
to style the first five bytes.

```lua
ned.decor.namespace("hello"):set(ned.buffer.current(), { { from = 0, to = 5, face = "hello.name" } })
```

Next, [colour directory names](02-faces-and-decorations.md) as you scroll.
