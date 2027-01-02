<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# ned-hello

Add this to `init.lua` and change the path to your copy of ned's source tree.

```lua
ned.pkg.add { "ned-hello", dir = "~/src/ned/examples/plugins/hello", opts = { greeting = "Hi" } }
```

Run `settings.reload`, open `notes.md` and press `C-S-h`. The `hello.greet`
command shows “Hi, notes.md!” in the echo area. Change `opts.greeting` to set
the default, or set `hello.greeting` globally, by mode or for one buffer.

Run `hello.mode` to toggle the minor mode. When enabled, it highlights the
first line with the `hello.name` face, adds “Hi” to the mode line and binds
`S-<f8>` to `hello.greet`.

See `docs/plugins/06-packaging-and-tests.md` for the package test.
