<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# The leader and key hints

The leader is a shortcut that opens a group of commands. With the default Emacs keys,
hold Meta and press m. To move to the first nonblank character on a line, use `\[move.indentation]`.

To check your leader key, use `\[help.describe_option]` and enter `keys.leader_alt`.
Both built-in schemes use this key while typing and in prompts. In the normal and special
states of `ned-adv360`, you can also use `keys.leader`.

## Find a command under the leader

Press the leader and pause. In the `emacs` scheme ned then shows the keys that can follow.
In other schemes, turn these hints on with `\[keys.key_hints_toggle]`.
Choose a key from the hints. A `+` marks a group of keys.
With Emacs keys, choose `+Project` to find a file or run a task. Use `\[keyboard.quit_dwim]` to cancel.

Each scheme has its own groups. A new scheme without `inherits` starts with an empty `leader` map.
In a built-in scheme, try this in `init.lua` to add a Compare group and a shortcut to Agents.

```lua
-- Add a leader group and a shortcut
ned.keymap.define("my-compare", { doc = "Compare." })
ned.keymap.set("leader", "v", ned.keymap.ref("my-compare"))
ned.keymap.set("my-compare", "h", ned.cmd.compare.with_head)
ned.keymap.set("leader.agents", "S", ned.cmd.agents.send_target)
```

The hints show the first sentence of `doc`, here `+Compare`. Without a description, they show the keymap name.

To see the choices without waiting, use `\[help.describe_keymap]` and enter `leader`.

Hints also work after other prefixes. For a long list, the key set by `keys.key_hints_page_key`
shows the paging controls. If the prefix already binds that key, its binding takes priority.

## Emacs leader groups

After the leader, press a letter to open its group. Pause again to see its commands.

| Key | Group | Key | Group | Key | Group |
| --- | --- | --- | --- | --- | --- |
| `a` | Agents | `f` | Files | `p` | Project |
| `b` | Buffers | `g` | Git | `r` | Replace |
| `c` | Compile | `i` | Pins | `s` | Search |
| `d` | Folders | `k` | Cursors | `t` | Terminals |
| `e` | Edit | `l` | Live | `w` | Windows |

In Compile and Search, choose `h` for the current folder or `p` for the project.
In Buffers and Pins, use `r` to rename an item.
In Cursors, skip or unmark a cursor, then use the repeat keys shown in the echo area.
The groups are the same while you type in a terminal. There, Terminals can also edit the command line,
copy the last output, split the window or open a tab.

## Set the leader and delay

This `init.lua` example keeps the default alternate leader and shows hints after half a second.

```lua
ned.opt.keys.leader_alt = "M-m"
ned.opt.keys.key_hints = true
ned.opt.keys.key_hints_delay_ms = 500
```

Use `keys.leader_states` to choose which states use the main prefix.
See `examples/keys/` for custom keys (`keys.lua`), a normal state (`modal.lua`),
word selection (`moving.lua`) and a scheme of your own (`my-scheme.lua`).
