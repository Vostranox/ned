-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: proc

-- Exported grep results support navigation and refresh while large result sets stream in.

local t = ned.test
t.area_keys()
local a_rs = t.file("a.rs", "alpha\nbeta\n")
t.file("b.rs", "gamma\ndelta\n")
local ok, err = t.config [[
  function rg_picker(source)
    ned.picker.define { name = "grep", prompt = "Rg: ", sort = "store", source = source }
  end
  function define_rg(items)
    local candidates = {}
    for i, text in ipairs(items) do
      candidates[i] = { text = text, group = text:match("^[^:]+") }
    end
    rg_picker(ned.source.static { name = "grep", category = "location", items = candidates })
  end
  define_rg { "a.rs:1:alpha", "a.rs:2:beta", "b.rs:2:delta" }
  ned.command.define("test.rg", {
    doc = "Search with the rg picker.",
    run = function() ned.picker.open("grep") end,
  })
  ned.keymap.set("global", "<f5>", "test.rg")
  ned.keymap.set("prompt", "M-a", "prompt.export")
]]
t.ok(ok, err)

local list = "grep: a"
local home, root = os.getenv("HOME") or "", a_rs:match("^(.*)/a%.rs$")
local dir = (home ~= "" and root:sub(1, #home + 1) == home .. "/") and "~" .. root:sub(#home + 1) or root
local function header(input, found)
  return ('grep "%s" in %s   %s\n'):format(input, dir, found)
end
local function current()
  return t.lua "return ned.buffer.current().name"
end

t.open "a.rs"
t.keys "<f5>"
t.type "a"
t.keys "M-a"
t.settle()
t.expect_text(list, header("a", "3 matches in 2 files") .. "a.rs:1:alpha\na.rs:2:beta\nb.rs:2:delta\n")
t.ok(not tostring(t.echo()):find("Exported", 1, true), "an export echoes nothing")
t.eq(current(), list, "the export shows, selected")
t.eq(t.lua(("return ned.buffer.get(%q).mode"):format(list)), "results")
t.eq(t.lua(("return ned.list.items(ned.buffer.get(%q)):count()"):format(list)), 3, "an item per row")
local first_row = #header("a", "3 matches in 2 files")
t.eq(t.lua "return ned.view.current():selections()[1].head", first_row, "point on the first row")

t.keys "M-g n"
t.eq(current(), "a.rs")
t.eq(t.lua "return ned.view.current():selections()[1].head", 0)
t.keys "M-g n M-g n"
t.eq(current(), "b.rs", "the walk opens the file of the third row")
t.eq(t.lua "return ned.view.current():selections()[1].head", 6)

local function selected_row()
  return t.lua [[
    local w = ned.view.current()
    return w.buffer:text():sub(w:selections()[1].head + 1):match("^[^\n]*")
  ]]
end

t.lua [[
  for _, w in ipairs(ned.window.list()) do
    if w.buffer.name == "grep: a" then
      w:select()
      local pos = assert(w.buffer:text():find("a.rs:2:beta", 1, true))
      w:set_selections({pos - 1})
    end
  end
]]
t.eq(selected_row(), "a.rs:2:beta", "the selected match before refresh")
t.keys "M-x list.refine RET"
t.settle()
t.expect_text(list, header("a", "1 match in 1 file") .. "a.rs:2:beta\n")
t.eq(t.lua "return ned.list.items(ned.buffer.current()):count()", 1)
t.eq(selected_row(), "a.rs:2:beta", "narrowing keeps point on the chosen match")
t.keys "M-x list.preview RET"
t.settle()
t.eq(t.lua [[
  for _, v in ipairs(ned.view.list()) do
    if v.buffer.name == "a.rs" then return v:selections()[1].head end
  end
]], 6, "the remaining row still visits its target")

local search = t.proc.script(t.file("search", [[#!/bin/sh
printf 'b.rs:1:gamma\n'
while [ -f search.hold ]; do sleep 0.02; done
printf 'a.rs:2:beta\n'
]]))
t.lua(([[
  rg_picker(ned.source.process { name = "grep", category = "location", command = { %q } })
]]):format(search))
local hold = t.file("search.hold", "")
t.keys "g"
local deadline = os.time() + 20
local first
repeat
  t.settle()
  first = t.buffer(list):find("\nb.rs:1:gamma\n$")
until first or os.time() >= deadline
local waiting = selected_row()
assert(os.remove(hold))
t.ok(first, "the first match arrived while the search was running")
t.eq(waiting, "b.rs:1:gamma", "point waits on the first match")
t.ok(t.proc.wait_idle(20000), "the search finished")
t.settle()
t.expect_text(list, header("a", "2 matches in 2 files") .. "b.rs:1:gamma\na.rs:2:beta\n")
t.eq(selected_row(), "a.rs:2:beta", "refresh keeps the selected match")

local function select_window_of(name)
  t.lua(([[
    for _, w in ipairs(ned.window.list()) do
      if w.buffer.name == %q then w:select() end
    end
  ]]):format(name))
end
t.lua [[define_rg { "a.rs:1:alpha" }]]
t.keys "<f5>"
t.type "alpha"
t.keys "M-a"
t.settle()
t.expect_text("grep: alpha", header("alpha", "1 match in 1 file") .. "a.rs:1:alpha\n")
t.lua [[define_rg { "b.rs:1:gamma", "a.rs:2:beta" }]]
t.lua [[ned.window.current():set_buffer(ned.buffer.get("grep: a"))]]
t.keys "g"
t.settle()
select_window_of "b.rs"
t.lua [[ned.window.current():set_buffer(ned.buffer.get("a.rs"))]]
t.keys "M-g n"
t.eq(current(), "b.rs", "M-g n walks the list g refreshed, not the newer export")
select_window_of(list)

t.lua [[define_rg { "gone.rs:1:alpha" }]]
t.keys "g"
t.settle()
t.keys "M-g n"
t.expect_echo_match "Cannot find file .*gone%.rs"
t.eq(t.lua "return ned.buffer.get('gone.rs') == nil", true)

t.lua [[define_rg { "b.rs:1:gamma", "a.rs:2:beta" }]]
t.keys "<f5>"
t.type "a"
t.keys "M-a"
t.settle()
t.expect_text(list, header("a", "2 matches in 2 files") .. "b.rs:1:gamma\na.rs:2:beta\n")
t.keys "M-a"
t.expect_echo "Editing the list: C-c C-c commits, C-c C-k aborts"
t.keys "<f5>"
t.type "a"
t.keys "M-a"
t.settle()
t.expect_text(list .. "<2>", header("a", "2 matches in 2 files") .. "b.rs:1:gamma\na.rs:2:beta\n")
t.ok(t.lua(("return ned.buffer.get(%q) ~= nil"):format(list)), "the edited export stays")

t.lua [[
  local first = ned.buffer.get("grep: a")
  first.name = "saved results"
  ned.buffer.current().name = "grep: a"
  ned.window.current():set_buffer(first)
  ned.view.current():set_selections({ assert(first:text():find("gamma", 1, true)) - 1 })
]]
t.type "pending "
local pending = t.buffer("saved results")
t.ok(pending:find("pending gamma", 1, true), pending)
t.lua [[
  ned.window.current():set_buffer(ned.buffer.get("grep: a"))
  define_rg { "a.rs:1:alpha" }
]]
t.keys "g"
t.settle()
t.expect_text("saved results", pending)
t.expect_text(list, header("a", "1 match in 1 file") .. "a.rs:1:alpha\n")

t.lua [[define_rg { "a.rs:1:// make: Entering directory '/nonexistent/zz'", "b.rs:2:delta" }]]
t.keys "<f5>"
t.type ".rs:"
t.keys "M-a"
t.settle()
t.keys "M-g n M-g n"
t.eq(current(), "b.rs", "the second row still leads into b.rs")
t.eq(t.lua "return ned.view.current():selections()[1].head", 6)
t.lua [[ned.window.current():set_buffer(ned.buffer.get("a.rs"))]]

t.lua [[
  ned.opt.compile.max_line_columns = 20
  ned.opt.compile.max_buffer_bytes = 4096
  local rows = { "long.rs:1:" .. ("x"):rep(500) }
  for i = 2, 2000 do rows[i] = ("long.rs:%d:row %d"):format(i, i) end
  define_rg(rows)
]]
t.keys "<f5>"
t.type "long"
t.keys "M-a"
t.settle()
local long = "grep: long"
t.eq(t.lua(("return ned.list.items(ned.buffer.get(%q)):count()"):format(long)), 2000, "every row is kept")
t.ok(t.buffer(long):find("\nlong.rs:1:" .. ("x"):rep(500) .. "\n", 1, true))
t.eq(t.lua(([[
  local hidden = 0
  for _, d in ipairs(ned.decor.namespace("compile"):get(ned.buffer.get(%q))) do
    if d.kind == "conceal" then hidden = hidden + 1 end
  end
  return hidden
]]):format(long)), 0, "no row is cut")
t.lua [[
  ned.opt.compile.max_line_columns = 400
  ned.opt.compile.max_buffer_bytes = 32 * 1024 * 1024
]]

t.lua [[
  local rows = {}
  for i = 1, 20000 do rows[i] = ("big.rs:%d:line %d"):format(i, i) end
  define_rg(rows)
]]
local stalls = t.lua "return ned.perf.report().core.stall_count"
t.keys "<f5>"
t.type "line"
t.keys "M-a"
t.settle()
t.eq(t.lua [[return ned.list.items(ned.buffer.get("grep: line")):count()]], 20000)
t.eq(t.buffer("grep: line"):find(header("line", "20000 matches in 1 file"), 1, true), 1, "the summary counts every batch")
t.eq(t.lua "return ned.perf.report().core.stall_count", stalls, "no update of the export stalled")

t.lua [[ned.list.show(ned.list.create { name = "grep", mode = "results", text = "a.rs:1:alpha\n" }, "here")]]
t.keys "g"
t.expect_echo "This buffer cannot be refreshed"

t.lua [[
  define_rg {
    "lisp/adh-keybinds.el:53:  \"C-sa\" #'kill-ring-save",
    "lisp/adh-keybinds.el:135:  \"C-l\" #'kill-ring-save",
    "lisp/adh-keybinds.el:313:    '(\"l\" . clipboard-kill-ring-save)",
    "examples/adh-keybinds-qwerty.el:219:    '(\"y\" . clipboard-kill-ring-save)",
    "examples/adh-keybindings.el:57:    '(\"w\" . clipboard-kill-ring-save)",
  }
  ned.view.current():set_buffer(ned.buffer.create { name = "in-root", dir = "/" })
]]
t.keys "<f5>"
t.type "kill-ring"
t.keys "M-a"
t.settle()
local user = t.buffer("grep: kill-ring")
t.ok(user:find('^grep "kill%-ring" in /   5 matches in 3 files\nlisp/adh%-keybinds%.el:53:  "C%-sa"'), user)
t.expect_screen "export_popup"
