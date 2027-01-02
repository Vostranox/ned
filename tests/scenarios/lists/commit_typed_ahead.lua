-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: clip

-- Committing before a live list catches up must include the last character typed.

local t = ned.test
t.scheme "ned-adv360"
local original = "alpha foo\nbeta\nfoo gamma foo\n"
local path = t.file("notes.txt", original)
t.open "notes.txt"

t.keys "M-x"
t.type "search.lines"
t.keys "RET"
t.type "foo"
t.keys "RET"
t.settle()

local function edit_first_line()
  t.eq(t.lua "return ned.buffer.current().name", "Results")
  t.keys "M-a"
  t.lua [[
    local text = ned.buffer.current():text()
    ned.view.current():set_selections({ text:find("alpha", 1, true) - 1 })
  ]]
  t.keys "t"
end

local function on_disk()
  local f = assert(io.open(path, "rb"))
  local text = f:read "a"
  f:close()
  return text
end

edit_first_line()
t.keys "a b C-c C-k"
t.settle()
t.expect_text("notes.txt", original)
t.eq(t.lua "return ned.buffer.get('notes.txt').modified", false)

edit_first_line()
t.keys "a b C-x C-s"
t.settle()
t.expect_messages "Applied 1 edits"
t.expect_text("notes.txt", "ab" .. original)
t.eq(on_disk(), "ab" .. original, "the last character is in the file")
t.eq(t.lua "return ned.buffer.get('notes.txt').modified", false)

t.lua [[
  function put(text)
    local buf = ned.buffer.get "Results"
    buf:with_writable(function()
      buf:insert(buf:text():find("alpha", 1, true) + 1, text)
    end)
  end
  ned.command.define("test.put_and_abort", { doc = "Test.", run = function()
    put "1\n2"
    ned.command.run "list.edit_abort"
  end })
  ned.command.define("test.put_and_commit", { doc = "Test.", run = function()
    put "1\n2"
    ned.command.run "list.edit_commit"
  end })
  ned.keymap.set("global", "<f7>", "test.put_and_abort")
  ned.keymap.set("global", "<f8>", "test.put_and_commit")
  ned.keymap.set("global", "<f9>", "clipboard.paste")
]]
local before = "ab" .. original
local row = t.buffer "Results"

-- A refused field keeps the live session open. The accepted row can still be undone.
edit_first_line()
t.lua [[
  local b = ned.buffer.current()
  b:insert(b:text():find("foo gamma", 1, true) - 1, "other ")
]]
t.settle()
t.expect_text("notes.txt", "abalpha foo\nbeta\nother foo gamma foo\n")
t.keys "<f8>"
t.settle()
t.expect_echo "Applied 1 edits, 1 refused"
t.eq(on_disk(), before, "a partial live batch is not saved")
t.keys "C-c C-k"
t.settle()
t.expect_echo "Edits abandoned"
t.expect_text("Results", row)
t.expect_text("notes.txt", before)

local version = t.lua "return ned.buffer.get('notes.txt').version"

edit_first_line()
t.keys "<f7>"
t.settle()
t.expect_echo "Edits abandoned"
t.expect_text("notes.txt", before)
t.expect_text("Results", row)
t.eq(t.lua "return ned.buffer.get('notes.txt').version", version, "Lua never split the source")
t.eq(t.lua "return ned.buffer.get('notes.txt').modified", false)

edit_first_line()
t.ext("clip", "copy_elsewhere", "first\nsecond")
t.keys "<f9>"
t.settle()
t.eq(t.buffer("Results"), row, "the field refuses a multiline paste")
t.expect_text("notes.txt", before)
t.eq(t.lua "return ned.buffer.get('notes.txt').modified", false)
t.keys "C-c C-k"
t.settle()
t.expect_text("Results", row)
t.eq(on_disk(), before)

edit_first_line()
t.keys "<f9> C-c C-k"
t.settle()
t.expect_echo "Edits abandoned"
t.expect_text("Results", row)
t.expect_text("notes.txt", before)
t.eq(t.lua "return ned.buffer.get('notes.txt').version", version, "paste never split the source")
t.eq(t.lua "return ned.buffer.get('notes.txt').modified", false)

edit_first_line()
t.keys "RET"
t.settle()
t.eq(t.buffer("Results"), row, "the field refuses a line break")
t.expect_text("notes.txt", before)
t.keys "C-c C-k"
t.settle()
t.expect_text("Results", row)
t.eq(t.lua "return ned.buffer.get('notes.txt').version", version, "return never split the source")

for _, value in ipairs { "x\ry", "x\r\ny" } do
  edit_first_line()
  t.lua(("pasted = %q; put(pasted)"):format(value))
  t.settle()
  t.expect_text("notes.txt", before)
  t.lua [[
    local list = ned.buffer.get "Results"
    local at = assert(list:text():find(pasted, 1, true)) - 1
    list:replace(at, at + #pasted, "X")
  ]]
  t.settle()
  t.expect_text("notes.txt", "abalXpha foo\nbeta\nfoo gamma foo\n")
  t.keys "C-c C-k"
  t.settle()
  t.expect_text("notes.txt", before)
  t.expect_text("Results", row)
end

edit_first_line()
t.type "Q"
t.settle()
t.lua [[ put "\n" ]]
t.settle()
t.expect_text("notes.txt", "abQ" .. original)
t.lua [[
  local source = ned.buffer.get "notes.txt"
  source:insert(source:text():find("\n", 1, true) - 1, " suffix\nnew")
  source:insert(0, "prefix ")
]]
t.keys "C-c C-k"
t.settle()
t.expect_echo "Edits abandoned"
t.expect_text("Results", row)
local outside = "prefix " .. before:gsub("\n", " suffix\nnew\n", 1)
t.expect_text("notes.txt", outside)
t.eq(t.lua "return ned.buffer.get('notes.txt').modified", true)
t.eq(on_disk(), before)

edit_first_line()
t.keys "<f8>"
t.settle()
t.expect_echo "Applied 0 edits, 1 refused"
t.expect_text("notes.txt", outside)
t.eq(on_disk(), before)
t.eq(t.lua "return ned.buffer.current().read_only", false)
t.keys "C-x k RET"
t.settle()
t.ok(t.screen():find("Discard 1 unwritten edit in Results?", 1, true), t.screen())
t.keys "n"
t.settle()
t.ok(t.buffer("Results"):find("1\n2", 1, true))
t.keys "C-c C-k"
t.settle()
t.expect_echo "Edits abandoned"
t.expect_text("Results", row)
t.expect_text("notes.txt", outside)
t.eq(on_disk(), before)
