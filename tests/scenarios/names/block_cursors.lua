-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: clip

-- The first edit turns a rectangle into one cursor per row and preserves the block's shape on paste.

local t = ned.test
t.area_keys()
local ok, err = t.config [[ ned.keymap.set("global", "<f6>", "edit.delete_backward_dwim") ]]
t.ok(ok, err)

local function state()
  return t.ext("clip", "state")
end

local function fresh(text)
  t.keys "C-g C-x h C-w C-g"
  t.lua(string.format("ned.buffer.current():insert(%q)", text))
  t.keys "M-<"
end

fresh "abcdef\nab\nghijkl\n"
t.keys "C-f C-f C-f C-x SPC C-n C-n C-f"
t.ok(state().rect, "C-x SPC draws a block")
t.type "-"
t.expect_text("scratch", "abc-ef\nab -\nghi-kl\n")
t.eq(state().count, 3, "one cursor per line")

fresh "abcdef\nghijkl\n"
t.keys "C-f C-x SPC C-n C-f C-f"
t.keys "C-x C-x"
t.eq(state().head, 1, "the first press exchanges point and mark")
t.keys "C-x C-x"
t.eq(string.format("%d %d", state().head, state().mark), "8 3", "the second visits the other diagonal")

fresh "abc\nde"
t.keys "C-f C-x SPC C-n C-f C-w"
t.expect_text("scratch", "ac\nd")
t.keys "M-> C-x r y"
t.expect_text("scratch", "ac\ndb\n e")

fresh "abcd\nefgh\nijkl\n"
t.keys "C-f C-x SPC C-n C-f C-w"
t.expect_text("scratch", "acd\negh\nijkl\n")
t.keys "M-< C-x SPC C-n C-n C-f C-f C-f C-y"
t.expect_text("scratch", "b\nf\nl\n")

-- A yank over 64 KiB is built on the CPU pool.
fresh "abcdef\nghijkl\nmnopqr\n"
t.lua [[ ned.kill.new(string.rep("x", 70000)) ]]
t.keys "C-f C-f C-x SPC C-n C-n C-f C-f C-y"
t.settle()
t.ok(t.lua [[
  local x = string.rep("x", 70000)
  return ned.buffer.current():text() == "ab" .. x .. "ef\ngh" .. x .. "kl\nmn" .. x .. "qr\n"
]], "each line's piece replaced, the text beside the block kept")

fresh "abcdefg\nab\nabcdefg\n"
t.keys "C-f C-f C-f C-f C-x SPC C-n C-n C-f <f6>"
t.expect_text("scratch", "abcdfg\nab\nabcdfg\n")
t.type "X"
t.expect_text("scratch", "abcdXfg\nab  X\nabcdXfg\n")

fresh "abcdefg\nab\nabcdefg\n"
t.keys "C-f C-f C-f C-f C-f C-x SPC C-n C-n <f6>"
t.expect_text("scratch", "abcdfg\nab\nabcdfg\n")
t.eq(state().count, 2, "no cursor on the short line")
