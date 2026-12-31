-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Editing exported grep rows updates matching lines in each file and flags stale results.

local t = ned.test
t.area_keys()
local a = t.file("a.rs", "alpha\nbeta\n")
local b = t.file("b.rs", "gamma\ndelta\n")
local ok, err = t.config [[
  local rows = { "a.rs:1:alpha", "a.rs:2:beta", "b.rs:1:gamma", "b.rs:2:delta", "b.rs:2:delta" }
  local candidates = {}
  for i, text in ipairs(rows) do
    candidates[i] = { text = text, group = text:match("^[^:]+") }
  end
  ned.picker.define {
    name = "grep", prompt = "Rg: ", sort = "store",
    source = ned.source.static { name = "grep", category = "location", items = candidates },
  }
  ned.command.define("test.rg", {
    doc = "Search with the rg picker.",
    run = function() ned.picker.open("grep") end,
  })
  ned.keymap.set("global", "<f5>", "test.rg")
  ned.keymap.set("global", "<f9>", "undo.undo")
  ned.keymap.set("global", "<f10>", "undo.redo")
  ned.keymap.set("prompt", "M-a", "prompt.export")
]]
t.ok(ok, err)

local list = "grep: s"
local home, root = os.getenv("HOME") or "", a:match("^(.*)/a%.rs$")
local dir = (home ~= "" and root:sub(1, #home + 1) == home .. "/") and "~" .. root:sub(#home + 1) or root
local header = ('grep "s" in %s   5 matches in 2 files\n'):format(dir)

local function select_window_of(name)
  t.lua(([[
    for _, w in ipairs(ned.window.list()) do
      if w.buffer.name == %q then w:select() end
    end
  ]]):format(name))
end

local function before(needle, nth)
  t.lua(([[
    local text, at = ned.buffer.current():text(), 0
    for _ = 1, %d do at = text:find(%q, at + 1, true) end
    ned.view.current():set_selections({ at - 1 })
  ]]):format(nth or 1, needle))
end

local function modified(name)
  return t.lua(("return ned.buffer.get(%q).modified"):format(name))
end

local function on_disk(path)
  local read_ok, read_err = t.config(([[local f = io.open(%q, "rb"); on_disk = f:read("a"); f:close()]]):format(path))
  t.ok(read_ok, read_err)
  return t.lua "return on_disk"
end

t.open "a.rs"
t.keys "<f5>"
t.type "s"
t.keys "M-a"
t.settle()
local rows = "a.rs:1:alpha\na.rs:2:beta\nb.rs:1:gamma\nb.rs:2:delta\nb.rs:2:delta\n"
t.expect_text(list, header .. rows)

t.keys "M-a"
t.expect_echo "Editing the list: C-c C-c commits, C-c C-k aborts"
before "beta"
t.type "X"
t.expect_text(list, header .. "a.rs:1:alpha\na.rs:2:Xbeta\nb.rs:1:gamma\nb.rs:2:delta\nb.rs:2:delta\n")
t.keys "C-c C-k"
t.expect_echo "Edits abandoned"
t.expect_text(list, header .. rows)
t.expect_text("a.rs", "alpha\nbeta\n")
t.eq(t.lua "return ned.buffer.get('b.rs') == nil", true, "an abort opens no file")

t.keys "M-a"
before "a.rs:1"
t.keys "M-% a RET z RET y !"
t.settle()
t.expect_text(list, header .. "a.rs:1:zlphz\na.rs:2:betz\nb.rs:1:gzmmz\nb.rs:2:deltz\nb.rs:2:deltz\n")
t.keys "C-c C-k"
t.settle()
t.expect_text(list, header .. rows)

t.keys "M-a"
before "a.rs:1"
t.type "Z"
t.expect_text(list, header .. rows)

before "alpha"
t.type "X"
before "beta"
t.type "X"
before "gamma"
t.type "X"
before("delta", 1)
t.type "X"
before("delta", 2)
t.type "Y"
t.keys "C-c C-c"
t.settle()
t.expect_echo "Applied 4 edits, 1 refused"
t.expect_messages "b.rs:2: another row changes this line"
t.expect_text("a.rs", "Xalpha\nXbeta\n")
t.eq(modified "a.rs", false, "a.rs was saved")
t.eq(t.lua "return ned.buffer.get('b.rs') == nil", true, "b.rs, opened for the commit, is closed once saved")
t.eq(on_disk(a), "Xalpha\nXbeta\n")
t.eq(on_disk(b), "Xgamma\nXdelta\n")
local marks = t.lua(([[
  local marks = ned.decor.namespace("list-edit"):get(ned.buffer.get(%q))
  local text = ned.buffer.get(%q):text()
  return #marks .. " " .. text:sub(marks[1].from + 1, marks[1].to)
]]):format(list, list))
t.eq(marks, "1 Ydelta", "the refused row is marked")

select_window_of "a.rs"
t.keys "<f9>"
t.expect_text("a.rs", "alpha\nbeta\n")
t.keys "<f10>"
t.expect_text("a.rs", "Xalpha\nXbeta\n")

select_window_of(list)
local committed = t.buffer(list)
t.keys "M-a"
before "Xgamma"
t.type "QR"
t.keys "<f9>"
t.expect_text(list, committed)
t.keys "<f9> <f9>"
t.expect_text(list, committed)
t.keys "C-c C-k"

select_window_of(list)
t.keys "M-a"
before "Xbeta"
t.type "Y"
before "Xalpha"
t.type "W"
t.lua [[ned.buffer.get("a.rs"):insert(7, "Q")]]
t.keys "C-x C-s"
t.settle()
t.expect_echo "Applied 1 edits, 1 refused"
t.expect_messages "a.rs:2: the line changed since the search"
t.expect_text("a.rs", "WXalpha\nQXbeta\n")
t.eq(t.lua(([[
  local marks = ned.decor.namespace("list-edit"):get(ned.buffer.get(%q))
  local text = ned.buffer.get(%q):text()
  return #marks .. " " .. text:sub(marks[1].from + 1, marks[1].to)
]]):format(list, list)), "1 YXbeta")

t.eq(modified "a.rs", false, "a.rs was saved, the change made outside the list too")

t.lua [[ned.opt.grep.auto_save = false]]
t.keys "M-a"
before "WXalpha"
t.type "V"
t.keys "C-c C-c"
t.settle()
t.expect_echo "Applied 1 edits"
t.expect_text("a.rs", "VWXalpha\nQXbeta\n")
t.eq(modified "a.rs", true, "a.rs was not saved")

t.lua [[
  local candidates = {}
  for i = 1, 20000 do
    candidates[i] = { text = ("big.rs:%d:line %d"):format(i, i), group = "big.rs" }
  end
  ned.picker.define {
    name = "grep", prompt = "Rg: ", sort = "store",
    source = ned.source.static { name = "grep", category = "location", items = candidates },
  }
]]
t.keys "<f5>"
t.type "line"
t.keys "M-a"
t.settle()
local big = "grep: line"
t.eq(t.lua(("return ned.list.items(ned.buffer.get(%q)):count()"):format(big)), 20000)
local stalls = t.lua "return ned.perf.report().core.stall_count"
t.keys "M-a"
t.settle()
t.expect_echo "Editing the list: C-c C-c commits, C-c C-k aborts"
before "line 1"
t.type "X"
t.keys "C-c C-k"
t.settle()
t.expect_echo "Edits abandoned"
t.keys "M-a"
t.settle()
before "line 2"
t.type "Y"
t.keys "C-c C-c"
t.settle()
t.eq(t.lua "return ned.perf.report().core.stall_count", stalls, "no update of the session stalled")
