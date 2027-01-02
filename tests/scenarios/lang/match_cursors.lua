-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Each cursor needs a distinct, complete pair before any surrounding pair can change.

local t = ned.test
t.area_keys()
t.config [[
  ned.keymap.set("global", "<f4>", "select.match_inside")
  ned.keymap.set("global", "<f6>", "edit.surround_add")
  ned.keymap.set("global", "<f7>", "edit.surround_replace")
  ned.keymap.set("global", "<f8>", "edit.surround_delete")
  ned.keymap.set("global", "<f9>", "move.match_pair")
  ned.keymap.set("global", "<f10>", "edit.wrap_pair")
  ned.keymap.set("global", "<f11>", "mark.exchange")
]]

local function set(text, ...)
  t.lua(("local b = ned.buffer.current(); b:delete(0, b:len()); b:insert(0, %q)"):format(text))
  local list = {}
  for _, pos in ipairs({ ... }) do
    list[#list + 1] = tostring(pos)
  end
  t.lua(("ned.view.current():set_selections({ %s })"):format(table.concat(list, ", ")))
end

local function heads()
  return t.lua [[
    local out = {}
    for _, s in ipairs(ned.view.current():selections()) do out[#out + 1] = tostring(s.head) end
    return table.concat(out, " ")
  ]]
end

set("(abc)", 2)
t.keys "<f7> ( ESC"
t.expect_echo "Cancelled"
t.expect_text("scratch", "(abc)")
t.keys "<f6> C-t"
t.expect_text("scratch", "(abc)")
t.lua [[ ned.view.current():set_selections({ { head = 1, mark = 4 } }, { region = "active" }) ]]
t.keys "<f10> ESC"
t.expect_text("scratch", "(abc)")

set("(abc)", 2)
t.keys "<f7> ESC z"
t.eq(t.buffer("scratch"), "(azbc)", "cancelling the first answer leaves the next key alone")
set("\27abc\27", 2)
t.keys "<f8> ESC"
t.expect_echo "Cancelled"
t.expect_text("scratch", "\27abc\27")

set("\tabc\t", 2)
t.lua [[ ned.spawn(function() ned.command.run("edit.surround_replace", { "\t", "[" }) end) ]]
t.settle()
t.eq(t.buffer("scratch"), "[abc]", "explicit arguments can name literal delimiters")

set("(a) (b)", 1, 5)
t.keys "<f7> ( ["
t.expect_text("scratch", "[a] [b]")
t.lua "ned.buffer.current():undo()"
t.expect_text("scratch", "(a) (b)")

set("(a) (b)", 1, 5)
t.keys "<f8> m"
t.expect_text("scratch", "a b")
t.eq(heads(), "0 2", "the cursors keep their characters")

set("(a b)", 1, 3)
t.keys "<f7> ( ["
t.expect_echo "Multiple cursors share the same surround"
t.expect_text("scratch", "(a b)")

set('s = "abc\ndef" + "x"', 5, 14)
t.keys '<f8> "'
t.expect_echo "Multiple cursors share the same surround"
t.expect_text("scratch", 's = "abc\ndef" + "x"')

set("(a) b", 1, 4)
t.keys "<f8> ("
t.expect_echo "No matching surround at every cursor"
t.expect_text("scratch", "(a) b")

t.lua [[ ned.view.current():set_selections({ 1, 4 }, { primary = 2 }) ]]
t.keys "<f8> ("
t.expect_echo "No matching surround here"
t.expect_text("scratch", "(a) b")

set("ab cd", 0, 3)
t.keys "<f6> *"
t.expect_text("scratch", "*a*b *c*d")
set("e\u{301} \r\nx", 0, 4)
t.keys "<f6> ("
t.expect_text("scratch", "(e\u{301}) (\r\n)x")
set("abc\r\nnext", 3)
t.keys "C-SPC <f6> ("
t.expect_text("scratch", "abc(\r\n)next")
t.keys "C-w"
t.expect_text("scratch", "abcnext")
set("abc\r\nnext", 3)
t.keys "C-x SPC <f6> ("
t.expect_text("scratch", "abc()\r\nnext")
t.keys "C-w"
t.expect_text("scratch", "abc\r\nnext")

set("((x)) ((((z))))", 2, 10)
t.keys "<f4> ( <f4> ( <f4> ( <f4> ("
t.settle()
local nested = t.lua "return ned.view.current():selections()"
t.eq(nested[1].head, 1, "the shallower selection stays at its outermost scope")
t.eq(nested[1].mark, 4)
t.eq(nested[2].head, 7, "the deeper selection keeps growing")
t.eq(nested[2].mark, 14)

set("x (word)", 0, 4)
t.keys "<f11>"
t.expect_echo "No mark set in this buffer"
t.keys "<f4> ( <f11>"
t.settle()
local exchanged = t.lua "return ned.view.current():selections()"
t.eq(exchanged[1].head, 0)
t.eq(exchanged[1].mark, nil)
t.eq(exchanged[2].head, 7, "a missing primary mark allows the other cursor to exchange")
t.eq(exchanged[2].mark, 3)

set("(a) [b]", 1, 5)
t.keys "<f9>"
t.eq(heads(), "2 6", "each cursor onto its closer")

-- With no language, the failing tags call leaves the command's deletion open for rollback.
t.config [[
  ned.command.define("test.delete_then_tags", {
    doc = "Delete a byte and ask for tags.",
    run = function(cx)
      cx.buffer:delete(0, 1)
      ned.syntax.tags()
    end,
  })
  ned.keymap.set("global", "<f3>", "test.delete_then_tags")
]]
t.eq(t.lua "return ned.syntax.state()", nil)
t.keys "<f3>"
t.settle()
t.expect_echo_match "The buffer has no language"
t.expect_text("scratch", "(a) [b]")

local function selected()
  return t.lua [[
    local s = ned.view.current():selections()[1]
    return s.mark and ned.buffer.current():text(s.head, s.mark)
  ]]
end

-- A nested command sees the edit its caller just made.
t.config [[
  ned.command.define("test.select_after_insert", {
    doc = "Insert a comment and select the function.",
    run = function(cx)
      cx.buffer:insert(0, "//\n")
      ned.command.run("select.match_around", { "f" })
    end,
  })
  ned.keymap.set("global", "<f5>", "test.select_after_insert")
]]
t.open(t.file("nested.rs", "fn old() {}\n"))
t.settle()
t.lua "ned.view.current():set_selections({ 4 })"
t.keys "<f5>"
t.settle()
t.eq(selected(), "fn old() {}")

-- The syntax table can still find a comment after the grammar fails to load.
t.config [[
  ned.language.define("c", {
    inherit = "c", files = { "*.c" }, grammar = { library = "missing-c-library" },
  })
]]
t.open(t.file("fallback.c", "/* note */\n"))
t.settle()
local blocked = t.lua "return ned.syntax.state().blocked"
t.ok(blocked and blocked ~= "no grammar" and blocked ~= "too large", "the C grammar failed")
t.lua "ned.view.current():set_selections({ 4 })"
t.keys "<f4> c"
t.settle()
t.eq(selected(), "/* note */")

t.open(t.file("inside.txt", "(\nabc\n)"))
t.keys "C-x SPC <f4> ("
t.keys "C-w"
t.expect_text("inside.txt", "()")
