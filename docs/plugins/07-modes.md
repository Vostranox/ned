<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# 7. Modes

To recognize application logs, add a major mode to `init.lua`.
Run `\[settings.reload]` and open a file ending in `.applog`.
Look for *Log* on the mode line. For two complete small modes, see `examples/modes/`.

```lua
ned.mode.define_major("applog", {
  parent = "text",                       -- inherit text keys, options and hooks
  lighter = "Log",                       -- the mode line's name
  doc = "Application logs: one record per line.",
  files = { "*.applog" },                -- globs that detect it
  first_line = [=[^\[applog\]]=],        -- match the first line
  options = { ["editing.tab_width"] = 8, ["indent.tabs"] = true },
  keymap = { ["S-<f5>"] = "move.down" },
})
```

A mode's keys belong to the place of the same name, here `applog`. In a package, start the names of
modes, states and places with the package's name, such as `notes-list`. ned refuses a name that is taken.

Try a file with no extension whose first line starts with `[applog]`.
To change just one buffer, use `ned.mode.set("applog", buf)`.
Check the parent with `ned.mode.derived_p(buf, "text")`.

## Add an optional shortcut

This minor mode adds a shortcut to the end of the log.
The call to `globalize` enables it in matching buffers.

```lua
ned.mode.define_minor("applog-jump", {
  lighter = " Jump",
  doc = "Add a shortcut to the end of a log.",
  keymap = { ["S-<f7>"] = "move.buffer_end" },
})
ned.mode.globalize("applog-jump", { predicate = { "applog" } })
```

For just one buffer, omit the call to `globalize` and use
`ned.mode.minor("applog-jump", true, buf)`.

## Limit a binding to normal state

Here `when` checks the state. A negative prefix reverses the movement.
Check the binding with `\[help.describe_key]`.

```lua
ned.keymap.set("applog", "S-<f6>", {
  cmd = "move.down", prefix = -1,
  when = function(ctx) return ctx.state == "normal" end,
})
```

## Start in a state of its own

Give log buffers their own movement keys and a one-letter indicator.
This example also defines a command to return to normal state.

```lua
ned.modal.state { name = "applog-nav", cursor = "box", indicator = "L", map = {
  j = "move.down", k = "move.up", q = "applog.stop_reading",
} }
ned.modal.initial_state { applog = "applog-nav" }   -- applog buffers start in it
ned.command.define("applog.stop_reading", {
  doc = "Return to normal state when reading an application log.",
  states = { "applog-nav" },
  run = function(cx) ned.modal.enter("normal", cx.buffer) end,
})
```

Reload and open a new log. Check the indicator, move between records and try the exit binding.
Use `ned.modal.current(buf)` to check the state in a [package test](06-packaging-and-tests.md).
