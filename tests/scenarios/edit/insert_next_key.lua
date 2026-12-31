-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Literal insertion takes the next key's character regardless of its binding, including in prompts.

local t = ned.test
t.scheme "emacs"
local ok, err = t.config [[
  ned.command.define("test.secret", {
    doc = "Read a secret and keep it.",
    run = function() secret = ned.prompt.text { prompt = "Password: ", masked = true } end,
  })
  ned.keymap.set("global", "<f6>", "test.secret")
  ned.command.define("test.plain", {
    doc = "Read a text and keep it.",
    run = function() answer = ned.prompt.text { prompt = "Text: " } end,
  })
  ned.keymap.set("global", "<f7>", "test.plain")
]]
t.ok(ok, err)
t.open(t.file("a.c", "one\ntwo\n"))

local function select(list)
  t.lua(("ned.view.current():set_selections(%s)"):format(list))
end

local function undo()
  t.lua [[ ned.spawn(function() ned.command.run("undo.undo") end) ]]
  t.settle()
end

t.keys "C-q"
t.ok(t.screen():find("Insert key:", 1, true), t.screen())
t.keys "TAB"
t.expect_text("a.c", "\tone\ntwo\n", "a real tab")
t.keys "C-q C-[ C-q C-l"
t.expect_text("a.c", "\t\27\12one\ntwo\n", "an escape and a form feed")
undo()
undo()
undo()
t.expect_text("a.c", "one\ntwo\n", "one step each")

select "{ 0, 4 }"
t.type "x"
t.keys "C-q TAB"
t.expect_text("a.c", "x\tone\nx\ttwo\n")
undo()
t.expect_text("a.c", "xone\nxtwo\n", "the undo takes the tabs at both cursors, not the typed text")
undo()
t.expect_text("a.c", "one\ntwo\n")

select "{ 0, 4 }"
t.keys "C-u 3 C-q TAB"
t.expect_text("a.c", "\t\t\tone\n\t\t\ttwo\n", "three tabs at each cursor")
undo()
t.expect_text("a.c", "one\ntwo\n")

select "{ { mark = 0, head = 3 } }, { region = 'active' }"
t.keys "C-q TAB"
t.expect_text("a.c", "\t\ntwo\n")
undo()

t.keys "C-q <f9>"
t.expect_echo "<f9> is no character"
t.keys "C-q C-g"
t.expect_echo "Cancelled"
t.expect_text("a.c", "one\ntwo\n")

t.lua [[ ned.buffer.current().read_only = true ]]
t.keys "C-q"
t.ok(not t.screen():find("Insert key:", 1, true), t.screen())
t.lua [[ ned.buffer.current().read_only = false ]]

t.keys "<f7>"
t.type "a"
t.keys "C-q TAB"
t.type "b"
t.keys "RET"
t.settle()
t.eq(t.lua "return answer", "a\tb")

t.keys "<f6>"
t.type "p"
t.keys "C-q C-l"
t.type "q"
t.settle()
t.eq(t.buffer "Minibuf-1", "Password: ***")
t.keys "RET"
t.settle()
t.eq(t.lua "return secret", "p\12q")
t.lua [[ ned.spawn(function() ned.command.run("help.lossage") end) ]]
t.settle()
local lossage = t.buffer "Help" or ""
t.ok(lossage:find("<f6>", 1, true), lossage)
local _, literal = lossage:gsub("C%-l", "")
t.eq(literal, 1, "only the C-l typed in the file:\n" .. lossage)
