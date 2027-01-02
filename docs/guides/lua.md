<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# Lua

Use `\[settings.open_init]` to open `init.lua`. The first time, ned creates a file with
examples. Save your changes and run `\[settings.reload]`. If a line fails, check
`\[messages.show]`. For a commented example, see `examples/settings/init.lua`.

## Change a setting

Look up an option with `\[help.describe_option]`. Click `init.lua` for an assignment
to copy. In `init.lua` and `settings.toml`, use `\[complete.at_point]` to complete
option names and see choices such as `"relative"`, `"absolute"` and `"off"` for
`ui.line_numbers`.

To keep long lines on one row except in Markdown, add these lines to `init.lua`.

```lua
ned.opt.ui.truncate_lines = true
ned.option.set("ui.truncate_lines", false, { mode = "markdown" })
```

## Choose where to save a value

At startup, ned reads `settings.toml`, then `init.lua`, then `local.lua`.
Keep machine-specific choices in `local.lua`. For settings shared by a project,
see the `projects` guide.

Use `\[settings.save]` to save changes from `\[settings.menu]`. Open the resulting
`settings.toml` with `\[settings.open_file]`. You can also copy an assignment
from the option's help. To show absolute line numbers, add this section to the file.

```toml
# settings.toml
[ui]
line_numbers = "absolute"
```

If `[ui]` already exists, add just the `line_numbers` line there. Restart ned
after editing `settings.toml`. Reloading Lua skips that file. If your choice
doesn't take effect, check the option's help for a later assignment in Lua.

## Add a command

Define the command in `init.lua`. After reloading, run *user.truncate* with `\[command.execute]`.
Its `doc` text appears in help.

```lua
ned.command.define("user.truncate", {
  doc = "Show each line on one row.",
  run = function() ned.opt.ui.truncate_lines = true end,
})
```

To try a command in a separate Lua buffer, run `\[lua.eval_buffer]`.
Evaluating the buffer again replaces its earlier definitions.
The `keys` guide shows how to bind a command.

Use `run` to act once or `each` to act on every selection. An `each` callback
must finish without yielding. See `user.insert_date` in `examples/settings/init.lua`
for a command that inserts the date at every cursor.

For a command that only makes sense in certain buffers, add `modes` to the definition.
For example, `modes = { "markdown" }` limits the command to Markdown.
Use `\[help.describe_command]` after reloading to check where the command works.

Add `systems = { "windows" }` to offer and run a command only on Windows. Its keys still load everywhere.
List one or more values of `ned.os` (`"linux"`, `"macos"`, `"windows"`).

## Get completion while writing Lua

To include your own commands and options, run `ned --gen-meta` in a shell first.
Then run `\[help.setup_lua_ls]` in ned. It writes `.luarc.json` in your configuration
directory for lua-language-server and backs up an existing file if its contents differ.

Search for `ned.command.define` in `\[help.search]` for the Lua API.
See the `extending` guide to load a plugin.
