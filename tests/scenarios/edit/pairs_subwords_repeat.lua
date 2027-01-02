-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Pair insertion, subword motion and repeated commands work across multiple cursors.

local t = ned.test
t.area_keys()
t.config [[
  -- The keys the scenario uses.
  ned.keymap.set_many("snippet-trigger", {
    ["TAB"] = { cmd = "snippet.expand", when = "snippet.expandable" },
  })
  ned.keymap.set_many("snippet-fields", {
    ["TAB"] = "snippet.next_field",
    ["<backtab>"] = "snippet.previous_field",
    ["C-g"] = "snippet.exit",
    ["[printable]"] = { cmd = "snippet.self_insert", when = "snippet.field_typing" },
  })
  ned.keymap.set_many("auto-pairs", {
    ["[printable]"] = { cmd = "pairs.insert", when = "pairs.typed" },
    ["DEL"] = { cmd = "pairs.delete_backward", when = "pairs.between" },
    ["<backspace>"] = { cmd = "pairs.delete_backward", when = "pairs.between" },
  })
  ned.keymap.set("multiple-cursors", "C-:", "cursors.repeat_command")
  ned.keymap.set("global", "<f9>", "jump.char_timer")
  ned.keymap.set("global", "<f10>", "command.history_pick")
  ned.keymap.set("global", "<f11>", "test.mark_here")
  ned.command.define("test.mark_here", {
    doc = "Insert the text read at the cursor.",
    args = { { text = "Mark: " } },
    run = function(cx, text) ned.buffer.current():insert(ned.view.current():selections()[1].head, text) end,
  })
  ned.keymap.set("global", "<f12>", "test.forward_by")
  ned.command.define("test.forward_by", {
    doc = "Move the cursor forward by as many characters as the text read has.",
    args = { { text = "By: " } },
    run = function(cx, text)
      local v = ned.view.current()
      v:set_selections({ v:selections()[1].head + #text })
    end,
  })
]]

local function fresh(text, heads, region)
  t.lua(string.format(
    [[ local b = ned.buffer.current(); b:delete(0, b:len()); b:insert(0, %q)
       ned.view.current():set_selections(%s, { region = %q }) ]], text, heads, region or "inactive"))
end

local function head()
  return t.lua "return ned.view.current():selections()[1].head"
end

fresh("", "{ 0 }")
t.type "("
t.expect_text("scratch", "(")
t.lua [[ ned.opt.editing.auto_pairs = true ]]
fresh("", "{ 0 }")
t.type "("
t.expect_text("scratch", "()")
t.eq(head(), 1, "between the pair")
t.type "x)"
t.expect_text("scratch", "(x)")
t.eq(head(), 3, "the closer typed moves over the one there")
fresh("y", "{ 0 }")
t.type "["
t.expect_text("scratch", "[]y", "a pair before a word too")
fresh(" x)", "{ 0 }")
t.type "("
t.expect_text("scratch", "( x)", "no pair where the opener balances a closer")
fresh("((x)", "{ 3 }")
t.type ")"
t.expect_text("scratch", "((x))", "no skip where the closer typed balances an opener")
fresh("(x  )", "{ 2 }")
t.type ")"
t.eq(head(), 5, "the closer typed moves over blanks and the closer there")
fresh("abc\n\nxyz", "{ 3, 4, 5 }")
t.type ")"
t.expect_text("scratch", "abc)\n)\n)xyz", "a newly typed closer cannot swallow the preceding cursors")
t.eq(t.lua("return #ned.view.current():selections()"), 3)
t.keys "C-_"
t.expect_text("scratch", "abc\n\nxyz", "undo all three closers")
fresh("(x  ) ", "{ 2, 6 }")
t.type ")"
t.expect_text("scratch", "(x  ) )", "a pre-existing closer before the next insertion is still skipped")
t.eq(head(), 5)
fresh("  )", "{ 0, 2 }")
t.type ")"
t.expect_text("scratch", "  )", "two cursors can skip the same original closer")
t.eq(t.lua("return #ned.view.current():selections()"), 1)
fresh("()", "{ 1 }")
t.keys(t.documented_key("auto-pairs", "pairs.delete_backward"))
t.expect_text("scratch", "", "DEL between a pair deletes both")
fresh("x ()", "{ { mark = 0, head = 1 }, 3 }", "active")
t.keys "DEL"
t.expect_text("scratch", " ", "delete the selection and the empty pair together")
t.keys "C-_"
t.expect_text("scratch", "x ()", "one undo restores the selection and pair")
fresh("() x", "{ 1, { mark = 3, head = 4 } }", "active")
t.keys "<backspace>"
t.expect_text("scratch", " ", "order does not matter")
fresh("abc ()", "{ 3, 5 }")
t.keys "C-u 0 DEL"
t.expect_text("scratch", "abc ()", "zero skips deletion even inside a pair")
t.keys "C-u 2 DEL"
t.expect_text("scratch", "a)", "an explicit count deletes that many characters at each cursor")
fresh("a(())b", "{ 2, 3 }")
t.keys "DEL"
t.expect_text("scratch", "a)b", "removing the inner pair must not delete a newly exposed closer")
fresh("a(())b", "{ 3, 4 }")
t.keys "DEL"
t.expect_text("scratch", "a()b", "two cursors deleting the same closer remove it once")
fresh("a()b", "{ { head = 1, mark = 2 }, 2 }", "active")
t.keys "DEL"
t.expect_text("scratch", "ab", "the pair included the entire selection")
fresh("ab", "{ 1 }")
t.keys "DEL"
t.expect_text("scratch", "b", "elsewhere DEL deletes the character before")
fresh("ab", "{ { head = 2, mark = 0 } }", "active")
t.type "{"
t.expect_text("scratch", "{ab}", "the region is wrapped")
t.eq(head(), 1, "after the opener")
fresh("ab", "{ { head = 0, mark = 2 } }", "active")
t.type ")"
t.expect_text("scratch", "(ab)", "a closer wraps it too")
t.eq(head(), 4, "after the closer")
fresh("x 中文", "{ 2 }")
t.type "("
t.expect_text("scratch", "x ()中文", "characters of several bytes after the cursor")
t.keys "DEL"
t.expect_text("scratch", "x 中文", "DEL between them")
fresh("", "{ 0 }")
t.type "\""
t.expect_text("scratch", "\"\"")
fresh("a b", "{ 1, 3 }")
t.type "("
t.expect_text("scratch", "a() b()", "every cursor")
t.keys "C-_"
t.expect_text("scratch", "a b", "one undo step")
t.lua [[ ned.opt.editing.auto_pairs = false ]]
fresh("abc", "{ { head = 1, mark = 2 }, 2 }", "active")
t.keys "DEL"
t.expect_text("scratch", "ac", "an already deleted selection cannot take the previous character too")
t.keys "C-_"
t.expect_text("scratch", "abc")
fresh("", "{ 0 }")
t.type "("
t.expect_text("scratch", "(", "off again")

t.open(t.file("humps.c", "int fooBar = HTTPServer;\n"))
t.ok(t.screen():find("fooBar", 1, true) and t.screen():find("HTTPServer", 1, true),
  "off by default:\n" .. t.screen())
t.lua [[ ned.opt.editing.subwords = "visual" ]]
t.settle()
t.ok(t.screen():find("foo_Bar", 1, true) and t.screen():find("HTTP_Server", 1, true),
  "the humps separated:\n" .. t.screen())
t.expect_text("humps.c", "int fooBar = HTTPServer;\n")
t.lua [[ ned.view.current():set_selections({4}) ]]
t.keys "M-f"
t.eq(head(), 10, "visual separators leave the motion unchanged")
t.lua [[ ned.opt.editing.subwords = "on"; ned.view.current():set_selections({4}) ]]
t.keys "M-f"
t.eq(head(), 7, "on lands at the displayed separator")
t.lua [[ ned.opt.editing.subwords = "motion"; ned.view.current():set_selections({4}) ]]
t.settle()
t.ok(t.screen():find("fooBar", 1, true) and t.screen():find("HTTPServer", 1, true),
  "motion draws no separators:\n" .. t.screen())
t.keys "M-f"
t.eq(head(), 7, "motion stops at the hump")
t.lua [[ ned.opt.editing.subwords = "visual" ]]
t.lua [[ ned.spawn(function() ned.command.run("edit.subwords_toggle") end) ]]
t.settle()
t.eq(t.lua [[ return ned.opt.editing.subwords ]], "on", "the toggle turns on the stops")
t.ok(t.screen():find("foo_Bar", 1, true), "the separator stays on toggle:\n" .. t.screen())
t.lua [[ ned.spawn(function() ned.command.run("edit.subwords_toggle") end) ]]
t.settle()
t.eq(t.lua [[ return ned.opt.editing.subwords ]], "visual", "and off again")
t.ok(t.screen():find("foo_Bar", 1, true), "the separator still shown:\n" .. t.screen())
t.lua [[ ned.opt.editing.subwords = "visual" ]]
t.open(t.file("humps.txt", "fooBar\n"))
t.ok(t.screen():find("fooBar", 1, true), "not in a text mode:\n" .. t.screen())
t.lua [[ ned.opt.editing.subwords = "off" ]]

t.lua [[ ned.view.current():set_buffer(ned.buffer.get("scratch")) ]]
t.lua [[ ned.opt.editing.subwords = "on" ]]
fresh("fooBar HTTPServer", "{ 0 }")
local stops = {}
for _ = 1, 4 do
  t.keys "M-f"
  stops[#stops + 1] = head()
end
t.eq(table.concat(stops, " "), "3 6 11 17", "M-f stops at each hump")
stops = {}
for _ = 1, 2 do
  t.keys "M-b"
  stops[#stops + 1] = head()
end
t.eq(table.concat(stops, " "), "11 7", "M-b too")
fresh("fooBar HTTPServer", "{ 0 }")
t.keys "M-d"
t.expect_text("scratch", "Bar HTTPServer", "M-d kills a subword")
fresh("fooBarBaz", "{ 6 }")
t.keys "M-t"
t.expect_text("scratch", "fooBazBar", "M-t swaps the humps")
t.lua [[ ned.opt.editing.subwords = "off" ]]

local function toggle_subwords()
  t.lua [[ ned.spawn(function() ned.command.run("edit.subwords_toggle") end) ]]
  t.settle()
  return t.lua [[ return ned.opt.editing.subwords ]]
end
t.eq(toggle_subwords(), "motion", "motion")
t.expect_echo "Subwords motion"
fresh("fooBar", "{ 0 }")
t.keys "M-f"
t.eq(head(), 3, "M-f stops at the hump")
t.eq(toggle_subwords(), "off", "off again")
t.expect_echo "Subwords off"
fresh("fooBar", "{ 0 }")
t.keys "M-f"
t.eq(head(), 6, "M-f goes over the word")

fresh("alpha beta gamma", "{ 0 }")
t.keys "<f9> g a"
t.advance(600)
t.settle()
t.eq(head(), 11, "the one place of `ga`")
fresh("alpha beta gamma", "{ 0 }")
t.keys "<f9> x RET"
t.eq(head(), 0, "nothing matches: the cursor stays")

fresh("", "{ 0 }")
t.keys "M-:"
t.type "count = (count or 0) + 1"
t.keys "RET"
t.eq(t.lua "return count", 1)
t.keys "<f10>"
t.settle()
t.ok(t.screen():find('lua.eval_expression "count = (count or 0) + 1"', 1, true), "listed:\n" .. t.screen())
t.keys "RET"
t.eq(t.lua "return count", 2, "run again with its argument, nothing asked")

fresh("", "{ 0 }")
t.keys "<f11>"
t.type "*"
t.keys "RET"
t.expect_text("scratch", "*")
fresh("a\nb\nc", "{ 1, 3, 5 }")
t.keys "C-: y"
t.expect_text("scratch", "a*\nb*\nc*")
t.eq(#t.lua "return ned.view.current():selections()", 3, "the cursors stay")
t.keys "C-_"
t.expect_text("scratch", "a\nb\nc", "one undo step")

fresh("abcdefghij", "{ 0 }")
t.keys "<f12>"
t.type "x"
t.keys "RET"
t.eq(head(), 1)
fresh("abcdefghij", "{ 0, 7 }")
t.lua [[ ned.view.current():set_selections({ 0, 7 }, { primary = 2 }) ]]
t.keys "C-: y"
t.eq(t.lua [[
  local heads = {}
  for _, s in ipairs(ned.view.current():selections()) do heads[#heads + 1] = s.head end
  return table.concat(heads, " ")
]], "1 8", "each cursor moved by the command")

t.eq(t.lua [[ return ned.view.current():selections()[2].primary ]], true, "repeat keeps the primary cursor")
