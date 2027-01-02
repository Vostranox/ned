-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Snippet fields and mirrors follow edits across cursors and nested expansions.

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
  ned.snippet.define{ key = "sc", body = "static_cast<$1>($2)" }
  ned.snippet.define{ mode = "c", key = "fori",
    body = "for (int ${1:i} = 0; $1 < ${2:n}; ++$1) {\n\t$0\n}" }
  ned.snippet.define{ key = "ty", body = "${1|int,long|} x$0;" }
  ned.keymap.set("global", "<f9>", "complete.at_point")
]]

local function fresh(text, heads)
  t.lua(string.format(
    [[ local b = ned.buffer.current(); b:delete(0, b:len()); b:insert(0, %q)
       ned.view.current():set_selections(%s) ]], text, heads))
end

local function sels()
  local list = {}
  for _, s in ipairs(t.lua "return ned.view.current():selections()") do
    list[#list + 1] = s.mark and string.format("%d/%d", s.head, s.mark) or tostring(s.head)
  end
  return table.concat(list, " ")
end

fresh("x = sc", "{ 6 }")
t.keys(t.documented_key("snippet-trigger", "snippet.expand"))
t.expect_text("scratch", "x = static_cast<>()")
t.eq(sels(), "16", "the cursor in the first field")
t.type "int"
t.keys "TAB"
t.eq(sels(), "21", "the second field")
t.type "y"
t.keys "TAB"
t.expect_text("scratch", "x = static_cast<int>(y)")
t.eq(sels(), "23", "past the last field: the snippet's end, and it is over")
t.keys "TAB"
t.ok(not t.buffer("scratch"):find("static_cast<int>(y)static", 1, true), "no key: no expansion")

fresh("sc", "{ 2 }")
t.keys "TAB"
t.expect_text("scratch", "static_cast<>()")
t.keys "C-_"
t.expect_text("scratch", "sc")

fresh("basc", "{ 4 }")
t.keys "TAB"
t.eq(t.buffer("scratch"), "    basc", "a key inside a word is no key: TAB indents as it does without snippets")

fresh("a sc\nb sc", "{ 4, 9 }")
t.keys "TAB"
t.expect_text("scratch", "a static_cast<>()\nb static_cast<>()")
t.type "T"
t.keys "TAB"
t.type "v"
t.expect_text("scratch", "a static_cast<T>(v)\nb static_cast<T>(v)")
t.keys "C-g"
t.eq(t.lua "return #ned.view.current():selections()", 2, "C-g ends the snippets, the cursors staying")

t.open(t.file("loop.c", ""))
t.keys "f o r i TAB"
t.expect_text("loop.c", "for (int i = 0; i < n; ++i) {\n\t\n}")
t.eq(sels(), "10/9", "the first field's default is selected")
t.type "k"
t.expect_text("loop.c", "for (int k = 0; k < n; ++k) {\n\t\n}")
t.keys "TAB"
t.type "10"
t.keys "<backtab>"
t.eq(sels(), "10/9", "back in the first field")
t.keys "TAB TAB"
t.expect_text("loop.c", "for (int k = 0; k < 10; ++k) {\n\t\n}")
t.eq(t.lua "return ned.view.current():selections()[1].head", 32, "`$0` inside the braces")

t.eq(#t.lua "return ned.snippet.list()", 3, "C has all three")
t.lua [[ ned.view.current():set_buffer(ned.buffer.get("scratch")) ]]
t.eq(#t.lua "return ned.snippet.list()", 2, "scratch has the two of every mode")

fresh("ty", "{ 2 }")
t.keys "TAB"
t.settle()
t.ok(t.screen():find("Choose   int   long", 1, true), "the choices are asked:\n" .. t.screen())
t.type "long"
t.keys "RET"
t.expect_text("scratch", "long x;")
t.keys "C-g"

-- A pending choice belongs to the original cursors and the unedited fields.
for _, case in ipairs {
  { [[choice_owner.buffer:insert(2, "keep")]], "\nikeepnt x;\nint x;" },
  { [[choice_owner:set_selections({11})]], "\nint x;\nint x;" },
  -- Choices apply from the end. Protecting the first field must spare the second.
  { [[choice_owner.buffer:set_span(1, 4, {read_only=true})]], "\nint x;\nint x;", "Text is read-only" },
  { [[choice_owner.buffer:insert(0, "use x;\n")]], "use x;\n\nlong x;\nlong x;" },
} do
  fresh("\nty\nty", "{3, 6}, {primary=2}")
  t.lua [[ _G.choice_owner = ned.view.current() ]]
  t.keys "TAB"
  t.settle()
  t.ok(t.screen():find("Choose", 1, true), t.screen())
  t.lua(case[1])
  t.type "long"
  t.keys "RET"
  t.settle()
  t.expect_text("scratch", case[2])
  if case[3] then
    t.expect_echo(case[3])
    t.lua [[ choice_owner.buffer:clear_spans(1, 4, {"read_only"}) ]]
  end
  t.keys "C-g"
end

fresh("s", "{ 1 }")
t.keys "<f9>"
t.settle()
t.ok((t.buffer("completion-popup") or ""):find("sc", 1, true), "the snippet's key is listed: "
  .. tostring(t.buffer("completion-popup")))
t.keys "RET"
t.expect_text("scratch", "static_cast<>()")
t.keys "C-g"

fresh("s\ns\nkeep", "{ 1, 3, 8 }, { primary = 2 }")
t.keys "<f9>"
t.settle()
t.keys "RET"
t.expect_text("scratch", "static_cast<>()\nstatic_cast<>()\nkeep")
t.eq(sels(), "12 28 36", "both first fields and the ordinary cursor")
t.keys "T TAB v"
t.expect_text("scratch", "static_cast<T>(v)\nstatic_cast<T>(v)\nkeepTv")
t.ok(t.lua "return ned.view.current():selections()[2].primary", "the same cursor leads")
t.keys "C-g"

fresh("s", "{ 1 }")
t.lua [[
  local second = ned.window.current():split("below")
  second:select()
  ned.view.current():set_selections({1})
]]
t.keys "<f9>"
t.settle()
t.keys "RET"
t.eq(sels(), "12", "the field in the requesting window")
t.keys "C-g"
t.lua [[ ned.window.current():close() ]]

fresh("t", "{ 1 }")
t.keys "<f9>"
t.settle()
t.keys "RET l"
t.settle()
t.expect_text("scratch", "int x;")
t.ok(t.screen():find("Choose", 1, true), t.screen())
t.type "ong"
t.keys "RET"
t.expect_text("scratch", "long x;")
t.keys "C-g"
t.keys "C-_"
t.expect_text("scratch", "t")

fresh("t\nt", "{1, 3}, {primary=2}")
t.keys "<f9>"
t.settle()
t.keys "RET l o n g RET"
t.settle()
t.expect_text("scratch", "long x;\nlong x;")
t.keys "C-g C-_"
t.expect_text("scratch", "t\nt")

local dir = t.lua "return ned.dirs.config"
t.file(dir .. "/snippets/all.json", [[{
  // VS Code's snippets files are JSON with comments and trailing commas.
  "Hello": { "prefix": "hi", "body": ["hello ${1:you}", "$0"], },
}]])
t.lua [[ ned.spawn(function() ned.command.run("settings.reload") end) ]]
for _ = 1, 100 do
  t.settle()
  if #t.lua "return ned.snippet.list()" == 3 then
    break
  end
  t.proc.run("sleep", "0.02")
end
fresh("  hi", "{ 4 }")
t.keys "TAB"
t.expect_text("scratch", "  hello you\n  ")
t.keys "C-g"

t.lua [[
  ned.snippet.define{ key = "ab", body = "${1:foo}${2:bar}." }
  ned.snippet.define{ key = "gap", body = "${1:a}$2.${3:b}" }
  ned.snippet.define{ key = "adj", body = "${1:a}$2$2." }
  ned.snippet.define{ key = "rev", body = "$2$1.$2$1" }
  ned.snippet.define{ key = "tri", body = "$1$1$1" }
  ned.snippet.define{ key = "out", body = "$1" }
  ned.snippet.define{ key = "cl", body = "${1|red,blue|}" }
  ned.snippet.define{ key = "mi", body = "<${1:a}$1>" }
  ned.snippet.define{ key = "pr", body = "(${1:a}, ${2:b})" }
  ned.snippet.define{ key = "sq", body = "[$1|$2]" }
  ned.snippet.define{ key = "ca", body = "call(${1:arg})" }
  ned.snippet.define{ key = "wr", body = "${1:wrap(${2:x})} = $1" }
  ned.snippet.define{ key = "dup", body = "${1:wrap(${2:x}, $2)} = $1" }
  ned.snippet.define{ key = "chain", body = "${1:x}|${2:$1}|$2" }
  ned.snippet.define{ key = "qblock", body = "$TM_LINE_NUMBER(${1:arg})\n$1=${2:end}$0" }
  ned.snippet.define{ key = "zword", body = "[$TM_CURRENT_WORD]" }
  ned.snippet.define{ key = "zline", body = "[$TM_CURRENT_LINE]" }
  ned.snippet.define{ key = "whole", body = "[${1:$TM_SELECTED_TEXT}:$TM_CURRENT_LINE]" }
  ned.snippet.define{ key = "candidate", body = "candidate(${1:arg})$0" }
  ned.snippet.define{ key = "bare", body = "${1:x}" }
  ned.keymap.set("global", "<f8>", "snippet.insert")
]]

-- A local snippet can fill an incomplete name or reuse its entire ending.
fresh("candate\ncan\ncanOther\ncandidate", "{3, 11, 15, 24}, {primary=2}")
t.keys "<f9>"
t.settle()
t.keys "RET x TAB"
t.expect_text("scratch", "candidate(x)\ncandidate(x)\ncandidate(x)Other\ncandidate(x)")

fresh("zw\n  zwo", "{2, 8}, {primary=2}")
t.keys "<f9>"
t.settle()
t.keys "RET"
t.expect_text("scratch", "[zw]\n  [zwo]", "resolve the word at each cursor before replacement")
fresh("zword\n  zword", "{5, 13}")
t.keys "TAB"
t.expect_text("scratch", "[zword]\n  [zword]")

-- None of the three filters belongs to the original line, even on either side of point.
fresh("zl zli + z", "{2,6,10}, {primary=2}")
t.keys "<f9>"
t.settle()
t.keys "M-SPC"
t.type("ne")
t.settle()
t.expect_text("scratch", "zl ne zli ne + z ne")
t.keys "RET"
t.expect_text("scratch", "[zl zli + z] [zl zli + z] + [zl zli + z]")

fresh("qb\n   qbl\nkeep", "{2, 9, 14}, {primary=2}")
t.keys "<f9>"
t.settle()
t.keys "RET"
t.expect_text("scratch", "1(arg)\narg=end\n   2(arg)\n   arg=end\nkeep")
t.eq(sels(), "5/2 23/20 40", "both first fields and the unmatched cursor")
t.ok(t.lua "return ned.view.current():selections()[2].primary", "the same cursor leads")
t.keys "n TAB v"
t.expect_text("scratch", "1(n)\nn=v\n   2(n)\n   n=v\nkeepnv")
t.keys "C-g"

-- Two cursors in the same key. Only the primary's prefix may be replaced.
fresh("qb", "{1, 2}, {primary=1}")
t.keys "<f9>"
t.settle()
t.keys "RET"
t.expect_text("scratch", "1(arg)\narg=endb")
t.keys "C-g C-_"
t.expect_text("scratch", "qb")

for _, mode in ipairs { "popup", "inline" } do
  fresh("\n  ", "{0, 3}, {primary=2}")
  t.lua(('ned.opt.completion.auto = %q'):format(mode))
  t.type "qbl"
  t.advance(250)
  t.settle()
  t.keys "TAB"
  t.expect_text("scratch", "1(arg)\narg=end\n  2(arg)\n  arg=end")
  t.keys "C-g C-_"
  t.expect_text("scratch", "qbl\n  qbl")
  t.lua [[ ned.opt.completion.auto = "off" ]]
end

fresh("\n  ", "{0, 3}, {primary=2}")
t.keys "<f8> q b l RET"
t.settle()
t.expect_text("scratch", "1(arg)\narg=end\n  2(arg)\n  arg=end")
t.keys "n TAB v C-g"
t.expect_text("scratch", "1(n)\nn=v\n  2(n)\n  n=v")

-- Adjacent regions share the original line, but each owns its own field.
fresh("ab", "{{mark=0, head=1}, {mark=1, head=2}}, {primary=2, region='active'}")
t.keys "<f8> w h o l e RET"
t.settle()
t.expect_text("scratch", "[a:ab][b:ab]")
t.eq(sels(), "2/1 8/7", "the fields stay separate across adjoining replacements")
t.ok(t.lua "return ned.view.current():selections()[2].primary", "the second field leads")
t.keys "x"
t.expect_text("scratch", "[x:ab][x:ab]")
t.keys "C-g C-_"
t.expect_text("scratch", "[a:ab][b:ab]")
t.keys "C-_"
t.expect_text("scratch", "ab")

-- Only the snippet's literal lines need the insertion indentation. Selected
-- text can already contain blank lines, outdents and different tab widths.
t.lua [[ ned.snippet.define{key="wrapselected", body="wrap(\n${1:$TM_SELECTED_TEXT}\n) $1$0"} ]]
local selected_lines = "    x\n    y\n\nz\n\tc\n\t猫"
fresh(selected_lines, "{{mark=4, head=14}, {mark=16, head=22}}, {primary=2, region='active'}")
t.keys "<f8> w r a p s RET"
t.settle()
t.expect_text("scratch", "    wrap(\n    x\n    y\n\nz\n    ) x\n    y\n\nz\n\twrap(\n\tc\n\t猫\n\t) c\n\t猫")
t.keys "k TAB !"
t.expect_text("scratch", "    wrap(\n    k\n    ) k!\n\twrap(\n\tk\n\t) k!")
t.keys "C-_ C-_ C-_"
t.expect_text("scratch", selected_lines)

-- A selected field can end exactly where the next expansion starts.
fresh("ab", "{{mark=0, head=1}, {mark=1, head=2}}, {primary=2, region='active'}")
t.keys "<f8> c l RET"
t.settle()
t.expect_text("scratch", "redred")
t.keys "b l u e RET"
t.settle()
t.expect_text("scratch", "blueblue")
t.eq(sels(), "4/0 8/4", "the choice keeps both fields selected")
t.ok(t.lua "return ned.view.current():selections()[2].primary", "the second field still leads")
t.keys "TAB"
t.eq(sels(), "4 8", "each choice exits at its own end")

for _, case in ipairs { {"TAB", "xx", "1 2"}, {"y z TAB", "yzyz", "2 4"} } do
  fresh("ab", "{{mark=1, head=0}, {mark=2, head=1}}, {primary=1, region='active'}")
  t.keys "<f8> b a r e RET"
  t.settle()
  t.eq(sels(), "1/0 2/1", "backward regions also get separate fields")
  t.keys(case[1])
  t.expect_text("scratch", case[2])
  t.eq(sels(), case[3], "tab leaves one cursor at each exit")
end

fresh("keep sc", "{{head=4, mark=0}, 7}, {primary=2, region='inactive'}")
t.keys "TAB x"
t.expect_text("scratch", "keepx static_cast<x>()")
t.keys "C-g"
fresh("keep pr", "{{head=4, mark=0}, 7}, {primary=2, region='inactive'}")
t.keys "TAB x"
t.expect_text("scratch", "keepx (x, b)")
t.lua [[ ned.view.current():set_selections({{head=5, mark=0}, 8}, {primary=2, region="inactive"}) ]]
t.keys "TAB y"
t.expect_text("scratch", "keepxy (x, y)")
t.keys "C-g"

-- An inactive mark spanning the other cursor must not swallow its placeholder.
fresh("keep pr tail", "{{head=4, mark=12}, 7}, {primary=2, region='inactive'}")
t.keys "TAB x"
t.expect_text("scratch", "keepx (x, b) tail")
t.keys "C-g"
fresh("pr tail", "{2, {head=7, mark=0}}, {primary=1, region='inactive'}")
t.keys "TAB x"
t.expect_text("scratch", "(x, b) tailx")
t.keys "C-g"

fresh("wr", "{ 2 }")
t.keys "TAB TAB y"
t.expect_text("scratch", "wrap(y) = wrap(y)")
t.keys "<backtab> TAB"
t.eq(sels(), "6/5", "back at the child")
t.keys "TAB"
t.expect_text("scratch", "wrap(y) = wrap(y)")
t.keys "C-_"
t.expect_text("scratch", "wrap(x) = wrap(x)")

fresh("dup", "{ 3 }")
t.keys "TAB TAB"
t.type "yz"
t.expect_text("scratch", "wrap(yz, yz) = wrap(yz, yz)")
t.keys "C-g"

-- Undoing the parent replacement restores the child's tab stop and mirror.
fresh("dup\ndup", "{3, 7}, {primary=2}")
t.keys "TAB q C-_ TAB y"
t.expect_text("scratch", "wrap(y, y) = wrap(y, y)\nwrap(y, y) = wrap(y, y)")
t.keys "C-g"
fresh("dup\ndup", "{3, 7}, {primary=2}")
t.keys "TAB q C-_ C-M-_ TAB !"
t.expect_text("scratch", "q = q!\nq = q!")

fresh("chain", "{ 5 }")
t.keys "TAB"
t.expect_text("scratch", "x|x|x")
t.keys "y"
t.eq(t.buffer("scratch"), "y|y|y", "a field containing a changed copy updates its own copy")
t.keys "DEL C-g"
t.eq(t.buffer("scratch"), "||", "exiting clears both copies of the deleted text")

fresh("tri", "{ 3 }")
t.keys "TAB"
t.lua [[ ned.spawn(function() ned.command.run("undo.buffer") end) ]]
t.settle()
t.expect_text("scratch", "tri")
t.keys "TAB"
t.eq(t.buffer("scratch"), "", "the restored key expands again")
t.keys "x C-_"
t.eq(t.buffer("scratch"), "", "undo only the field edit")
t.type "xy"
t.expect_text("scratch", "xyxyxy")
t.keys "C-g"

fresh("tri", "{ 3 }")
t.keys "TAB C-SPC C-_"
t.expect_echo "Undo in region"
t.expect_text("scratch", "tri")
t.keys "C-e TAB"
t.eq(t.buffer("scratch"), "", "the restored key expands after region undo")
t.keys "C-g"

fresh("mi", "{ 2 }")
t.keys "TAB x C-SPC C-_ TAB"
t.expect_text("scratch", "<aa>")
t.eq(sels(), "4", "undoing a field in an empty region keeps the snippet live")

fresh("ty cl z", "{ 2, 5, 7 }")
t.keys "TAB"
t.settle()
t.type "long"
t.keys "RET"
t.settle()
t.type "blue"
t.keys "RET"
t.expect_text("scratch", "long x; blue z")
t.eq(t.lua "return #ned.view.current():selections()", 3, "the ordinary cursor stays")
t.keys "C-g"

-- The colour field is already pending while the type prompt is open.
for _, first in ipairs { true, false } do
  fresh("ty\ncl", "{2, 5}, {primary=2}")
  t.lua [[ _G.choice_owner = ned.view.current() ]]
  t.keys "TAB"
  t.settle()
  if first then
    t.lua [[ choice_owner.buffer:insert(8, "keep") ]]
    t.keys "l o n g RET"
  else
    t.keys "l o n g RET"
    t.settle()
    t.lua [[ choice_owner.buffer:insert(9, "keep") ]]
    t.keys "b l u e RET"
  end
  t.settle()
  t.expect_text("scratch", first and "int x;\nrkeeped" or "long x;\nrkeeped")
  t.expect_echo "Snippet fields changed while choosing"
  t.keys "C-g"
end

fresh("ab", "{ 2 }")
t.keys "TAB"
t.expect_text("scratch", "foobar.")
t.type "X"
t.keys "TAB"
t.type "Y"
t.expect_text("scratch", "XY.", "each field keeps what was typed in it")
t.keys "<backtab>"
t.eq(sels(), "1/0", "the first field holds the X alone")
t.keys "C-g"

fresh("gap", "{ 3 }")
t.keys "TAB TAB X TAB"
t.eq(sels(), "4/3", "typing into the empty second field still lets us reach b")
t.keys "C-g"

fresh("adj", "{ 3 }")
t.keys "TAB TAB x C-_"
t.expect_text("scratch", "a.")
t.keys "C-M-_ TAB"
t.eq(t.buffer("scratch"), "axx.", "redo keeps a separate range for each copy")
t.eq(sels(), "4", "the snippet still ends after the dot")

fresh("rev", "{ 3 }")
t.keys "TAB A TAB B"
t.eq(t.buffer("scratch"), "BA.BA", "empty fields and their copies keep their order in the snippet")
t.keys "C-g"

-- The final stop can share an offset with fields or mirrors on either side.
t.lua [[
  ned.snippet.define{ key = "exitgap", body = "[$1$0$2]" }
  ned.snippet.define{ key = "exitfront", body = "\\$0[$0${1:name}]" }
  ned.snippet.define{ key = "exitcopy", body = "[${1:name}$0$1]" }
]]
fresh("exitgap\nexitgap", "{7, 15}, {primary=2}")
t.keys "TAB a TAB b TAB !"
t.expect_text("scratch", "[a!b]\n[a!b]")
fresh("exitfront\nexitcopy", "{9, 18}, {primary=2}")
t.keys "TAB"
t.type "猫"
t.keys "TAB !"
t.expect_text("scratch", "$0[!猫]\n[猫!猫]")

fresh("mi mi", "{ 2, 5 }")
t.keys "TAB M-0 x"
t.expect_text("scratch", "<aa> <aa>")
t.eq(sels(), "2/1 7/6", "zero leaves both defaults selected")
t.keys "M-- x"
t.expect_echo "Negative repetition argument -1"
t.expect_text("scratch", "<aa> <aa>")
t.keys "C-u 3 3 5 5 4 4 3 3 x"
t.expect_echo "A count of 33554433 asks for more than 64 MiB of text"
t.expect_text("scratch", "<aa> <aa>")
t.eq(sels(), "2/1 7/6", "a refused count keeps the selections")
t.keys "C-u 3 x"
t.expect_text("scratch", "<xxxxxx> <xxxxxx>")
t.keys "C-g"

-- Redo restores whether a placeholder was consumed, even if the user typed its default.
for _, case in ipairs {
  { "C-_", "<xx> call(x)" },
  { "C-_ C-M-_", "<axax> call(ax)" },
} do
  fresh("mi ca", "{2, 5}")
  t.keys("TAB a " .. case[1] .. " x")
  t.expect_text("scratch", case[2])
  t.keys "C-g"
end

-- The second snippet still needs Tab when the primary cursor reaches its exit.
fresh("mi pr", "{2, 5}, {primary=1}")
t.keys "TAB TAB TAB !"
t.expect_text("scratch", "<aa>! (a, b)!")

fresh("mi", "{ 2 }")
t.keys "TAB"
t.expect_text("scratch", "<aa>")
t.type "XY"
t.expect_text("scratch", "<XYXY>")
t.eq(t.lua "return ned.view.current():selections()[1].head", 3, "the cursor after the typed text")
t.keys "C-g"

t.lua [[ ned.opt.snippet.expand_in_fields = true ]]
fresh("out", "{ 3 }")
t.keys "TAB"
t.type "sq"
t.keys "TAB"
t.type "u"
t.keys "TAB"
t.type "v"
t.expect_text("scratch", "[u|v]", "the nested snippet owns an equal span")
t.keys "C-g"
fresh("pr", "{ 2 }")
t.keys "TAB"
t.expect_text("scratch", "(a, b)")
t.type "sq"
t.keys "TAB"
t.expect_text("scratch", "([|], b)", "the key typed in the field expanded")
t.type "u"
t.keys "TAB"
t.type "v"
t.expect_text("scratch", "([u|v], b)", "TAB moved the inner snippet only")
t.eq(sels(), "5", "one cursor")
t.keys "TAB TAB"
t.type "w"
t.expect_text("scratch", "([u|v], w)", "past the inner snippet's end, the outer one's next field")
t.keys "C-g"
t.lua [[ ned.opt.snippet.expand_in_fields = false ]]
fresh("pr", "{ 2 }")
t.keys "TAB"
t.type "sq"
t.keys "TAB"
t.expect_text("scratch", "(sq, b)", "off by default: TAB goes to the next field")
t.keys "C-g"

fresh("pr", "{ 2 }")
t.keys "TAB"
t.lua [[ ned.view.current():set_selections({ 2, 5 }, { primary = 2 }) ]]
t.keys "TAB"
t.eq(sels(), "6", "the primary field determines the next stop")

fresh("sc xx", "{ 2, 5 }")
t.keys "TAB"
t.expect_text("scratch", "static_cast<>() xx")
t.type "T"
t.keys "TAB"
t.eq(sels(), "15 20", "the snippet's cursor in its next field, the other one where it was")
t.keys "C-g"

t.lua [[ ned.opt.editing.auto_pairs = true ]]
fresh("ca", "{ 2 }")
t.keys "TAB"
t.expect_text("scratch", "call(arg)")
t.type "f("
t.expect_text("scratch", "call(f())")
t.keys "C-g"
t.lua [[ ned.opt.editing.auto_pairs = false ]]

t.open(t.file("guard.txt", "qb\nqb"))
t.lua [[
  ned.buffer.current():set_span(0, 2, { read_only = true })
  ned.view.current():set_selections({2, 5}, {primary=2})
]]
t.keys "<f9>"
t.settle()
t.keys "RET"
t.expect_text("guard.txt", "qb\nqb", "one protected prefix stops the entire expansion")
t.eq(sels(), "2 5", "a refused completion leaves both cursors in place")
t.lua [[
  ned.view.current():set_selections({{mark=0, head=2}, {mark=3, head=5}}, {primary=2, region="active"})
]]
t.keys "<f8> q b l RET"
t.settle()
t.expect_echo "Text is read-only"
t.expect_text("guard.txt", "qb\nqb", "one protected region stops insertion from the list too")
t.eq(sels(), "2/0 5/3", "the regions are still selected")

t.scheme "emacs"
t.config [[
  ned.snippet.define { key = "mirror", body = "let ${1:i} = $1;$0" }
  ned.snippet.define { key = "copies", body = "let ${1:i} = $1 + $1;$0" }
  ned.snippet.define { key = "kv", body = 'data["$1"] = ${1:item}$0' }
]]
t.open(t.file("field.py", "kv"))
t.keys "C-e TAB"
t.type "count"
t.keys "C-x C-s"
t.settle()
t.expect_text("field.py", 'data["count"] = count\n')
t.keys "TAB"
t.eq(sels(), "21", "the final stop precedes the saved newline")

local retry = t.file("retry.py", "kv")
t.open(retry)
t.lua [[ ned.spawn(function() ned.command.run("file.set_encoding", { "windows-1252" }) end) ]]
t.settle()
t.keys "C-e TAB"
t.type "数"
t.keys "C-x C-s"
t.settle()
local file = assert(io.open(retry, "rb"))
t.eq(file:read("a"), "kv", "encoding failed after cleanup")
file:close()
t.expect_text("retry.py", 'data["数"] = 数')
t.lua [[ ned.spawn(function() ned.command.run("file.set_encoding", { "UTF-8" }) end) ]]
t.settle()
t.keys "C-x C-s"
t.settle()
file = assert(io.open(retry, "rb"))
t.eq(file:read("a"), 'data["数"] = 数\n', "retry writes a single line")
file:close()

t.open(t.file("literal.rs", "mirror"))
t.keys "C-e TAB i C-x C-s"
t.settle()
t.type "dx"
t.expect_text("literal.rs", "let idx = idx;\n")
t.keys "C-u 2 C-/"
t.expect_text("literal.rs", "let i = i;")
t.keys "C-M-_ y"
t.expect_text("literal.rs", "let idxy = idxy;\n")
t.keys "TAB"
t.eq(sels(), "16", "redo across cleanup keeps the final stop before the break")

t.open(t.file("mixed.rs", "copies\n"))
t.keys "C-e TAB"
t.lua [[ ned.view.current():set_selections({5,9}) ]]
t.keys "x C-/"
t.expect_text("mixed.rs", "let i = i + i;\n")
t.lua [[ ned.view.current():set_selections({5}) ]]
t.keys "s"
t.expect_text("mixed.rs", "let is = is + is;\n")

for i, case in ipairs {
  { "s C-/ y", "tmpy" },
  { "s C-/ C-M-_ y", "tmpsy" },
} do
  local name = ("selective%d.rs"):format(i)
  t.open(t.file(name, "copies\n"))
  t.keys "C-e TAB"
  t.type "tmp"
  t.keys "C-f C-f C-f C-f x"
  t.lua [[ ned.view.current():set_selections({{mark=11,head=12}}, {region="active"}) ]]
  t.keys "C-/"
  t.expect_text(name, "let tmp = tmp + tmp;\n")
  t.lua [[ ned.view.current():set_selections({7}) ]]
  t.keys(case[1])
  t.eq(t.buffer(name), ("let %s = %s + %s;\n"):format(case[2], case[2], case[2]), case[1])
end

for i, case in ipairs {
  { "C-/", "tmps" },
  { "C-/ C-M-_", "txmp" },
  { "DEL", "tmp" }, -- Typing the old spelling back keeps the copy independent.
} do
  local name = ("relink%d.rs"):format(i)
  t.open(t.file(name, "copies\n"))
  t.keys "C-e TAB"
  t.type "tmp"
  t.keys("C-f C-f C-f C-f x " .. case[1])
  t.lua [[ ned.view.current():set_selections({7}) ]]
  t.type "s"
  t.eq(t.buffer(name), "let tmps = " .. case[2] .. " + tmps;\n", case[1])
end
for i, case in ipairs {
  { "DEL", "tm" },
  { "M-DEL", "" },
  { "S-<left> S-<left> M-w <right> C-y", "tmmpp" },
} do
  local name = ("mirrors%d.rs"):format(i)
  t.open(t.file(name, "mirror\n"))
  t.keys "C-e TAB"
  t.type "tmp"
  t.keys(case[1])
  t.settle()
  t.eq(t.buffer(name), ("let %s = %s;\n"):format(case[2], case[2]), case[1])
  t.keys "C-/"
  t.eq(t.buffer(name), "let tmp = tmp;\n", "undo restores both copies")
end
t.open(t.file("default.rs", "mirror\n"))
t.keys "C-e TAB i d x"
t.eq(t.buffer("default.rs"), "let idx = idx;\n", "typing the default consumes it")
t.keys "C-/"
t.eq(t.buffer("default.rs"), "let i = i;\n")

t.open(t.file("cycle.rs", "mirror\n"))
t.keys "C-e TAB"
t.type "a"
t.lua [[ ned.kill.new("bc") ned.kill.new("d") ]]
t.keys "C-y"
t.eq(t.buffer("cycle.rs"), "let ad = ad;\n")
t.keys "M-y"
t.eq(t.buffer("cycle.rs"), "let abc = abc;\n", "cycle the paste after its mirror changed")
t.keys "C-/"
t.eq(t.buffer("cycle.rs"), "let ad = ad;\n")

for i, case in ipairs {
  { "x", "txmp" },
  { "DEL", "mp" },
  { "C-y", "tZmp" },
} do
  local name = ("direct%d.rs"):format(i)
  t.open(t.file(name, "mirror\n"))
  t.lua [[ ned.kill.new("Z") ]]
  t.keys "C-e TAB"
  t.type "tmp"
  t.keys("C-f C-f C-f C-f " .. case[1])
  local expected = "let tmp = " .. case[2] .. ";\n"
  t.eq(t.buffer(name), expected, "editing the copy with " .. case[1])
  t.keys "C-g"
  t.eq(t.buffer(name), expected, "leaving the snippet preserves the edit")
end

t.open(t.file("copies.rs", "copies\n"))
t.keys "C-e TAB"
t.type "tmp"
t.keys "C-f C-f C-f C-f x"
t.lua [[ ned.view.current():set_selections({7}) ]]
t.type "s"
t.expect_text("copies.rs", "let tmps = txmp + tmps;\n")
t.keys "C-g"

t.open(t.file("surround.rs", "mirror\n"))
t.keys "C-e TAB M-m e s ("
t.expect_text("surround.rs", "let (i) = (i);\n")
t.keys "C-/"
t.expect_text("surround.rs", "let i = i;\n")
t.keys "C-M-_"
t.expect_text("surround.rs", "let (i) = (i);\n")

-- Every field and mirror uses its own line's indentation and the file's line endings.
t.lua [[ ned.snippet.define{key="cm", body="start(\n  ${1:X}\n  $1\n)$0"} ]]
t.open(t.file("multi-crlf.txt", "\tcm\r\n    cm\r\n"))
t.lua "ned.view.current():set_selections({3,11})"
t.keys "TAB"
t.type "test"
t.keys "TAB !"
t.expect_text("multi-crlf.txt",
  "\tstart(\r\n\t  test\r\n\t  test\r\n\t)!\r\n" ..
  "    start(\r\n      test\r\n      test\r\n    )!\r\n")

-- The default is one line. A later choice adds lines to both fields and mirrors.
t.lua [[ ned.snippet.define{key="mc", body="${1|one,two\n名|}:$1$0"} ]]
t.open(t.file("choice-crlf.txt", "\tmc\r\n    mc\r\n"))
t.lua "ned.view.current():set_selections({3,11}, {primary=2})"
t.keys "TAB"
t.settle()
t.expect_text("choice-crlf.txt", "\tone:one\r\n    one:one\r\n")
t.keys "t w o RET"
t.settle()
t.expect_text("choice-crlf.txt",
  "\ttwo\r\n\t名:two\r\n\t名\r\n" ..
  "    two\r\n    名:two\r\n    名\r\n")
t.eq(sels(), "10/1 38/26", "each selection covers its own indented choice")
t.keys "C-g C-/"
t.expect_text("choice-crlf.txt", "\tmc\r\n    mc\r\n", "one undo restores both keys")

-- Adjacent expansions share a byte position, but each owns its mirrors and exit.
t.lua [[
  ned.snippet.define{key="left", body="${1:Y}=$1$0"}
  ned.snippet.define{key="::", body="${1:X}:$1$0"}
  ned.snippet.define{key="--", body="$1:$1$0"}
  ned.snippet.define{key=">>", body="${1:Y}$0"}
  ned.snippet.define{key="**", body="$1?exit$0"}
  ned.snippet.define{key="@@", body="$1=$1$1$0"}
  ned.snippet.define{key="!!", body="${1|,foo|}:$1$0"}
  ned.snippet.define{key="##", body="${1:Y}${2:A}$0"}
  ned.snippet.define{key="^^", body="${2:F}${1:T}$0"}
  ned.snippet.define{key="%%", body="${1:X}:${2:B}:$1:$2$0"}
  ned.snippet.define{key="xa", body="short"}
  ned.snippet.define{key="xab", body="long"}
]]
t.open(t.file("protected-neighbour.txt", "::::"))
t.lua "ned.view.current():set_selections({2,4}, {primary=2})"
t.keys "TAB"
t.lua "ned.buffer.current():set_span(3, 4, {read_only=true})"
t.type "猫"
t.expect_text("protected-neighbour.txt", "猫:猫X:X")
t.lua "ned.buffer.current():clear_spans(0, ned.buffer.current():len(), {'read_only'})"
t.type "z"
t.expect_text("protected-neighbour.txt", "猫z:猫zXz:Xz")

t.open(t.file("protected-copy.txt", "::\n::"))
t.lua "ned.view.current():set_selections({2,5}, {primary=2})"
t.keys "TAB"
t.lua "ned.buffer.current():set_span(2, 3, {read_only=true})"
t.keys "DEL"
t.expect_text("protected-copy.txt", ":X\n:X", "a blocked copy rolls back the other mirror writes")
t.lua "ned.buffer.current():clear_spans(0, ned.buffer.current():len(), {'read_only'})"
t.type "z"
t.expect_text("protected-copy.txt", "z:z\nz:z")

-- A paste can replace both defaults in one edit. Each has its own end,
-- including when cycling the paste replaces two touching ranges again.
for i, case in ipairs {
  { "::::", "猫:猫!猫:猫!" },
  { ">>::", "猫!猫:猫!" },
  { ">>--", "猫!猫:猫!" },
  { ">>>>", "猫!猫!" },
} do
  local name = ("paste-fields%d.txt"):format(i)
  t.open(t.file(name, case[1]))
  t.lua [[
    ned.view.current():set_selections({2,4}, {primary=2})
    ned.kill.new("猫")
    ned.kill.new("new")
  ]]
  t.keys "TAB C-y"
  t.expect_text(name, (case[2]:gsub("!", ""):gsub("猫", "new")))
  t.keys "M-y TAB !"
  t.expect_text(name, case[2])
end

-- A reverse paste leaves the second head at the first snippet's exit.
t.open(t.file("reverse-paste.txt", "::::"))
t.lua [[
  ned.view.current():set_selections({2,4}, {primary=2})
  ned.kill.new("new")
]]
t.keys "TAB C-u C-y"
t.eq(sels(), "0/3 7/10")
t.keys "TAB"
t.eq(sels(), "7 14", "both snippets keep their own exit")

-- Move to the starts with no active mark to disambiguate the shared edge.
t.open(t.file("field-starts.txt", ">>>>::"))
t.lua "ned.view.current():set_selections({2,4,6}, {primary=2})"
t.keys "TAB a b C-b C-b x TAB !"
t.expect_text("field-starts.txt", "xab!xab!xab:xab!")

-- Quoted keys and newlines also replace defaults without going through snippet.self_insert.
for i, case in ipairs {
  { "::::", "C-q n C-q e C-q w", "new:new!new:new!" },
  { ">>--", "C-q x", "x!x:x!" },
  { "::::", "RET", "\n:\n!\n:\n!" },
} do
  local name = ("replace-fields%d.txt"):format(i)
  t.open(t.file(name, case[1]))
  t.lua "ned.view.current():set_selections({2,4}, {primary=2})"
  t.keys("TAB " .. case[2] .. " TAB !")
  t.expect_text(name, case[3])
end

-- At a shared edge the primary cursor must not switch its neighbour back to field one.
for i, case in ipairs {
  { "%%##%%", "new:名:new:名!new名!new:名:new:名!" },
  { "%%^^^^", "new:名:new:名!名new!名new!" },
} do
  local name = ("three-fields%d.txt"):format(i)
  t.open(t.file(name, case[1]))
  t.lua "ned.view.current():set_selections({2,4,6}, {primary=2})"
  t.keys "TAB"
  t.type "new"
  t.keys "TAB"
  t.type "名"
  t.keys "TAB !"
  t.expect_text(name, case[2])
end
for i, case in ipairs {
  { "", "new=new!new:new!" },
  { "C-/", "Y=Y!X:X!" },
  { "C-/ C-M-_", "new=new!new:new!" },
} do
  local name = ("neighbours%d.txt"):format(i)
  t.open(t.file(name, "left::"))
  t.lua "ned.view.current():set_selections({4,6})"
  t.keys "TAB"
  t.expect_text(name, "Y=YX:X")
  t.type "new"
  t.expect_text(name, "new=newnew:new")
  if case[1] ~= "" then t.keys(case[1]) end
  t.keys "TAB !"
  t.expect_text(name, case[2])
end

t.open(t.file("skip-empty.txt", "::**"))
t.lua "ned.view.current():set_selections({2,4})"
t.keys "TAB TAB"
t.eq(sels(), "3 8", "step past both fields without typing")
t.keys "!"
t.expect_text("skip-empty.txt", "X:X!?exit!")

t.open(t.file("two-copies.txt", "@@::"))
t.lua "ned.view.current():set_selections({2,4})"
t.keys "TAB a b TAB !"
t.expect_text("two-copies.txt", "ab=abab!ab:ab!")

t.open(t.file("choice-empty.txt", "!!::"))
t.lua "ned.view.current():set_selections({2,4})"
t.keys "TAB f o o RET"
t.settle()
t.expect_text("choice-empty.txt", "foo:fooX:X")
t.eq(sels(), "3/0 8/7", "the right field excludes the copy on its left")
t.keys "n e TAB !"
t.expect_text("choice-empty.txt", "ne:ne!ne:ne!")

-- Type on either side of a shared edge, even when an empty field starts
-- at exactly the head of the preceding selection.
for i, case in ipairs {
  { ">>--", "猫α!猫α:猫α!" },
  { "----", "猫α:猫α!猫α:猫α!" },
  { "--::", "猫α:猫α!猫α:猫α!" },
  { "::--", "猫α:猫α!猫α:猫α!" },
} do
  local name = ("empty-neighbour%d.txt"):format(i)
  t.open(t.file(name, case[1]))
  t.lua "ned.view.current():set_selections({2,4}, {primary=2})"
  t.keys "TAB"
  t.eq(t.lua("return #ned.view.current():selections()"), 2)
  t.type "猫α"
  t.keys "C-/ C-M-_ TAB !"
  t.expect_text(name, case[2])
end

-- Overlapping triggers are resolved once, before any replacement moves a cursor.
for i, case in ipairs {
  { "xa::", "{3,4}", 2, "xaX:X" },
  { "xab", "{2,3}", 1, "shortb" },
  { "xab", "{2,3}", 2, "long" },
} do
  local name = ("triggers%d.txt"):format(i)
  t.open(t.file(name, case[1]))
  t.lua(("ned.view.current():set_selections(%s, {primary=%d})"):format(case[2], case[3]))
  t.keys "TAB"
  t.expect_text(name, case[4])
end

-- A picker must not insert into a new secondary region or a changed buffer.
for i, case in ipairs {
  { [[owner:set_selections({1, {mark=4, head=8}}, {region="active"})]], "a b KEEP" },
  { [[owner.buffer:insert(8, "!")]], "a b KEEP!" },
} do
  local name = ("pending-snippet%d.txt"):format(i)
  t.open(t.file(name, "a b KEEP"))
  t.lua [[
    _G.owner = ned.view.current()
    owner:set_selections({1, 3})
  ]]
  t.keys "<f8>"
  t.settle()
  t.lua(case[1])
  t.keys "b a r e RET"
  t.settle()
  t.expect_echo "The buffer changed while the edit was prepared"
  t.expect_text(name, case[2])
end
