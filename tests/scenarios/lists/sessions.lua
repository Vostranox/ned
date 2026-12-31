-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Lua list edit sessions isolate buffers and handle invalid fields and failed commits.

local t = ned.test
t.area_keys()
t.config [[
  committed, raised = nil, false
  ned.list.define("wgrep", {
    editable = {
      policy = "commit",
      commit = function(edits)
        if raised then error("the sources moved") end
        committed = edits
        return { applied = #edits }
      end,
    },
  })
  function list(name, tag, text)
    local buf = ned.list.create { name = name, mode = "wgrep", text = text or "alpha\nbeta\n" }
    ned.list.items(buf):set {
      { line = 1, field = 0, data = tag .. "1" },
      { line = 2, field = 0, data = tag .. "2" },
    }
    ned.list.show(buf, "here")
    return buf
  end
]]

t.lua 'a = list("a", "A")'
t.keys ", M-a"
t.lua 'b = list("b", "B")'
t.keys "M-a"
t.lua 'ned.list.show(a, "here")'
t.type "x"
t.keys "C-c C-c"
t.expect_echo "Applied 1 edits"
t.eq(t.lua "return committed[1].item.data", "A2", "the edit names a's own item")
t.lua 'ned.list.show(b, "here")'
t.keys "C-c C-k"
t.expect_echo "Edits abandoned"

t.lua 'c = list("c", "C")'
t.keys ", M-a"
t.type "y"
t.lua "raised = true"
t.keys "C-c C-c"
t.expect_echo "Applied 0 edits, 1 refused"
t.lua "raised = false"

t.lua [[
  d = ned.list.create { name = "d", mode = "wgrep", text = "éa\n" }
  late = ned.list.items(d):add { from = 100, to = 120 }
  ned.list.items(d):set { { line = 1, field = 1, data = "D1" } }
  ned.list.show(d, "here")
]]
t.eq(t.lua "return ned.list.items(d):at(0).data", "D1")
t.keys "M-a"
t.expect_echo "Editing the list: C-c C-c commits, C-c C-k aborts"
t.type "z"
t.keys "C-c C-c"
t.eq(t.lua "return committed[1].old .. ' -> ' .. committed[1].new", "éa -> zéa", "the field starts at é")
t.lua [[
  local items = ned.list.items(d)
  items:add { from = 100, to = 120, data = "late" }
  last = nil
  for item in items:iter() do last = item end
]]
t.eq(t.lua "return last.from .. '-' .. last.to", "5-5", "an item past the end of `zéa\\n` sits at its end")

t.lua [[
  local items = ned.list.items(c)
  local first = nil
  for item in items:iter() do
    first = item
    break
  end
  first_data = first.data
]]
t.eq(t.lua "return first_data", "C1")

t.lua [[
  e = ned.list.create { name = "e", mode = "list" }
  version = 1
  draw = function(w)
    w:section("group", "g", function(w)
      w:heading("Group " .. version)
      w:item("one", { kind = "entry", data = "one" })
    end)
  end
  first = ned.section.render(e, draw)
  version = 2
  second = ned.section.render(e, draw)
]]
t.eq(t.lua "return first ~= nil and second == nil", true, "the first render applied at once")
t.settle()
t.expect_text("e", "Group 2\none\n")

t.open(t.file("notes.txt", "original\n"))
t.type "edited "
t.lua [[
  built = false
  rendered = pcall(ned.section.render, ned.buffer.current(), function(w)
    built = true
    w:line("result")
  end)
]]
t.ok(t.lua [[ return not rendered and not built ]], "a file is refused before the builder runs")
t.expect_text("notes.txt", "edited original\n")

t.lua [[
  local b = ned.buffer.create { name = "writable", text = "before\n" }
  ned.window.current():set_buffer(b)
  ned.section.render(b, function(w) w:line("after") end)
]]
t.expect_text("writable", "after\n")
t.keys "C-/"
t.expect_text("writable", "before\n")
