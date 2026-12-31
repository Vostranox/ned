-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: clip
-- Configured motions select text in the current view without pushing a new mark.

local t = ned.test
t.scheme "emacs"
local ok, err = t.config [[
  ned.keys.set("global", "<f5>", ned.cmd.move.word_next_end)
  function define_step()
    return ned.command.define("test.step", {
      doc = "Move each cursor one ASCII character forward.",
      flags = { "shift_select" },
      each = function(_, sel) sel:move(sel.head + 1) end,
    })
  end
  step = define_step()
  ned.command.define("test.delegate", {
    doc = "Move one character through the ordinary motion.",
    flags = { "shift_select" },
    run = function() ned.command.run("move.right") end,
  })
  ned.command.define("test.next_pair", {
    doc = "Move forward two ASCII characters.",
    flags = { "shift_select" },
    run = function(cx)
      local heads = {}
      for i, s in ipairs(cx.view:selections()) do heads[i] = math.min(s.head + 2, cx.buffer:len()) end
      cx.view:set_selections(heads)
    end,
  })
  ned.command.define("test.after_edit", {
    doc = "Move by word after inserting text before point.",
    flags = { "keep_selection" },
    run = function(cx)
      cx.buffer:insert(0, "xx ")
      ned.command.run("move.word_forward")
    end,
  })
]]
t.ok(ok, err)

local function state()
  return t.ext("clip", "state")
end
local function check(head, mark, active, why)
  local s = state()
  t.eq(s.head, head, why)
  t.eq(s.mark, mark, why)
  t.eq(s.active, active, why)
end
local function point(at)
  t.lua(("ned.view.current():set_selections({%d})"):format(at))
end
local function run(id)
  t.lua(("ned.spawn(function() ned.command.run(%q) end)"):format(id))
  t.settle()
end
local function motions()
  return t.lua [[ return table.concat(ned.opt.editing.select_on_move_commands, ",") ]]
end

local sample = "one two three"
t.open(t.file("words.txt", sample))
point(0)
t.keys "<f5>"
check(3, nil, false, "off by default")
t.eq(t.lua [[ return #ned.opt.editing.select_on_move_commands ]], 10)
t.lua [[ ned.opt.editing.select_on_move = true ]]
point(0)
t.keys "<f5>"
check(3, 0, true, "first step")
t.keys "<f5>"
check(7, 3, true, "replace")
run("move.word_previous_start")
check(4, 7, true, "reverse from the last head")
t.keys "M-x"
t.type "move.word_forward"
t.keys "RET"
t.settle()
check(7, 4, true, "motion chosen from a prompt")
t.keys "C-w"
t.expect_text("words.txt", "one  three")
run("undo.undo")
t.expect_text("words.txt", sample)

point(0)
t.keys "<f5> S-<right>"
check(4, 0, true, "Shift extends the automatic anchor")
t.keys "<right>"
check(5, 0, false, "an unlisted plain motion clears it")
point(0)
run("mark.set")
t.keys "<f5> S-<right> <f5>"
check(7, 0, true, "a deliberate mark survives Shift and plain movement")
-- Seed the ring with an old mark. Automatic steps leave that entry at the front.
t.lua [[ ned.view.current():set_selections({{head=2, mark=1}}) ]]
run("mark.set")
point(0)
t.keys "<f5> <f5>"
run("mark.pop")
check(3, 1, false, "word steps do not fill the mark ring")
point(#sample)
t.keys "<f5>"
t.eq(state().active, false, "a clamped motion leaves no automatic range")

point(0)
t.keys "<f5>"
run("select.rectangle_toggle")
t.keys "<f5>"
check(7, 0, true, "the rectangle keeps its anchor")
t.ok(state().rect, "still rectangular")

t.lua [[ ned.view.current():set_selections({0, 8}, {primary=2}) ]]
t.keys "<f5>"
local cursors = t.lua [[ return ned.view.current():selections() ]]
t.eq(#cursors, 2)
t.eq(cursors[1].mark, 0)
t.eq(cursors[1].head, 3)
t.eq(cursors[2].mark, 8)
t.eq(cursors[2].head, 13)
t.ok(cursors[2].primary)
t.keys "<f5>"
check(13, 13, true, "one clamped cursor while the other selects")
t.lua [[ ned.view.current():set_selections({0, 1}, {primary=2}) ]]
t.keys "<f5>"
t.eq(state().count, 1, "overlapping ranges merge")
check(3, 0, true, "merged extent")

point(4)
run("test.after_edit")
check(10, 7, true, "anchors follow a pending insert before the cursors")
t.expect_text("words.txt", "xx " .. sample)

t.lua [[ ned.opt.editing.select_on_move_commands = {"test.step", "test.next_pair"} ]]
point(0)
run("test.step")
check(1, 0, true, "Lua per-cursor motion")
run("test.next_pair")
check(3, 1, true, "Lua whole-view motion")
t.lua [[
  local n = ned.buffer.current():len()
  ned.view.current():set_selections({n - 2, n - 1}, {primary=2})
]]
run("test.next_pair")
t.eq(state().count, 1)
check(#sample + 3, #sample + 1, true, "Lua destinations that meet merge their full ranges")
t.keys "<f5>"
t.eq(state().active, false, "the custom list replaces the defaults")
for _, name in ipairs({"file.find", "test.unknown"}) do
  t.ok(not t.lua(([[return (pcall(function()
    ned.opt.editing.select_on_move_commands = {"move.left", %q}
  end))]]):format(name)))
  t.eq(motions(), "test.step,test.next_pair", "invalid settings keep the working list")
end
t.lua [[
  step:remove()
  step = ned.command.define("test.step", {
    doc = "Do nothing.", run = function() end,
  })
]]
point(0)
run("test.step")
check(0, nil, false, "a replacement without shift_select is ineligible")
t.lua [[ step:remove(); step = define_step() ]]
run("test.step")
check(1, 0, true, "reloaded motion")
t.lua [[ ned.opt.editing.select_on_move_commands = {"test.delegate"} ]]
run("test.delegate")
check(2, 1, true, "a Lua motion can delegate its movement")
t.lua [[ ned.opt.editing.select_on_move_commands = {"move.right"} ]]
run("test.delegate")
check(3, 1, false, "an unlisted motion can use a listed motion internally")
t.lua [[ ned.opt.editing.select_on_move_commands = {} ]]
run("test.step")
check(4, 1, false, "empty list")

t.lua [[
  ned.opt.editing.select_on_move_commands = {"move.word_forward"}
  first_view = ned.view.current()
  second_view = first_view:split("right")
  second_view:select()
]]
point(4)
run("move.word_forward")
check(6, 4, true, "second view")
t.lua [[ first_view:select() ]]
check(4, 1, false, "first view kept its own mark")
t.lua [[ second_view:close() ]]

t.lua [[
  ned.opt.editing.select_on_move_commands = {"move.right"}
  ned.keys.set("global", "<remap> <move.word_next_end>", ned.cmd.move.right)
]]
point(0)
t.keys "<f5>"
check(1, 0, true, "resolved motion")
t.lua [[ ned.modal.enter("normal") ]]
point(0)
run("move.right")
check(1, 0, true, "normal text")
for _, modal in ipairs({"insert", "special"}) do
  t.lua(("ned.modal.enter(%q)"):format(modal))
  point(0)
  run("move.right")
  check(1, nil, false, modal)
end

t.lua [[ ned.modal.enter("modeless") ]]
t.keys "M-x"
t.type "abc"
run("move.left")
t.lua [[ ned.opt.editing.select_on_move_commands = {"move.left"} ]]
run("move.left")
t.eq(state().active, false, "prompt input")
t.keys "C-g"

t.open(t.file("unicode.txt", "αβ gamma"))
t.lua [[ ned.opt.editing.select_on_move_commands = {"move.word_forward"} ]]
point(0)
run("move.word_forward")
check(#"αβ", 0, true, "positions are byte gaps")
run("edit.copy_region")
t.eq(t.lua [[ return (ned.kill.get()) ]], "αβ")
t.lua [[ ned.opt.editing.select_on_move_commands = {"move.left"} ]]

t.lua [[
  ned.list.define("wordlist", {})
  local b = ned.list.create { name = "Words", mode = "wordlist", text = "abc\n" }
  ned.list.show(b, "here")
  ned.modal.enter("normal")
]]
point(2)
run("move.left")
check(1, nil, false, "a list in normal state")
