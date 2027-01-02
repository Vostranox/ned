-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: clip

-- The diagnostics list keeps the selected diagnostic as sources add and move entries.

local t = ned.test
t.scheme "ned-adv360"
t.inline_prompts()
t.file(".project", "")
t.file("main.lua", "local x = 1\nlocal y = z\nreturn y\n")
t.open "main.lua"
t.lua [[
  ned.option.set("lsp.diagnostics", true)
  ned.option.set("lsp.diagnostics_inline", true)
  ned.lsp.diagnostics.set(ned.buffer.current(), "lint", {
    { start = { line = 1, col = 6 }, ["end"] = { line = 1, col = 7 }, severity = "warning",
      message = "unused variable `x`", code = "W1" },
    { start = { line = 2, col = 10 }, ["end"] = { line = 2, col = 11 }, message = "undefined global `z`",
      code = "E1" },
    { start = { line = 2, col = 0 }, severity = "info", message = "`y` could be inlined" },
  })
]]
t.settle()
t.expect_screen "inline"

t.lua [[ local v = ned.view.current(); v:set_selections({ v.buffer:pos { line = 2, col = 10 } }) ]]
t.settle()
t.expect_screen "point_line"

t.lua [[ ned.option.set("lsp.diagnostics_inline_position", "below") ]]
t.settle()

t.keys "M-g f"
t.settle()
t.expect_screen "pick"
t.keys "C-g"
t.settle()

t.keys "M-g d l"
t.settle()
t.expect_screen "list"

t.lua [[
  ned.lsp.diagnostics.set(ned.buffer.get("main.lua"), "extra", {
    { start = { line = 1, col = 0 }, severity = "info", message = "check the header" },
  })
]]
t.settle()
t.keys "RET"
t.settle()
t.eq(t.lua [[ return ned.view.current():selections()[1].head ]], 6, "open the highlighted diagnostic")

t.lua [[
    local b = ned.buffer.get("main.lua")
    ned.lsp.diagnostics.set(b, "extra", {})
    _G.levels = {
      {start = {line = 1, col = 0}, severity = "error", message = "same message"},
      {start = {line = 1, col = 0}, severity = "warning", message = "same message"}
    }
    ned.lsp.diagnostics.set(b, "lint", levels)
]]
t.settle()
t.keys "M-g d l"
t.settle()
t.lua [[
    local v = ned.view.current()
    local text = v.buffer:text()
    local first = assert(text:find("same message", 1, true))
    local second = assert(text:find("same message", first + 1, true))
    v:set_selections({second-1})
    ned.lsp.diagnostics.set(ned.buffer.get("main.lua"), "lint", levels)
]]
t.settle()
t.ok(t.lua [[
    local v = ned.view.current()
    local text = v.buffer:text()
    local first = assert(text:find("same message", 1, true))
    return v:selections()[1].head > first
]], "refresh keeps point on the second severity")

-- The first diagnostic moves to the byte the second one used to occupy.
t.lua [[
  ned.lsp.diagnostics.set(ned.buffer.get("main.lua"), "lint", {
    { start = { line = 2, col = 0 }, message = "first" },
    { start = { line = 3, col = 0 }, message = "second" },
  })
]]
t.settle()
t.keys "+ <backspace>"
t.settle()
t.eq(t.lua [[
  for _, v in ipairs(ned.view.list()) do
    if v.buffer.name == "main.lua" then return v.buffer:line_col(v:selections()[1].head).line end
  end
]], 2, "preview the first diagnostic before editing")
t.lua [[ ned.buffer.get("main.lua"):insert(0, "local a = 0\n") ]]
t.settle()
t.keys "g"
t.settle()
t.ok(t.buffer("lsp-diagnostics"):find("3:1  first", 1, true), "the refreshed row says line 3")
t.keys "+ RET"
t.settle()
t.eq(t.lua [[
  local v = ned.view.current()
  return v.buffer:line_col(v:selections()[1].head).line
]], 3, "the refreshed row leads to the first diagnostic")

t.lua [[ ned.lsp.diagnostics.set(ned.buffer.get("main.lua"), "lint", {}) ]]
t.keys "M-g d l"
t.settle()
t.eq(t.buffer("lsp-diagnostics"), "No diagnostics in open files\n")

t.ext("clip", "install")
t.open "main.lua"
t.lua [[
  ned.view.current():set_selections({1})
  ned.lsp.diagnostics.set(ned.buffer.current(), "lint", {
    {start={line=1,col=0}, message="a   b\n    ^", code="X"}
  })
]]
t.keys "M-g d p"
t.expect_echo("a b ^ [X]")
t.keys "M-g d C-w"
t.settle()
t.eq(t.ext("clip", "clipboard"), "a   b\n    ^", "copy preserves caret alignment")

-- A hook can change buffers before the command handles the old file's diagnostics.
t.open(t.file("other.lua", "local other = 1\n"))
t.open "main.lua"
t.lua [[
  ned.lsp.diagnostics.set(ned.buffer.current(), "lint", {
    { start = { line = 1, col = 6 }, message = "unused variable" },
  })
  ned.keymap.set("global", "<f6>", "lsp.diagnostics_next")
  ned.on("command.pre", function()
    local view = ned.view.current()
    view:set_buffer(ned.buffer.get("other.lua"))
    view:set_selections({1})
  end, {once=true})
]]
t.keys "<f6>"
t.settle()
t.eq(t.lua "return ned.buffer.current().name", "other.lua")
t.eq(t.lua "return ned.view.current():selections()[1].head", 1, "the other file keeps its cursor")
t.expect_echo "The window no longer shows the buffer with diagnostics"
