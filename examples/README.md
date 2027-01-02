<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2027 Vostranox -->

# Customize ned

Run `M-x settings.open_init`, copy the parts you want into `init.lua` and save.
Run `M-x settings.reload` to try them. Check `M-x messages.show` if a line fails.
`M-` means Meta (usually Alt) and `C-` means Control.

## Settings and keys

| To do this | Start here |
| --- | --- |
| Set a language’s tab width, add a snippet or run code after saving | [settings/init.lua](settings/init.lua) |
| Define a command that inserts the date at every cursor | [`user.insert_date` and its `C-c i` binding](settings/init.lua) |
| Configure formatting, pickers, menus or a drop-down terminal | [settings/](settings/) |
| Bind F5 globally and override it in directories, remove a key or add a prefix | [keys/keys.lua](keys/keys.lua) |
| Start in normal mode and bind motions | [keys/modal.lua](keys/modal.lua) |
| Change word boundaries and selection behavior | [keys/moving.lua](keys/moving.lua) |
| Add a file type or toggle a writing mode | [Major mode](modes/major.lua) or [minor mode](modes/minor.lua) |

To keep a whole scheme, save [my-scheme.lua](keys/my-scheme.lua) as
`keys/my-scheme.lua` next to `init.lua` and set `ned.opt.keys.scheme = "my-scheme"`.
Use `M-x help.describe_key` in the relevant buffer to see which binding wins.
`M-x keys.reference` lists the scheme and `M-x keys.export` saves a copy.

## Add a feature

- **Lua plugin** — [Hello](plugins/hello/doc/hello.md) packages a command, key,
  option and minor mode. In a shell that exports `PWD`, run
  `ned-editor --test tests/hello.lua` from `plugins/hello/`.
  [INI mode](mode-lua/) adds language files and section navigation.
- **Rust extension** — [ned-ext-hello](../crates/ned-ext/src/bin/ned-ext-hello.rs)
  runs in a separate process and calls ned’s API. [Build your own copy](extension-rust.md)
  and register it with `ned.extension.add`.
- **Built-in Rust feature** — [feature-rust](feature-rust/src/count.rs) is a template
  for direct access to editor state. From the source root, `cargo xtask new-feature wordstats`
  creates and registers a crate in the workspace. Rebuild ned to use it.

See the [plugin tutorial](../docs/plugins/README.md) and the
[step-by-step instructions for all three paths](../docs/guides/extending.md).
