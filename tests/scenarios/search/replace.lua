-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Query replacement follows the casing vectors in tests/data/oracles/regex/flavor/isearch_qr.txt and
-- tracks edits while a question is open.

local t = ned.test
t.area_keys()
t.config [[
  ned.keymap.set("search", "M-t", "isearch.query_replace")
  ned.keymap.set("global", "<f6>", "replace.regexp")
  ned.keymap.set("global", "<f7>", "search.in_region")
  ned.keymap.set("search", "<f7>", "search.in_region")
  ned.opt.regex.syntax = "emacs"
]]

local function set_text(text)
  t.lua(([[
    local b = ned.buffer.current()
    b:delete(0, b:len())
    b:insert(0, %q)
    ned.view.current():set_selections({ 0 })
  ]]):format(text))
end

local function point()
  return t.lua "return ned.window.current():selections()[1].head"
end

local function reports()
  local _, n = (t.buffer("Messages") or ""):gsub("Replaced %d+ occurrence", "")
  return n
end

local function expect_prompt(label)
  local shown = label:gsub("%s+$", ""):gsub(":$", "")
  t.ok(t.screen():find(shown, 1, true), "the prompt " .. label)
end

local BUFFER = "Foo foo FOO fOO foo_bar foobar\n(defun buffer-name ()\n  (let ((buf (current-buffer)))\n"
  .. "    buf))\nmake-string make_string MAKE STRING\nfoo  x  bar | foo\nbar\n"
local TAIL = "(defun buffer-name ()\n  (let ((buf (current-buffer)))\n    buf))\n"
local vectors = {
  { "foo", "bar", false, "Bar bar BAR bar bar_bar barbar\n" .. TAIL
    .. "make-string make_string MAKE STRING\nbar  x  bar | bar\nbar\n" },
  { "foo", [[x\&y]], true, "XFooy xfooy XFOOY xfOOy xfooy_bar xfooybar\n" .. TAIL
    .. "make-string make_string MAKE STRING\nxfooy  x  bar | xfooy\nbar\n" },
}
for _, v in ipairs(vectors) do
  local from, to, regexp, want = v[1], v[2], v[3], v[4]
  set_text(BUFFER)
  t.keys(regexp and "C-M-%" or "M-%")
  t.type(from)
  t.keys "RET"
  t.type(to)
  t.keys "RET !"
  t.expect_text("scratch", want)
  t.expect_echo_match "^Replaced %d+ occurrence"
end

set_text "a a a a\n"
t.keys "M-%"
expect_prompt "Query replace (default foo → x\\&y): "
t.type "a"
t.keys "RET"
expect_prompt "Query replace a with: "
t.type "b"
t.keys "RET"
expect_prompt "Query replacing a with b: (? for help) "
t.eq(point(), 1, "point at the end of the match")
t.keys "y n , y q"
t.expect_text("scratch", "b a b a\n")
t.expect_echo "Replaced 2 occurrences"

set_text "a a a a\n"
t.keys "M-% RET"
expect_prompt "Query replacing a with b: (? for help) "
t.keys "y y u"
t.expect_text("scratch", "b a a a\n")
t.eq(point(), 3, "back at the match the undo gave back")
t.keys "."
t.expect_text("scratch", "b b a a\n")
t.expect_echo "Replaced 2 occurrences"

set_text "a a a a\n"
t.keys "M-% RET y n ^ y q"
t.expect_text("scratch", "b b a a\n")
set_text "a a a a\n"
t.keys "M-% RET y y U"
t.expect_text("scratch", "a a a a\n")
expect_prompt "Undid 2 replacements"
t.expect_messages "Undid 2 replacements"
t.keys "?"
expect_prompt "y replace  n skip  ! all"
t.keys "u"
expect_prompt "Nothing to undo"
t.keys "q"
t.expect_echo "Replaced 0 occurrences"

set_text "a a a a\n"
t.lua [[ned.view.current():set_selections({ { head = 5, mark = 2 } }, { region = "active" })]]
t.keys "M-%"
expect_prompt "Query replace in region (default a → b): "
t.keys "RET !"
t.expect_text("scratch", "a b b a\n")

set_text "x a a a\n"
t.keys "C-s a M-t"
expect_prompt "Query replace a with: "
t.type "c"
t.keys "RET"
t.eq(point(), 3)
t.keys "n !"
t.expect_text("scratch", "x a c c\n")

set_text "a a\n"
local before = reports()
t.keys "M-% RET C-f"
t.settle()
t.expect_text("scratch", "a a\n")
t.eq(point(), 2, "C-f ran from the match's end")
t.eq(reports(), before, "no report after a key given back")

t.keys "M-% RET C-g"
t.settle()
t.eq(reports(), before, "no report after C-g")

set_text "a a\n"
t.keys "M-%"
t.type "a"
t.keys "RET"
t.type "aa"
t.keys "RET y ^ y"
t.eq(point(), 4, "at the end of the second a: the aa was passed")
t.keys "q"
t.expect_text("scratch", "aa a\n")
t.expect_echo "Replaced 1 occurrence"

set_text "Foo foo\n"
t.keys "M-%"
t.type "foo"
t.keys "RET"
t.type "bar"
t.keys "RET"
expect_prompt "Query replacing foo with Bar: (? for help) "
t.keys "n"
expect_prompt "Query replacing foo with bar: (? for help) "
t.keys "q"

set_text "Foo a a a\nxyz\n"
t.keys "M-%"
t.type "a"
t.keys "RET"
t.type "bcd"
t.keys "RET !"
t.expect_text("scratch", "Foo bcd bcd bcd\nxyz\n")
t.eq(point(), 15, "after the last replacement")

set_text "a a a\n"
t.keys "M-%"
t.type "a"
t.keys "RET"
t.type "b"
t.keys "RET y e"
t.ok(t.screen():find("\nb [^\n]* Edit replacement string"), "the prompt Edit replacement string: b")
t.keys "DEL"
t.type "c"
t.keys "RET"
expect_prompt "Query replacing a with b: (? for help) "
t.keys "!"
t.expect_text("scratch", "b c b\n")

set_text "FOO foo foo\n"
t.keys "M-% f o o RET x RET , E DEL z RET !"
t.expect_text("scratch", "z x x\n")

set_text "a a"
t.keys "M-% a RET b RET , e DEL c RET u"
t.expect_text("scratch", "a a")
t.keys "q"
t.expect_echo "Replaced 0 occurrences"

-- The second replacement changes the first match's lookahead and capture.
t.lua [[ ned.opt.regex.syntax = "python" ]]
set_text "xy y"
t.keys "C-M-%"
t.type "x(?=(y))|y"
t.keys "RET z RET y y ^ ^ e DEL"
t.type [[<\1>]]
t.keys "RET !"
t.expect_text("scratch", "<y>z z")
t.expect_echo "Replaced 3 occurrences"
t.lua [[ ned.opt.regex.syntax = "emacs" ]]

set_text "a a a"
t.keys "C-M-% a RET"
t.type [[x\#]]
t.keys "RET y y ^ ^ e RET !"
t.expect_text("scratch", "x0 x1 x2")
t.expect_echo "Replaced 3 occurrences"

set_text "a a"
t.keys "C-M-% a RET b RET , e DEL"
t.type [[\,(error("failed edit"))]]
t.keys "RET"
t.settle()
t.expect_text("scratch", "b a")
t.expect_echo_match "failed edit"

set_text "task → done\ntask\n"
t.keys "M-x replace.regexp RET"
t.type "task → done"
t.keys "RET"
t.expect_text("scratch", "task → done\ntask\n")
t.keys "x RET"
t.expect_text("scratch", "x\ntask\n")

set_text "ab\ncd\n"
t.keys "M-%"
t.type "a"
t.keys "RET"
t.type "z"
t.keys "RET C-f C-a"
t.settle()
t.eq(point(), 0, "C-f ran, then C-a")
t.expect_text("scratch", "ab\ncd\n")

set_text "one a two a\n"
t.keys "M-%"
t.type "a"
t.keys "RET"
t.type "b"
t.keys "RET"
t.lua [[ned.buffer.get("scratch"):insert(0, "zz")]]
t.keys "y q"
t.expect_text("scratch", "zzone b two a\n")
set_text "one a two a\n"
t.keys "M-% RET"
t.lua [[ned.buffer.get("scratch"):delete(4, 5)]]
t.keys "y"
t.expect_text("scratch", "one  two a\n")
expect_prompt "Query replacing a with b: (? for help) "
t.eq(point(), 10, "asked about the next match")
t.keys "y"
t.expect_text("scratch", "one  two b\n")
set_text "a a\n"
t.keys "M-% RET y"
t.lua [[ned.buffer.get("scratch"):insert(0, "XYZ ")]]
t.keys "u"
t.expect_text("scratch", "XYZ a a\n")
t.keys "q"

set_text("a a")
t.keys "M-% a RET b RET"
t.lua [[ ned.buffer.get("scratch"):delete(0,1) ]]
t.keys "q"
t.settle()
t.ok(not t.screen():find("Query replacing",1,true),t.screen())
t.expect_text("scratch"," a")

set_text(" foo ")
t.keys "C-M-%"
t.type [[\bfoo\b]]
t.keys "RET b RET"
t.lua [[ ned.buffer.get("scratch"):insert(1,"z") ]]
t.keys "y"
t.settle()
t.expect_text("scratch"," zfoo ")

set_text("abcd")
t.lua [[ ned.window.current():set_selections({{mark=0,head=2}}, {region="active"}) ]]
t.keys "C-M-%"
t.type [[a\w*]]
t.keys "RET x RET !"
t.settle()
t.expect_text("scratch","xcd")

set_text("foo")
t.keys "C-M-% f o o RET"
t.type [[\,(1+2)]]
t.keys "RET"
t.settle()
t.ok(t.screen():find("1+2",1,true),t.screen())
t.keys "q"

set_text("one")
t.lua [[original = ned.window.current()]]
t.keys "C-s o n e M-t"
t.lua [[original:set_buffer(ned.buffer.create {name="another", text="one"})]]
t.keys "z RET"
t.settle()
t.expect_echo "The buffer changed while the edit was prepared"
t.expect_text("another", "one")
t.lua [[original:set_buffer(ned.buffer.get("scratch"))]]

set_text("one one")
t.keys "C-s o n e C-s M-t"
t.lua [[original.buffer:insert(0, "one ")]]
t.keys "z RET"
expect_prompt "Query replacing one with z"
t.eq(point(), 11)
t.keys "!"
t.expect_text("scratch", "one one z")

-- Changing the default during a prompt affects only the next replacement.
set_text("one one one")
t.keys "C-s o n e C-s M-t"
t.lua [[ ned.opt.search.replace_whole_buffer = true ]]
t.keys "z RET !"
t.expect_text("scratch", "one z z")
set_text("one one one")
t.keys "C-s o n e C-s M-t z RET !"
t.expect_text("scratch", "z z z")
t.lua [[ ned.opt.search.replace_whole_buffer = false ]]

-- An empty primary must not widen a replacement to the rest of the buffer.
-- Keep the same scope when switching from ordinary search to region search.
local function mixed(primary, region)
  set_text("a a a")
  t.lua(([[
    ned.view.current():set_selections({{head=0,mark=0}, {head=2,mark=3}, {head=5,mark=4}},
      {region=%q, primary=%d})
  ]]):format(region or "active", primary))
end
for _, keys in ipairs {
  "<f6> a RET x RET", "M-% a RET x RET !", "C-M-% a RET x RET !",
  "<f7> a M-t x RET !", "C-s <f7> a M-t x RET !",
} do
  for primary = 1, 3 do
    mixed(primary)
    t.keys(keys)
    t.settle()
    t.eq(t.buffer("scratch"), primary == 3 and "a a x" or "a x a", keys .. " primary " .. primary)
  end
end
mixed(1, "inactive")
t.keys "<f6> a RET x RET"
t.settle()
t.expect_text("scratch", "x x x")
mixed(1)
t.lua [[ ned.opt.search.replace_whole_buffer = true ]]
t.keys "<f6> a RET x RET"
t.settle()
t.expect_text("scratch", "x x x")
t.lua [[ ned.opt.search.replace_whole_buffer = false ]]

-- The change log keeps 256 commits. Once the start is lost, do not guess at its position.
set_text("one")
t.keys "C-s o n e M-t"
for _ = 1, 257 do t.lua [[original.buffer:insert(0, "x")]] end
t.keys "z RET"
t.settle()
t.expect_echo "The buffer changed while the edit was prepared"
t.expect_text("scratch", string.rep("x", 257) .. "one")

for _, answer in ipairs { "y", "!" } do
  set_text("ab")
  t.lua [[
    expression_text = nil
    function change_before_match()
      local b = ned.buffer.get("scratch")
      if b:len() == 2 then b:insert(0, "X") end
      expression_text = b:text()
      return "Q"
    end
  ]]
  t.keys "C-M-% b RET"
  t.type [[\,(change_before_match())]]
  t.keys("RET " .. answer)
  t.settle()
  t.eq(t.lua "return expression_text", "Xab", "the expression changed its own source")
  t.expect_echo "The buffer changed while the edit was prepared"
  t.eq(t.buffer("scratch"), "ab", "the failed command rolls back its open edit")
end

set_text("one one")
t.keys "M-% o n e RET t w o RET"
t.lua [[ned.buffer.get("scratch"):set_span(4, 7, {read_only=true})]]
t.keys "!"
t.settle()
t.expect_text("scratch", "one one")

t.lua [[ ned.tab.new { buffer = ned.buffer.create { name = "other", text = "one one" } } ]]
t.keys "M-% o n e RET t w o RET"
expect_prompt "Query replacing one with two"
t.lua [[ ned.tab.select(1) ]]
t.keys "!"
t.settle()
t.expect_text("other", "one one")
t.expect_text("scratch", "one one")
