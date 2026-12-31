-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A list rejects edits and undo while its target applies the committed fields.

local t = ned.test
t.area_keys()
t.config [[
  ned.list.define("wgrep", {
    editable = {
      policy = "commit",
      commit = function(edits)
        committed = edits
        ned.sleep(5000)
        return { applied = #edits }
      end,
    },
  })
  local buf = ned.list.create { name = "wgrep", mode = "wgrep", text = "alpha\nbeta\n" }
  ned.list.items(buf):set { { line = 1, field = 0 }, { line = 2, field = 0 } }
  ned.list.show(buf, "here")
]]
t.keys "M-a"
t.type "x"
t.expect_text("wgrep", "xalpha\nbeta\n")
t.lua [[
  ned.spawn(function() ned.command.run("window.split_below") end)
]]
t.settle()
t.lua [[
  for _, v in ipairs(ned.view.list()) do
    if v ~= ned.view.current() then other = v end
  end
  buf = other.buffer
  buf:insert(1, "y")
  buf:undo()
]]
t.expect_text("wgrep", "xalpha\nbeta\n")
t.lua [[ ned.spawn(function() ned.command.run("undo.tree") end) ]]
t.settle()
t.eq(t.lua "return ned.buffer.current().name", "undo-tree wgrep")
t.lua [[
  tree = ned.view.current()
  other:select()
  ned.spawn(function() ned.command.run("list.edit_commit") end)
]]
t.advance(500)
t.eq(t.lua "return committed[1].new", "xalpha", "the target has the edit")
t.lua "other:select()"
t.type "late"
local closed = "A commit or an abort of this list is under way"
t.expect_echo(closed)
t.keys "C-/"
t.expect_echo(closed)
t.lua "tree:select()"
t.keys "<left>"
t.expect_echo(closed)
local tried = t.lua [[
  local said = {}
  local function try(what, ...)
    local ok, err = pcall(...)
    said[#said + 1] = what .. ": " .. tostring(ok or err.message or err)
  end
  try("undo", buf.undo, buf)
  try("redo", buf.redo, buf)
  try("insert", buf.insert, buf, 0, "late")
  try("transaction", buf.transaction, buf, function() buf:insert(0, "late") end)
  try("with_writable", buf.with_writable, buf, function() buf:insert(0, "late") end)
  return said
]]
for _, said in ipairs(tried) do
  t.ok(said:find(closed, 1, true), said)
end
t.eq(#tried, 5)
t.expect_text("wgrep", "xalpha\nbeta\n", "nothing reached the list")
t.advance(4500)
t.expect_echo "Applied 1 edits"
t.expect_text("wgrep", "xalpha\nbeta\n")
