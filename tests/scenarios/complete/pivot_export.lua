-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- Pivoting carries the query into a child picker. Export keeps the search terms and filter.

local t = ned.test
t.area_keys()
t.inline_prompts()
local ok, err = t.config [[
  ned.picker.define {
    name = "search", prompt = "Rg: ", sort = "store",
    source = ned.source.process { name = "search", async = true, command = { "true" } },
  }
  ned.picker.define {
    name = "files", prompt = "Find file: ", sort = "store",
    source = ned.source.static {
      name = "files", category = "location",
      items = { "defun foo bar.el", "defun.el", "other.el" },
    },
  }
  ned.command.define("test.search", {
    doc = "Search and insert the answer.",
    run = function(cx) cx.buffer:insert("<search:" .. ned.picker.open("search") .. ">") end,
  })
  ned.command.define("test.files", {
    doc = "Pick a file and insert it.",
    run = function(cx) cx.buffer:insert("<file:" .. ned.picker.open("files") .. ">") end,
  })
  ned.keymap.set("global", "<f5>", "test.search")
  ned.keymap.set("global", "<f6>", "test.files")
  ned.keymap.set("prompt", "M-t", { cmd = "prompt.pivot", args = { { cmd = "test.files", carry = "async_terms" } } })
  ned.keymap.set("prompt", "M-a", "prompt.export")
  ned.keymap.set("prompt", "<f8>", "command.execute")
  ned.keymap.set("picker", "C-SPC", "prompt.refine")
]]
t.ok(ok, err)

t.keys "<f5> <f8>"
t.type "prompt.pivot_dirs"
t.settle()
t.eq(t.lua "return ned.picker.session().current", nil, "only built-in directory searches can pivot")
t.keys "C-g C-g"

t.keys "<f5>"
t.type [[\\++ \{2}+]]
t.keys "M-t"
t.eq(t.lua "return ned.picker.session().input", [[\\+ \{2}+]], "only the possessive suffix goes")
t.keys "C-g C-g"

t.keys "<f5>"
t.type "defun foo -tlisp"
t.keys "C-SPC"
t.type "bar"
t.keys "M-t"
t.ok(t.screen():find("\ndefun foo bar[^\n]*Rg › Find file"), "the files' picker opens over the prompt, with the carried input")
t.eq(t.lua "local s = ned.picker.session() return s and s.inline", "defun foo bar.el", "the project files' picker filters with it")
t.keys "C-g"
t.eq(t.lua "local s = ned.picker.session() return s and (s.frozen .. ' | ' .. s.input)", "defun foo -tlisp | bar",
  "C-g returns to the first prompt as it was")
t.keys "M-t"
t.keys "RET"
t.expect_text("scratch", "<file:defun foo bar.el>")
t.ok(t.echo() ~= "Cancelled", "the first command ended quietly")
t.eq(t.lua "return #ned.view.list()", 1, "both prompts closed")

t.keys "<f6> e l M-a"
local exported = t.buffer("results: el")
t.ok(exported:find('^files "el" in [^\n]+   3 matches\n'), "the header every export has: " .. exported)
t.eq(exported:gsub("^[^\n]*\n", ""), "defun foo bar.el\ndefun.el\nother.el\n", "every match, in the shown order")
t.eq(t.lua "return ned.view.current().buffer.name", "results: el", "the list shows, selected")
t.expect_text("scratch", "<file:defun foo bar.el>")
