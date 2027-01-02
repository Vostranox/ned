-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Help at point resolves names, bound keys and diagnostics in the current context.

local t = ned.test
t.resize(180, 50)

local function help()
  return t.buffer "Help" or ""
end

local function at(name, text)
  t.lua(([[
    for _, w in ipairs(ned.window.list()) do
      if w.buffer.name == %q then
        w:select()
        local at = w.buffer:text(0, w.buffer:len()):find(%q, 1, true)
        w:set_selections({ at })
      end
    end
  ]]):format(name, text))
  t.keys "C-h ."
  t.settle()
end

t.open(t.file("init.lua", table.concat({
  "ned.opt.font.size = 11",
  'ned.keymap.set("global", "C-x C-f", "file.find")',
  "ned.keymap.set('global', 'C-x C-s', 'file.save')",
  'ned.face.set("help-key", { bold = true })',
  'local keys = { ["RET"] = "newline", ["SPC f f"] = "file.find" }',
  'ned.mode.enable("dir")',
  "",
}, "\n")))
t.settle()

at("init.lua", "font.size")
t.ok(help():find("font.size is an option", 1, true), "an option through ned.opt:\n" .. help())
at("init.lua", "keymap.set")
t.ok(help():find("ned.keymap.set is a function of the Lua API", 1, true), "a Lua function:\n" .. help())
at("init.lua", "file.find")
t.ok(help():find("file.find is ", 1, true), "a command in a string:\n" .. help())
at("init.lua", "C-x C")
t.ok(help():find("C-x C-f runs", 1, true), "a key in a string:\n" .. help())
at("init.lua", "C-x C-s")
t.ok(help():find("C-x C-s runs", 1, true), "a single-quoted sequence:\n" .. help())
at("init.lua", "help-ke")
t.ok(help():find("help-key is a face", 1, true), "a face in a string:\n" .. help())
at("init.lua", "RET")
t.ok(help():find("RET runs", 1, true), "a named key alone in a string:\n" .. help())
at("init.lua", "SPC f")
t.ok(help():find("SPC f f", 1, true), "several keys in a string:\n" .. help())
at("init.lua", "dir\")")
t.ok(help():find("dir is a major mode", 1, true), "a mode in a string:\n" .. help())

t.keys "q"
t.open(t.file("settings.toml", "[font]\nsize = 12\n['ui'] # display\n'line_numbers' = 'absolute'\n"))
t.settle()
at("settings.toml", "siz")
t.ok(help():find("font.size is an option", 1, true), "a bare key under its table:\n" .. help())
at("settings.toml", "line_numbers")
t.ok(help():find("ui.line_numbers is an option", 1, true), "a quoted key under its table:\n" .. help())

t.open(t.file("notes.txt", "nothing to see here\nthe lint finds this\n"))
t.settle()
at("notes.txt", "nothing")
t.expect_echo "No help at point"

t.lua [[
  ned.option.set("lsp.diagnostics", true)
  ned.option.set("lsp.diagnostics_inline", true)
  ned.lsp.diagnostics.set(ned.buffer.current(), "lint", {
    { start = { line = 2, col = 0 }, ["end"] = { line = 2, col = 8 }, message = "a lint's note" },
  })
]]
t.settle()
at("notes.txt", "lint finds")
t.expect_echo "a lint's note [lint]"

t.open(t.file("words.txt", 'say "hello" now\n'))
t.settle()
t.lua [[
  ned.lsp.diagnostics.set(ned.buffer.current(), "lint", {
    { start = { line = 1, col = 4 }, ["end"] = { line = 1, col = 11 }, message = "a word's note" },
  })
]]
t.settle()
at("words.txt", "ello")
t.expect_echo "a word's note [lint]"
