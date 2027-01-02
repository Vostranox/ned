<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# 6. Packaging and tests

Copy `examples/plugins/hello/` from ned's source tree to `~/code/ned-hello`.
Move chapter 1's `lua/hello/` out of your configuration directory. Otherwise
`require("hello")` finds that copy first. In `init.lua`, replace the setup call
and any `hello.greeting` overrides from chapter 1 with this line.

```lua
ned.pkg.add { "ned-hello", dir = "~/code/ned-hello", opts = { greeting = "Hi" } }
```

Run `\[settings.reload]` and choose `hello.greet` with `\[command.execute]`.
Try `hello.mode` too. Only the packaged example defines it.
The package loader reads `ned-plugin.toml`, requires `lua/hello/init.lua` and passes
the options to `setup`.

## Run the test

From the package directory in a shell that exports `PWD`, run `ned-editor --test tests/hello.lua`.
The scenario loads the package in a fresh editor, opens a Markdown file and checks
the greeting, binding, option and minor mode.

Use `t.settle()` after loading the package and `t.lua` to inspect the editor.
See `runtime/lua/ned/test.lua` in ned's source tree for more helpers.

## Change the package

In `lua/hello/init.lua`, change the exclamation mark in `ned.message` to a full stop.
Save, run `\[pkg.reload]` and choose `ned-hello`. Run `hello.greet` again and check
the punctuation. Restore the original message before rerunning the test.

Use `\[pkg.status]` to check the package state and any loading error.
In Lua, inspect the package with `ned.pkg.get("ned-hello")`.
The manifest's `ned` field gives the supported range of `ned.api_version`.
See the [API changelog](changelog.md).

## Load on demand

To load the plugin on its first command or shortcut, add this section to
`ned-plugin.toml` and reload the package.

```toml
[lazy]
commands = ["hello.greet", "hello.mode"]
keys = ["C-S-h"]
```

Each key in `lazy.keys` needs a global binding in the module. To load a formatter
when a file opens, list its modes in `lazy.modes`.

## Share through Git

Put `ned-plugin.toml` at the repository root and document setup in `doc/hello.md`.
After publishing, replace the `dir` declaration with the following, using your
account in place of `OWNER`. For a Git package, call `setup` yourself in `config`.

```lua
ned.pkg.add {
  "github:OWNER/ned-hello",
  name = "ned-hello",
  config = function() require("hello").setup { greeting = "Hi" } end,
}
```

By default ned installs missing packages after startup. Use `\[pkg.install]` to
install manually. ned records the commit in `ned-lock.toml`. Run `\[pkg.update]`
to review changes and `\[pkg.update_apply]` to apply them.

To add your own file type, continue to [Modes](07-modes.md).
