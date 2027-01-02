<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# Keys

The default is Emacs. Type right away. To reach ned's tools, hold Meta and
press m, then pause to see the groups. Try `\[edit.duplicate]` to duplicate the
current line or `\[jump.line]` to jump to a line on screen. The `leader` guide lists the groups.

Use `\[help.describe_bindings]` to see the keys that work here.
To check one, use `\[help.describe_key]` and press the key.
To find the keys for a command, use `\[help.where_is]`.

Use `\[keys.reference]` for the whole scheme and the source of each key.
Use `\[keys.unbound]` to find commands that need a shortcut.

## Choose a layout

Open `\[settings.menu]` and choose *Keymap*. Use `\[settings.save]` to keep your choice,
or set `ned.opt.keys.scheme` in `init.lua`.

- `emacs` uses Emacs keys without a normal state.
- `ned-adv360` starts in normal state on a Kinesis Advantage360 layout.
  Use `\<normal>\[modal.insert]` to type and `\<insert>\[modal.insert_exit]` to return to normal.

With `ned-adv360`, Help and Messages open in normal state (`N`). You can move, select and copy
as in a file. Both buffers are read-only.

Git status, folders, lists, agents and manual pages open in special state (`S`).
These buffers show something to act on or read. Letters run commands.
Keys in `special` come before the buffer's own keys. A binding there can hide the key for staging a file.

Run commands by name with `\[command.execute]`.
Use `\[editor.exit]` to close the frame if the server is persistent or to quit ned otherwise.
To add a normal state and use Space as its leader, copy `examples/keys/modal.lua` into `init.lua`.

## Change a few keys in init.lua

Open `\[settings.open_init]`. This example selects `ned-adv360`, binds a key for recent files
in normal state and puts the buffer switcher under the leader. Save and run `\[settings.reload]`.

```lua
ned.opt.keys.scheme = "ned-adv360"
ned.keys.set("normal", "q", ned.cmd.file.recent)
ned.keys.set("leader", "!", ned.cmd.buffer.switch)
```

The first argument chooses a keymap. Use `dir` for directory listings or `normal` for normal state.
Use `global` for a shortcut that works wherever a more specific keymap leaves it free.
In Help, `help-page-in-normal` takes priority over `normal`, so
`\<help-page-in-normal>\[window.quit]` still closes the page with the example above.
`\[help.describe_keymap]` lists all places and says where their keys work.
For a shifted symbol, use the symbol itself as above.

If your new shortcut has no effect, press `\[help.describe_key]` and then the shortcut.
Check which keymap handled it. Use `ned.keys.unset` to remove a binding from that map
and let other maps handle the key. Bind it to `"undefined"` to block the key instead.

In a binding's `when` function, `ctx.keys` gives the sequence being looked up.
Use `ctx:matches("view.visual_line")` to check a named condition for the same keys and window.

## Changing a menu

In a menu, use `\<menu>\[menu.help]` then the entry's key to get its id and an edit to copy.
This changes one key in Git's push menu and removes another entry.

```lua
-- Change the Git push menu
ned.menus.edit("git.push", { ["git.push_push_remote"] = { key = "P" }, ["git.push_other"] = false })
```

See `examples/settings/menus.lua` for labels and new entries.

## The core keys

This example uses one key to cancel a prompt, quit the current action and interrupt busy work.
It also moves the command picker to another key and removes its old global shortcuts.
Terminals have their own bindings.

```lua
-- Change the cancel and command keys
ned.keys.set("global", "<f7>", ned.cmd.keyboard.quit_dwim)
ned.keys.set("prompt", "<f7>", ned.cmd.prompt.abort)
ned.opt.keys.interrupt_keys = { "<f7>" }
ned.keys.set("global", "<f8>", ned.cmd.command.execute)
ned.keys.unset("global", "M-x")
ned.keys.unset("global", "M-X")
```

Keep at least one single key in `keys.interrupt_keys` so you can stop a busy editor.

## Give your layout a name

Use `\[keys.export]` to save your current keys as a scheme. To inherit a scheme and keep
only your changes, create `keys/mine.lua` in your configuration directory.
Here `false` hides an inherited key.

```lua
-- Inherit ned-adv360 in keys/mine.lua
return {
  inherits = "ned-adv360",
  maps = {
    normal = {
      q = "file.recent",
      x = false,
    },
  },
}
```

To split a larger scheme across files, put the table above in `keys/mine/init.lua`.
Name the other files after ned's own key files. For example, `keys/mine/global.lua`
can return a table of bindings like this one.

```lua
-- Add global shortcuts in keys/mine/global.lua
return { global = { ["<f5>"] = "file.recent" } }
```

You can inherit another custom scheme. A custom scheme named `emacs` can even inherit
the built-in `emacs` scheme.

- Your binding replaces the inherited binding even when its `when` condition is false.
- If you supply `areas` or `replace`, your list replaces the inherited list.
  `replace = { "global" }` hides ned's built-in global bindings. The inherited scheme's
  own bindings still apply.

Without `inherits`, you start with typing, cancellation and running commands by name.
Add `areas = require "ned.keys.areas"` to get arrow keys and bindings for views such as
directories and Git. Supply your own global, normal-state and leader bindings.

## Select your layout in init.lua

```lua
ned.opt.keys.scheme = "mine"
```

Saving the active scheme in ned reapplies it. If a switch fails, check `\[messages.show]`.
Use `\[keys.conflicts]` to find state keys that hide actions in a mode or section.

## Key examples

Find `examples/` in the source tree or at the top of the macOS and Windows archives.
On Linux look in `share/ned/examples/`.

From `examples/keys/`, copy `keys.lua`, `modal.lua` or `moving.lua` into `init.lua`,
or save `my-scheme.lua` in your `keys/` directory and select `my-scheme`.

Use `\[help.search]` to find more settings under `keys`.
