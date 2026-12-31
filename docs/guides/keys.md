<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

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

Name the place first. Keys in `global` work everywhere unless a nearer place has the same key,
those in `dir` in directory listings and those in `normal` in normal state.
In Help, `help-page-in-normal` takes priority over `normal`, so
`\<help-page-in-normal>\[window.quit]` still closes the page with the example above.
`\[help.describe_keymap]` lists all places and says where their keys work.
For a shifted symbol, use the symbol itself as above.

If a key still does what it did, `\[help.describe_key]` names the place that has it. Bind it there.
`ned.keys.unset` hides a key in one place, so a wider place can still answer.
To make the key do nothing, bind it to `"undefined"`.

In a binding's `when` function, `ctx.keys` gives the sequence being looked up.
Use `ctx:matches("view.visual_line")` to check a named condition for the same keys and window.

## Changing a menu

In a menu, use `\<menu>\[menu.help]` then the entry's key to get its id and an edit to copy.
This changes one key in Git's push menu and removes another entry.

```lua
ned.menus.edit("git.push", { ["git.push_push_remote"] = { key = "P" }, ["git.push_other"] = false })
```

See `examples/settings/menus.lua` for labels and new entries.

## The core keys

To change how you cancel a prompt, interrupt busy work and run a command, change the bindings
together. This example moves the command picker and removes its old shortcuts on both schemes, except in terminals.

```lua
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

A larger scheme can be a folder. `keys/mine/init.lua` returns the table above.
Files beside it return only places and have the names of ned's own key files, such as `global.lua`.

```lua
return { global = { ["<f5>"] = "file.recent" } }
```

You can also inherit a scheme of yours, and a scheme called `emacs` can inherit ned's `emacs`.
Your row replaces the inherited one, even when its `when` does not hold.
The lists `areas` and `replace` replace the inherited ones too.
`replace = { "global" }` hides only the keys that ned itself has there, not those of the inherited scheme.

Without `inherits` a scheme starts with typing, cancelling and running a command by name.
`areas = require "ned.keys.areas"` adds the arrow keys and the keys of each page, such as directories and Git.
Bind the rest yourself: all other keys that work everywhere, the normal state and everything after the leader.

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
