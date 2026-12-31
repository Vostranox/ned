-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Load from init.lua. After edits, run `pkg.reload` on `ned-hello`.
--   ned.pkg.add { "ned-hello", dir = "~/src/ned/examples/plugins/hello", opts = { greeting = "Hi" } }

local M = {}

local ns = ned.decor.namespace("hello")

local function mark(buf)
  local first = buf:line(1) or ""
  ns:set(buf, { { from = 0, to = #first, face = "hello.name" } })
end

function M.setup(opts)
  opts = opts or {}

  ned.option.define {
    name = "hello.greeting",
    type = ned.t.string,
    default = opts.greeting or "Hello",
    doc = "What `hello.greet` says before the buffer's name.",
    scopes = { "global", "mode", "buffer" },
  }

  ned.face.define("hello.name", { fg = "#7fbbb3", weight = "bold" })

  ned.command.define("hello.greet", {
    doc = "Greet the current buffer in the echo area.",
    run = function(cx)
      ned.message("%s, %s!", ned.opt.hello.greeting, cx.buffer.name)
    end,
  })
  ned.keymap.set("global", "C-S-h", "hello.greet")

  -- The keymap applies only while the mode is on.
  ned.mode.define_minor("hello-mode", {
    lighter = " Hi",
    doc = "Show the buffer's first line in `hello.name`.",
    keymap = { ["S-<f8>"] = "hello.greet" },
    enable = function(buf) mark(buf) end,
    disable = function(buf) ns:clear(buf) end,
  })
  ned.command.define("hello.mode", {
    doc = "Toggle `hello-mode` in the current buffer.",
    run = function(cx)
      local on = false
      for _, minor in ipairs(ned.mode.minors(cx.buffer)) do
        if minor == "hello-mode" then on = true end
      end
      ned.mode.minor("hello-mode", not on, cx.buffer)
    end,
  })
end

return M
