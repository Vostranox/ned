<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# ned

ned is a text editor for people who like Emacs but want it to be faster. It is written in Rust, draws its text on the
GPU and keeps responding while it searches, parses code or runs Git.

Multiple cursors, a Git interface like Magit, a terminal and support for language servers and coding agents are built
in. You configure it in Lua.

## Install

Download a [release](https://github.com/Vostranox/ned/releases) for your system and
[unpack and run ned](.github/INSTALL.md).

### Build from source

Install [rustup](https://rustup.rs), Git and the C and C++ tools of your system. On Linux, also install `pkg-config`
and the development files of fontconfig (`libfontconfig-dev` on Debian and Ubuntu).
Run the following command from the repository root.

```sh
cargo install --locked --path crates/ned
```

This installs the `ned` launcher and `ned-editor` in `~/.cargo/bin`. The build downloads Zig 0.16.0 if needed.

## First steps

Run `ned` or `ned path/to/file`. With the default Emacs bindings, `C-` means Control
and `M-` means Meta (usually Alt).

- Open a file with `C-x C-f` and save with `C-x C-s`.
- Press `M-x` to run a command by name. Use `C-g` to cancel a prompt.
- Press `C-h C-h` to search Help or `C-h i` to browse the built-in guides.

## Your init.lua

`M-x settings.open_init` opens it. It is `~/.config/ned/init.lua`, or `%APPDATA%\ned\init.lua` on Windows. Try this configuration.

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

Set individual shortcuts in `init.lua`.

```lua
ned.keymap.set("dir", "<f5>", "buffer.revert")          -- in directories only
ned.keymap.set("global", "C-c f", "project.find_file")  -- C-c, then f
ned.keymap.set("global", "C-z", false)                  -- remove this global binding
```

To change many, run `M-x keys.export` and type a name, such as `mine`. It writes all keys to
`~/.config/ned/keys/mine.lua`. Edit that file and choose it with `ned.opt.keys.scheme = "mine"`.

[examples/keys/](examples/keys/) shows a leader key, a modal setup and a scheme that changes only a few keys.

## Examples

[Browse the examples](examples/README.md) to change settings and keys, write a Lua
plugin, or add a Rust extension or built-in feature.

[GPL, version 3 or later](LICENSE) · [Credits](docs/legal/CREDITS.md)
