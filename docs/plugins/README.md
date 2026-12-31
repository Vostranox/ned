<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# Writing ned plugins

Start with a module in your configuration directory. Put the code in `lua/hello/init.lua`
and call `require("hello").setup()` from `init.lua`. Use `\[settings.reload]` after each change.
Keep the `ned.` namespace for built-in modules.

In these chapters, `\[command.execute]` means the key for that command in your layout.
Use `\[help.where_is]` to look up a binding by command name.

1. [A first plugin](01-first-plugin.md) defines a command with a key and an option.
2. [Faces and decorations](02-faces-and-decorations.md) colours names in directory listings.
3. [Lists and sections](03-lists-and-sections.md) opens files from a results list.
4. [Side windows](04-side-windows.md) builds an outline and a file tree.
5. [Async work and performance](05-async-and-performance.md) runs a search and measures delays.
6. [Packaging and tests](06-packaging-and-tests.md) loads and tests a local package.
7. [Modes](07-modes.md) adds a mode and reading keys for log files.

Use `\[help.search]` to find Lua functions and `\[help.setup_lua_ls]` to set up completion.
In ned's source tree, see `runtime/lua/meta/` for signatures and `examples/plugins/hello/`
for a working package.

Check `ned.api_version` for the API version and `ned.has("side-windows")` for a feature.
The [API changelog](changelog.md) lists feature names.
