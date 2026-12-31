<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# 5. Async work and performance

Use `ned.job.run` in a command to wait for a program while you keep editing.
Install ripgrep (`rg`), put this command in `init.lua` and run `\[settings.reload]`.
Open a project and run `todo.count` with `\[command.execute]`.

```lua
ned.command.define("todo.count", {
  doc = "Count occurrences of TODO in the current project.",
  run = function()
    local root = ned.project.find_root()
    if not root then return ned.message("Open a project first") end
    local out = ned.job.run({ "rg", "--count-matches", "--with-filename", "TODO", "." }, { cwd = root })
    if out.code ~= 0 and out.code ~= 1 then
      return ned.message("Search failed: %s", out.stderr)
    end
    local n = 0
    for count in out.stdout:gmatch(":(%d+)\n") do n = n + tonumber(count) end
    ned.message("%d TODOs", n)
  end,
})
```

Try a project with no matches. ripgrep exits with code 1 and the command reports zero.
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

```lua
local r = ned.perf.report()
print(r.core.worst_batch_ms, r.core.worst_poll_ms)          -- the longest batch and task step so far
for _, s in ipairs(r.core.stalls) do print(s.what, s.took_ms, s.limit_ms) end
```

Check the longest batch and task step. Look at the recorded stalls for work to move out of
callbacks. In a decoration provider, limit the work to the lines in view.

Next, [test a package](06-packaging-and-tests.md) in a fresh editor.
