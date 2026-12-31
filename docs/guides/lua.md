<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# Lua

Use `\[settings.open_init]` to open `init.lua`. The first time, ned creates a file with
examples. Save your changes and run `\[settings.reload]`. If a line fails, check
`\[messages.show]`. See `examples/settings/init.lua` for an ordinary one.

## Change a setting

Look up an option with `\[help.describe_option]`. Click `init.lua` for an assignment
to copy. For example, this keeps long lines on one row except in Markdown.

```lua
ned.opt.ui.truncate_lines = true
ned.option.set("ui.truncate_lines", false, { mode = "markdown" })
```

- For changes made in `\[settings.menu]`, run `\[settings.save]`. Use `\[settings.open_file]`
  to see the resulting `settings.toml`. New files put `version = 1` above the option tables.
  Use `[format]` for formatter options.
- At startup, ned reads `settings.toml` before `init.lua`. Reloading Lua skips `settings.toml`.
- Put machine-specific choices in `local.lua`. It runs after `init.lua`.
  For settings shared by a project, see the `projects` guide.

## Choose where to save a value

For a simple default, copy the `settings.toml` form from the option's help.
Here is how to show the actual line number on every line.

```toml
# settings.toml
[ui]
line_numbers = "absolute"
```

If the file already has a `[ui]` section, add the setting there. Restart ned.
If an earlier choice returns, check the option's page for a later assignment in Lua.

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

For a command that only makes sense in certain buffers, add `modes` to the definition.
For example, `modes = { "markdown" }` limits the command to Markdown.
Use `\[help.describe_command]` after reloading to check where the command works.

Add `systems = { "windows" }` to offer and run a command only on Windows. Its keys still load everywhere.
List one or more values of `ned.os` (`"linux"`, `"macos"`, `"windows"`).

## Get completion while writing Lua

Run `\[help.setup_lua_ls]` in ned. It writes `.luarc.json` in your configuration
directory for lua-language-server. To include your own commands and options,
run `ned --gen-meta` in a shell first.

Search for `ned.command.define` in `\[help.search]` for the Lua API.
See the `extending` guide to load a plugin.
