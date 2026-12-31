-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A buffer or region is one load unit. Evaluating it again replaces its registrations.
-- An error rolls back only that unit and names the source line.
local t = ned.test
t.area_keys()
t.config [[
  ned.modal.initial_state { plain = "normal", code = "normal" }
  ned.keymap.set_many("normal", {
    a = "move.down", k = "select.line", o = "move.visual_line_end",
    ["+"] = "move.buffer_start", ["-"] = "move.buffer_end",
    ESC = "keyboard.quit_dwim", ["<f11>"] = "lua.eval_region", ["<f12>"] = "lua.eval_buffer",
  })
  ned.keymap.set("global", "<backspace>", "edit.delete_backward_dwim")
  ned.command.define("user.hello", {
    doc = "Insert hello.",
    run = function(cx) cx.buffer:insert("hello") end,
  })
]]

local function bindings()
  local keys = t.lua [[ return ned.keymap.where_is("user.hello") ]]
  table.sort(keys)
  return table.concat(keys, " ")
end

local function hooks_per_change()
  t.lua [[ changes = 0; ned.buffer.get("scratch"):insert("x") ]]
  return t.lua [[ return changes ]]
end

local function rewrite(text)
  t.lua [[ ned.modal.enter("modeless") ]]
  t.keys "C-x h DEL"
  t.lua(string.format("ned.buffer.current():insert(%q)", text))
  t.lua [[ ned.modal.enter("normal") ]]
  t.keys "ESC +"
end

local define = [[
ned.keymap.set("global", "<f5>", "user.hello")
ned.on("buffer.changed", function() changes = (changes or 0) + 1 end)
]]
-- Hide the fixture directory because its process ID would change the screen on every run.
t.lua [[ ned.opt.modeline.path = "name" ]]
t.file("notes.lua", define)
t.open "notes.lua"
t.lua [[ ned.modal.enter("normal") ]]

t.keys "<f12>"
t.eq(bindings(), "<f5>", "the buffer's binding")
t.eq(hooks_per_change(), 1, "one hook")
t.keys "<f12>"
t.eq(bindings(), "<f5>", "evaluated again: still one binding")
t.eq(hooks_per_change(), 1, "evaluated again: still one hook")

rewrite(define:gsub("<f5>", "<f6>"))
t.keys "<f12>"
t.eq(bindings(), "<f6>", "the old binding went with the old evaluation")

rewrite(define:gsub("<f5>", "<f6>") .. [[
ned.keymap.set("global", "<f7>", "user.hello")
error("boom")
]])
t.keys "a a k k <f11>"
t.expect_echo_match "^region #%d+ of notes%.lua:4: boom"
t.expect_messages "^%[ned%]%[error%] region #%d+ of notes%.lua:4: boom"
t.eq(bindings(), "<f6>", "the region's binding is rolled back, the buffer's stays")

rewrite "local x = nil\nx.field = 1\n"
t.keys "<f12>"
-- Lua truncates long source names from the left.
t.expect_echo_match "notes%.lua:2: attempt to index a nil value"
t.eq(bindings(), "", "the buffer's unit was rolled back with its error")

t.keys "M-:"
t.expect_screen "expression_prompt"
t.type "1 + 2"
t.keys "RET"
t.expect_echo "3"
t.keys "M-:"
t.type "answer = 41"
t.keys "RET"
t.expect_echo "nil"
t.keys "M-:"
t.type "answer + 1"
t.keys "RET"
t.expect_echo "42"
for _ = 1, 2 do
  t.keys "M-:"
  t.type 'ned.keymap.set("global", "<f8>", "user.hello")'
  t.keys "RET"
end
t.keys "M-:"
t.type 'ned.keymap.set("global", "<f9>", "user.hello")'
t.keys "RET"
t.eq(bindings(), "<f8> <f9>", "one binding per expression")

rewrite 'ned.keymap.set("global", "<f10>",\n  "user.hello")\n'
t.keys "- C-x C-e"
t.eq(bindings(), "<f10> <f8> <f9>", "the statement ran")
rewrite "x = 1\nmath.max(1,\n  42)\n\n"
t.keys "- C-x C-e"
t.expect_echo "42"
rewrite "6 * 7"
t.keys "- C-u C-x C-e"
t.expect_text("notes.lua", "6 * 742")

rewrite "a = 1\nb = = 2\n"
t.keys "a k <f11>"
t.expect_echo_match "^region #%d+ of notes%.lua:2: unexpected symbol near '='"
t.expect_messages "^%[ned%]%[error%] region #%d+ of notes%.lua:2: unexpected symbol near '='"
t.keys "M-:"
t.type "x = = 1"
t.keys "RET"
t.expect_echo_match "^%[M%-:%] x = = 1:1: unexpected symbol near '='"

rewrite "if true then\n  inner = 6 * 7\n"
t.keys "a o C-x C-e"
t.eq(t.lua [[ return inner ]], 42, "the statement inside the block ran")

rewrite 'ned.on("buffer.changed", function()\n  changes = (changes or 0) + 1\nend)\n'
t.keys "- C-x C-e"
t.eq(hooks_per_change(), 1, "the statement's hook")
t.lua [[ ned.buffer.current():insert(0, "-- counts the changes\n") ]]
t.keys "- C-x C-e"
t.eq(hooks_per_change(), 1, "a line above it: still one hook")
t.lua [[
  local b = ned.buffer.current()
  b:insert(b:text():find("  changes", 1, true) - 1, "  local counted = true\n")
]]
t.keys "- C-x C-e"
t.eq(hooks_per_change(), 1, "a line inside it: still one hook")
t.keys "C-x h <f11>"
t.eq(hooks_per_change(), 1, "a region around it replaces its evaluation too")
t.keys "<f12>"
t.eq(hooks_per_change(), 1, "the buffer's evaluation replaces the region's")
