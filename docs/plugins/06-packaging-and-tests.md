<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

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

## Change the package

- Edit the greeting in `lua/hello/init.lua`. Save, run `\[pkg.reload]` and choose `ned-hello`.
  Try the command again.
- Check `\[messages.show]` for errors. Use `ned.pkg.get("ned-hello")` to inspect the package.
- Keep the package name and version in the manifest. The `ned` field gives the supported
  range of `ned.api_version`. See the [API changelog](changelog.md).

## Load on demand

The example loads at startup. To load it when you first run its command,
add this section to the end of `ned-plugin.toml` and reload the package.

```toml
[lazy]
commands = ["hello.greet"]
```

To load on a key, list it in `lazy.keys` and bind it in the module.
For a formatter that needs the first save, load on the file's mode with `lazy.modes`.

## Run the test

From the package directory in a shell that exports `PWD`, run `ned-editor --test tests/hello.lua`.
The scenario loads the local package in a fresh editor, opens a Markdown file and checks
the greeting, binding, option and minor mode.

Read `tests/hello.lua` in the package before adding a case.
Use `t.settle()` after loading the package and `t.lua` to inspect the editor.
See `runtime/lua/ned/test.lua` for more helpers.

When sharing a package, put the manifest at the repository root.
Document dependencies and setup in `doc/hello.md`. To add your own file type,
continue to [Modes](07-modes.md).
