<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# ned-hello

The minimal example plugin of the plugin guide (`docs/plugins/`).

- `hello.greet` (`C-S-h`): says `<greeting>, <buffer>!` in the echo area.
- `hello.greeting`: the greeting, set globally, per mode or per buffer (`opts.greeting` sets its default).
- `hello.name`: the face `hello-mode` paints the buffer's first line with.
- `hello-mode` (the command `hello.mode`): a minor mode with the lighter ` Hi` and `S-<f8>` in its keymap.

Load it from `~/.config/ned/init.lua`:

```lua
ned.pkg.add { "ned-hello", dir = "~/src/ned/examples/plugins/hello", opts = { greeting = "Hi" } }
```
