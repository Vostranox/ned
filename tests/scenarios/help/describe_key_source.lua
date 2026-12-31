-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.resize(140, 40)
-- Leave the original view active, including when it is itself a popup.
t.lua [[ned.popup.match { mode = "help-page", action = "side", side = "top", select = false }]]

local function describe(keys)
  t.keys(keys)
  t.settle()
  local page = t.buffer "Help" or ""
  local line = page:match "\n  (ned%.keys%.set[^\n]+)\n"
  t.ok(line, page)
  return line, page
end

local function command(keys)
  return t.lua(("return ned.keymap.lookup(%q).cmd"):format(keys))
end

for _, scheme in ipairs { "emacs", "ned-adv360" } do
  t.scheme(scheme)
  local file = t.file(scheme .. ".txt", "one\ntwo\n")
  t.open(file)
  t.keys "M-x"
  t.settle()
  local line, page = describe(scheme == "emacs" and "C-h k C-n" or "<f1> k C-n")
  local summary = "C-n runs the command completion.next (found in picker, base class)"
  t.ok(page:find(summary, 1, true), page)
  local at = t.lua [[
    local d = ned.keys.describe("picker", "<remap> <move.down>")
    return d.file .. ":" .. d.line
  ]]
  t.ok(page:find("It is set in " .. at .. ".", 1, true), page)
  t.eq(line, 'ned.keys.set("picker", "C-n", "completion.next")')
  t.lua("probe = " .. line:gsub("completion%.next", "completion.previous"))
  t.keys "C-g"
  t.settle()
  t.open(file)
  t.eq(command "C-n", "move.down")
  t.keys "M-x"
  t.settle()
  t.eq(command "C-n", "completion.previous")
  t.lua "probe:remove()"
  t.keys "C-g"
  t.settle()
end

t.lua [[ned.buffer.current():insert(0, "x")]]
t.keys "C-x u"
local line = describe "<f1> k a"
t.ok(line:find('"undo-tree", "<remap> <move.down>"', 1, true), line)
t.lua("probe = " .. line:gsub("undo_tree%.next", "undo_tree.previous"))
t.eq(command "a", "undo_tree.previous")
t.eq(command "C-a", "undo_tree.next")
t.eq(command "C-n", "undo_tree.next")
t.lua "probe:remove()"
t.keys "RET"

t.scheme "emacs"
t.open(t.file("pairs.lua", ""))
t.eq(describe "C-h k C-x RET f", 'ned.keys.set("global", "C-x RET f", "file.set_encoding")')

t.lua [[
  leader_key = ned.keys.set("leader", "!", "move.down")
  ned.spawn(function() ned.prompt.text("Name: ") end)
]]
t.settle()
line = describe "C-h k M-m !"
t.ok(line:find('"prompt", "<remap> <move.down>"', 1, true), line)
t.lua("probe = " .. line:gsub("prompt%.next_line_or_history", "prompt.previous_line_or_history"))
t.eq(command "M-m !", "prompt.previous_line_or_history")
t.eq(command "C-n", "prompt.next_line_or_history")
t.keys "C-g"
t.settle()
t.eq(command "M-m !", "move.down")
t.lua [[probe:remove(); leader_key:remove()]]

t.lua [[
  ned.buffer.current().opt.ui.truncate_lines = false
  ned.buffer.current().opt.ui.word_wrap = true
]]
line = describe "C-h k C-k"
t.ok(line:find('when = "view.visual_line"', 1, true), line)
t.lua("probe = " .. line:gsub("edit%.kill_visual_line", "move.left"))
t.eq(command "C-k", "move.left")
t.lua [[ned.buffer.current().opt.ui.word_wrap = false]]
t.eq(command "C-k", "edit.kill_line")
t.lua [[probe:remove(); ned.opt.editing.auto_pairs = true]]
line = describe "C-h k ("
t.ok(line:find('"auto-pairs", "<remap> <edit.self_insert>"', 1, true), line)
t.ok(line:find('ctx:matches("pairs.typed")', 1, true), line)
t.lua("probe = " .. line)
t.eq(t.lua [[return ned.keymap.lookup("(").via]], "printable")
t.keys "( x"
t.expect_text("pairs.lua", "(x)")
t.lua "probe:remove()"
t.lua("probe = " .. line:gsub("pairs%.insert", "edit.self_insert"))
t.eq(command "(", "edit.self_insert")
t.eq(command "[", "pairs.insert")
