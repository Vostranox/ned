<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# 7. Modes

Add this major mode to `init.lua` and run `\[settings.reload]`. Open a file ending in
`.applog` and look for *Log* on the mode line. Add the remaining examples to
`init.lua` in order. For two more examples, see `examples/modes/`.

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

The minor mode adds a shortcut to jump to the end of a log.
`globalize` enables it in log buffers.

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

The `when` condition enables the shortcut in normal state only. A negative
prefix makes `move.down` move up. Check the binding with `\[help.describe_key]`
in a log buffer using the `ned-adv360` scheme.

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
