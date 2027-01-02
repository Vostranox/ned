<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# 5. Async work and performance

Use `ned.job.run` to wait for a program while you keep editing.
Install ripgrep (`rg`), add this command to `init.lua` and run `\[settings.reload]`.
Open a project file and choose `todo.count` with `\[command.execute]`.

```lua
ned.command.define("todo.count", {
  doc = "Count occurrences of TODO in the current project.",
  run = function()
    local root = ned.project.find_root()
    if not root then return ned.message("Open a project first") end
    local args = { "rg", "--no-config", "--count-matches", "--no-filename", "TODO", "." }
    local out = ned.job.run(args, { cwd = root })
    if out.code ~= 0 and out.code ~= 1 then
      return ned.message("Search failed: %s", out.stderr)
    end
    local n = 0
    for count in out.stdout:gmatch("%d+") do n = n + tonumber(count) end
    ned.message("%d TODOs", n)
  end,
})
```

Try two occurrences of `TODO` on the same line. The command counts both.
With no matches, ripgrep exits with code 1 and the command reports zero.
Use `\[keyboard.quit_dwim]` to stop a running command.

## Keep work off the drawing path

- Run jobs in a command or list callback. For an event handler that waits,
  pass `{ async = true }` as the last argument to `ned.on`.
- In a long loop, use `ned.sleep(0)` between batches so other tasks can run.
  Cache results for decoration providers and key predicates.
- Tasks started with `ned.spawn(fn)` inherit cancellation. If a task needs to outlive the command,
  use `ned.spawn(fn, { detached = true })`. Keep its handle and call `:cancel()` when the panel closes.

## Measure stalls

Run this with `\[lua.eval_region]` before and after scrolling a large listing.
Open `\[messages.show]` to compare the longest batch and task step, in milliseconds.

```lua
local r = ned.perf.report()
print(r.core.worst_batch_ms, r.core.worst_poll_ms)
for _, s in ipairs(r.core.stalls) do print(s.what, s.took_ms, s.limit_ms) end
```

Look for stalls in callbacks. In a decoration provider, limit work to the lines in view.

Next, [test a package](06-packaging-and-tests.md) in a fresh editor.
