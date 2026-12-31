-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Editing and movement commands treat active, inactive and temporary regions differently.
-- ext: pointer

local t = ned.test
t.area_keys()
t.ext("clip", "install")

local function state()
  return t.ext("clip", "state")
end

t.type "hello world"
t.keys "M-w"
t.expect_echo "The mark is not set now, so there is no region"

t.keys "C-a C-SPC"
t.expect_echo "Mark set"
t.eq(state().active, true, "set-mark activates")
t.eq(state().mark, 0)
t.keys "C-SPC"
t.expect_echo "Mark deactivated"
t.eq(state().active, false, "a repeat deactivates")
t.keys "C-SPC"
t.expect_echo "Mark activated"
t.eq(state().active, true, "another repeat activates again")

t.keys "C-f C-f C-f C-f C-f"
t.eq(state().head, 5)
t.eq(state().mark, 0)
t.eq(state().active, true, "motions keep the region")

t.keys "<delete>"
t.expect_text("scratch", "helloworld")
t.eq(state().active, false, "a modifying command deactivates the region")

t.keys "C-a C-SPC C-f C-f"
t.eq(state().active, true)
t.keys "<backspace>"
t.expect_text("scratch", "lloworld")
t.eq(#state().ring, 0, "the deleted region is not on the kill ring")

t.keys "C-SPC C-f C-f <f5>"
t.expect_text("scratch", "\noworld")

t.keys "M-< C-SPC C-f <f6>"
t.expect_text("scratch", "\nkoworld")
t.eq(state().active, true, "a KEEP_SELECTION command keeps the region")

t.keys "<delete>"
t.expect_text("scratch", "\nkworld")
t.eq(state().active, false, "a modifying command deactivates the region")

t.keys "M-w"
t.eq(state().ring[1], "\nk", "the inactive region is copied")
t.eq(t.ext("clip", "clipboard"), "\nk", "every copy goes to the clipboard")

t.keys "C-x C-x"
t.eq(state().active, true, "exchange activates")
t.eq(state().head, 0)
t.eq(state().mark, 2)
t.keys "M-w"
t.eq(state().active, false, "a copy deactivates the region")
t.eq(#state().ring, 1, "the same text is not copied twice")

t.keys "C-n C-e C-SPC C-a C-y"
t.expect_text("scratch", "\n\nk")
t.eq(state().active, false)

t.keys "M-< S-<right> S-<right>"
t.eq(state().active, true, "shift-selection activates a region")
t.eq(state().mark, 0)
t.eq(state().head, 2)
t.keys "<right>"
t.eq(state().active, false, "an unshifted motion ends a temporary region")
t.eq(state().head, 3)

t.keys "M-< C-SPC C-f C-w"
t.expect_text("scratch", "\nk")
t.eq(state().ring[1], "\n")
t.keys "C-k"
t.expect_text("scratch", "k")
t.keys "C-k"
t.expect_text("scratch", "")
t.eq(state().ring[1], "\n\nk", "consecutive kills append")

-- Like a save that edits the buffer before waiting for the write.
t.config [[
  ned.command.define("test.edit_then_wait", {
    doc = "Insert three lines and wait.",
    run = function(cx)
      cx.buffer:insert("abcd\nx\nabcd")
      ned.sleep(500)
    end,
  })
  ned.keymap.set("global", "<f10>", "test.edit_then_wait")
  ned.command.define("test.cleanup", {
    doc = "Edit the end of the buffer before or after a wait.",
    run = function(cx)
      if first_edit then cx.buffer:insert(cx.buffer:len(), "!") end
      ned.sleep(500)
      if last_edit then cx.buffer:insert(cx.buffer:len(), ".") end
    end,
  })
  ned.keymap.set("global", "<f11>", "test.cleanup")
]]
t.keys "<f10>"
t.advance(200)
t.keys "M-< C-f C-f C-f C-SPC C-n"
t.eq(state().head, 6, "the short line")
t.advance(300)
t.eq(state().active, true, "the selection made during the wait stays active")
t.keys "C-n"
t.eq(state().head, 10, "vertical movement still aims for column three")

-- Focus changes and clearing the vertical goal leave the original selection in place.
t.lua "first_edit, last_edit = true, false"
t.keys "<f11>"
t.advance(200)
local frame = t.lua "return ned.frame.current().id"
t.ext("pointer", "focus", frame, false)
t.ext("pointer", "focus", frame, true)
t.eq(state().active, false, "the modifying command ends its original region")
t.keys "z"
t.expect_text("scratch", "abcd\nx\nabczd!")

for _, first in ipairs({ false, true }) do
  t.lua("first_edit, last_edit = " .. tostring(first) .. ", true")
  t.lua "ned.view.current():set_selections({ 0 })"
  t.keys "<f11>"
  t.advance(200)
  t.keys "C-SPC C-f"
  t.advance(300)
  t.eq(state().active, true, "cleanup after selecting keeps the new region")
  t.eq(state().mark, 0)
  t.eq(state().head, 1)
end
t.expect_text("scratch", "abcd\nx\nabczd!.!.")
