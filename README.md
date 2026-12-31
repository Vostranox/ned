<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# ned

ned is a text editor for people who like Emacs but want it to be faster. It is written in Rust, draws its text on the
GPU and keeps responding while it searches, parses code or runs Git.

Multiple cursors, a Git interface like Magit, a terminal and support for language servers and coding agents are built
in. You configure it in Lua.

## Build

Install [rustup](https://rustup.rs), Git and the C and C++ tools of your system. On Linux, also install `pkg-config`
and the development files of fontconfig (`libfontconfig-dev` on Debian and Ubuntu).
Then, in the folder of this repository:

```sh
cargo install --locked --path crates/ned
```

This installs `ned` into `~/.cargo/bin`. The build downloads Zig 0.16.0 if needed.

## Explore

`M-x` runs a command by name.
You can use `help.search` to explore existing commands, options, keys and more.

## Your init.lua

`M-x settings.open_init` opens it. It is `~/.config/ned/init.lua`, or `%APPDATA%\ned\init.lua` on Windows. For example:

```lua
ned.opt.keys.scheme     = "ned-adv360"
ned.opt.ui.theme        = "catppuccin-mocha"
ned.opt.ui.line_numbers = "absolute"
ned.opt.font.size       = 12

ned.keymap.set("global", "<f5>", "file.recent")
```

Save it and run `M-x settings.reload` or `M-x lua.eval_buffer`.

## Keys

`M-x keys.reference` lists every key, what it runs and where it is set.

To change a few, set them in `init.lua`:

```lua
ned.keymap.set("dir", "<f5>", "buffer.revert")          -- in directories only
ned.keymap.set("global", "C-c f", "project.find_file")  -- C-c, then f
ned.keymap.set("global", "C-z", false)                  -- off
```

To change many, run `M-x keys.export` and type a name, such as `mine`. It writes all keys to
`~/.config/ned/keys/mine.lua`. Edit that file and choose it with `ned.opt.keys.scheme = "mine"`.

[examples/keys/](examples/keys/) shows a leader key, a modal setup and a scheme that changes only a few keys.

## Examples

[examples/](examples/) has more [key schemes](examples/keys/), [settings](examples/settings/),
[modes](examples/modes/) and a small [plugin](examples/plugins/hello/).

[GPL, version 3 or later](LICENSE) · [Credits](docs/legal/CREDITS.md)
