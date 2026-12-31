-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- Process completion waits for a minimum query length and debounces later edits.

local t = ned.test
t.area_keys()
-- The inline layout separates candidates with three spaces.
t.inline_prompts()
local ok, err = t.config [[
  ned.picker.define {
    name = "echo", prompt = "Echo: ", sort = "store",
    source = ned.source.process {
      name = "echo", async = true,
      command = { "printf", "%s-1\n%s-2\n%s-3\n", "{}", "{}", "{}" },
    },
  }
  ned.command.define("test.echo", {
    doc = "Pick an echo and insert it.",
    run = function(cx) cx.buffer:insert("<" .. ned.picker.open("echo") .. ">") end,
  })
  ned.keymap.set("global", "<f5>", "test.echo")
  ned.keymap.set("picker", "C-SPC", "prompt.refine")
]]
t.ok(ok, err)

local function flat() return t.lua "local s = ned.picker.session() return s and s.inline" end

local function ran()
  t.ok(t.ext("proc", "wait_idle", 10000), "the source's process ended")
  t.settle()
end
t.keys "<f5>"
t.ok(t.screen():find("\nEcho", 1), "an asynchronous prompt opens empty, its label the placeholder: " .. t.screen())
t.eq(flat(), nil, "an empty input shows nothing")
t.type "ab"
t.settle()
t.eq(flat(), nil, "two characters run nothing, and say nothing")
t.type "c"
ran()
t.eq(flat(), "abc-1   abc-2   abc-3", "the first run starts at once")
t.type "d"
t.eq(flat(), nil, "the new input does not show the previous query's rows during the debounce")
t.advance(100)
ran()
t.eq(flat(), "abcd-1   abcd-2   abcd-3", "the new run's rows replace them")
t.keys "C-SPC"
t.type "3"
t.eq(flat(), "abcd-3", "the refine's filter matches locally")
t.keys "RET"
t.expect_text("scratch", "<abcd-3>")
