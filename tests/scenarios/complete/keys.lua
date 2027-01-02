-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Completion key schemes decide which keys accept a candidate and which fall through.

local t = ned.test
t.config [[ ned.keymap.set("global", "C-f", "complete.at_point") ]]
t.open(t.file("work.txt", "format forest\n"))

local function popup_open()
  return t.lua [[
    for _, b in ipairs(ned.buffer.list()) do
      if b.name == "completion-popup" then return true end
    end
    return false
  ]]
end

local function retype(text)
  t.lua [[
    local b = ned.buffer.current()
    local start = b:pos({ line = 2 })
    b:delete(start, b:len())
    ned.view.current():set_selections({ start })
  ]]
  t.type(text)
  t.settle()
end

local function after(keys)
  retype "for"
  t.keys "C-f"
  t.settle()
  t.ok(popup_open(), "C-f opens the popup before " .. keys)
  t.keys(keys)
  t.settle()
  return t.buffer("work.txt")
end

t.lua [[ ned.opt.completion.keys = "tab_only" ]]
t.eq(after "TAB", "format forest\nforest", "tab_only: TAB inserts the first, the nearest word")
t.eq(after "RET", "format forest\nfor\n", "tab_only: RET is a newline")
t.ok(not popup_open(), "which ended the completion")
t.eq(after "C-RET", "format forest\nforest", "tab_only: C-RET inserts")

t.lua [[ ned.opt.completion.keys = "tab_and_go" ]]
t.eq(after "RET", "format forest\nfor\n", "tab_and_go: no row is current, RET is a newline")
t.eq(after "TAB TAB RET", "format forest\nformat", "TAB moves to the next row, RET inserts it")
t.eq(after "TAB TAB TAB RET", "format forest\nfor\n", "past the last, none is current again")
t.eq(after "C-RET", "format forest\nforest", "tab_and_go: C-RET inserts the first")

t.lua [[ ned.opt.completion.keys = "tab_and_enter" ]]
t.eq(after "RET", "format forest\nforest", "tab_and_enter: RET inserts the first")
t.eq(after "<up> RET", "format forest\nfor\n", "moving above the first row returns to the input")
t.eq(after "C-<home> RET", "format forest\nfor\n", "first on the first row returns to the input")
t.eq(after "C-n C-RET", "format forest\nformat", "C-RET inserts the current row")

t.lua [[ ned.opt.completion.auto = "inline" ]]
retype "for"
t.keys "M-n"
t.settle()
t.expect_echo("Completion suggestion 2 out of 2")
t.keys "TAB"
t.settle()
t.eq(t.buffer("work.txt"), "format forest\nformat", "TAB inserts the suggestion shown")
t.lua [[ ned.opt.completion.auto = "off" ]]

-- A hook can move the window just before RET falls through to the newline command.
t.open(t.file("source.txt", "format forest\nfor for"))
t.lua [[
  ned.opt.completion.keys = "tab_only"
  ned.view.current():set_selections({17, 21})
]]
t.keys "C-f"
t.settle()
t.ok(popup_open())
t.lua [[
  ned.on("command.pre", function()
    local view = ned.view.current()
    view:set_buffer(ned.buffer.get("work.txt"))
    view:set_selections({2, 5})
  end, {once=true})
]]
t.keys "RET"
t.settle()
t.expect_echo "The buffer changed while the edit was prepared"
t.eq(t.lua "return ned.buffer.current().name", "work.txt")
t.expect_text("work.txt", "format forest\nformat")
t.expect_text("source.txt", "format forest\nfor for")

-- Starting a filter after a hook moves point must not absorb the next word.
t.open(t.file("separator.txt", "itemOne\nitem One\nitem One"))
t.lua [[ ned.view.current():set_selections({12, 21}) ]]
t.keys "C-f"
t.settle()
t.ok(popup_open())
t.lua [[
  ned.on("command.pre", function()
    ned.view.current():set_selections({16, 25})
  end, {once=true})
]]
t.keys "M-SPC"
t.settle()
t.ok(not popup_open(), "the new words do not belong to the popup")
t.expect_text("separator.txt", "itemOne\nitem One\nitem One")

-- Another edit can put a new word before the filtered prefix. Even
-- when all three words match the candidate, the new one must survive.
t.open(t.file("changed.txt", "counter\nco\nco"))
t.lua [[ ned.view.current():set_selections({10, 13}) ]]
t.keys "C-f"
t.settle()
t.keys "M-SPC t e r"
t.settle()
t.lua [[ ned.buffer.current():insert(8, "un ") ]]
t.keys "TAB"
t.settle()
t.expect_text("changed.txt", "counter\nun co ter\nco ter")
t.ok(not popup_open())

-- A moved cursor leaves its filter behind. Identical text at the new
-- position belongs to the document and must survive acceptance.
t.open(t.file("moved.txt", "counter\nco\nreal\nother ter"))
t.lua "ned.view.current():set_selections({10,15})"
t.keys "C-f"
t.settle()
t.keys "M-SPC t e r"
t.settle()
t.expect_text("moved.txt", "counter\nco ter\nreal ter\nother ter")
t.lua [[
  local v = ned.view.current()
  v:set_selections({14, v.buffer:len()})
]]
t.keys "TAB"
t.settle()
t.expect_text("moved.txt", "counter\ncounter\nreal\nother ter")
t.eq(t.lua("return ned.view.current():selections()[2].head"), 30)

-- The two heads in c|o|ter must share the primary's filter. A second
-- filter inside that word would change the query or split its suffix.
for primary, filtered in ipairs { "c uoter", "co uter" } do
  local name = "shared" .. primary .. ".txt"
  t.open(t.file(name, "counter\ncoter\nco\nz"))
  t.lua(([[
    ned.view.current():set_selections({9, 10, 16, 18}, {primary = %d})
  ]]):format(primary))
  t.keys "C-f"
  t.settle()
  t.keys "M-SPC u"
  t.settle()
  t.expect_text(name, "counter\n" .. filtered .. "\nco u\nz u")
  t.ok(popup_open())
  t.keys "TAB"
  t.settle()
  t.expect_text(name, "counter\ncounter\ncounter\nz")
  t.keys "C-/"
  t.settle()
  t.expect_text(name, "counter\n" .. filtered .. "\nco u\nz u")
end

-- A filter is shared while typing it. An uncompleted word still owns
-- both original cursors, unless its filter cursor was removed.
for i, expected in ipairs {
  "counter\ncounter!\nab!名d!e",
  "counter\ncounter!\nab名de",
  "counter\nco ter!\nab ter!名d!e",
} do
  local name = "unmatched" .. i .. ".txt"
  t.open(t.file(name, "counter\nco\nab名de"))
  t.lua [[ ned.view.current():set_selections({10, 13, 17}) ]]
  t.keys "C-f"
  t.settle()
  t.keys "M-SPC t e r"
  t.settle()
  t.expect_text(name, "counter\nco ter\nab ter名de")
  if i == 2 then
    t.lua [[ ned.view.current():set_selections({14}) ]]
  end
  t.keys(i == 3 and "C-g" or "TAB")
  t.settle()
  t.type "!"
  t.expect_text(name, expected)
end

-- Closing the popup after a buffer switch restores the shared head
-- to its original selection set, even while that buffer is hidden.
t.open(t.file("hidden.txt", "counter\nco\nab名de"))
t.lua [[ ned.view.current():set_selections({10, 13, 17}) ]]
t.keys "C-f"
t.settle()
t.keys "M-SPC t e r"
t.settle()
t.lua [[ ned.view.current():set_buffer(ned.buffer.get("work.txt")) ]]
t.keys "C-g"
t.settle()
t.lua [[ ned.view.current():set_buffer(ned.buffer.get("hidden.txt")) ]]
t.type "!"
t.expect_text("hidden.txt", "counter\nco ter!\nab ter!名d!e")

-- The shared prefix "count" alone cannot tell whether the "t" already
-- present belongs to the selected name. Wait for the choice.
t.open(t.file("middle.txt", "country counter\ncoter\nco"))
t.lua [[ ned.view.current():set_selections({18, 24}, {primary = 1}) ]]
t.keys "C-f"
t.settle()
t.keys "M-TAB"
t.settle()
t.expect_text("middle.txt", "country counter\ncoter\nco")
t.keys "TAB"
t.settle()
t.expect_text("middle.txt", "country counter\ncounter\ncounter")

-- In c|o|Other, the head matching the primary's co| owns the completion
-- with or without a filter. The earlier head must not leave an extra o.
for i, filter in ipairs { false, true } do
  local name = "compound" .. i .. ".txt"
  t.open(t.file(name, "counter\nco\ncoOther"))
  t.lua [[ ned.view.current():set_selections({10, 12, 13}, {primary=1}) ]]
  t.keys "C-f"
  t.settle()
  if filter then
    t.keys "M-SPC t e r"
    t.settle()
  end
  t.keys "TAB"
  t.settle()
  t.type "!"
  t.expect_text(name, "counter\ncounter!\ncounter!Other")
end

-- The snippet and path providers share the popup. The filename must
-- share one filter, even at a head that no longer matches a snippet.
t.lua [[ ned.snippet.define{ key = "mx", body = "extra" } ]]
t.file("src/model.rs", "")
for _, head in ipairs { 7, 9 } do
  local name = "filename" .. head .. ".txt"
  t.open(t.file(name, "src/mod.rs"))
  t.lua(("ned.view.current():set_selections({5, %d}, {primary=1})"):format(head))
  t.keys "C-f"
  t.settle()
  t.keys "M-SPC e l"
  t.settle()
  t.expect_text(name, "src/m elod.rs")
  t.keys "TAB"
  t.settle()
  t.type "!"
  t.expect_text(name, "src/model.rs!")
end

-- Byte positions on either half of a CRLF denote the same visible EOL.
-- Neither the primary nor a secondary may insert between the two bytes.
t.lua [[ ned.snippet.define{ key = "zzx1", body = "zzx(new)$0" } ]]
for i, case in ipairs {
  { "thi", "thing" },
  { "src/mo", "src/model.rs" },
  { "zzx", "zzx(new)" },
} do
  local prefix, result = case[1], case[2]
  local base = "thing\r\n"
  for primary = 1, 2 do
    local name = ("crlf%d-%d.txt"):format(i, primary)
    local original = base .. (prefix .. "\r\n"):rep(2)
    t.open(t.file(name, original))
    t.lua(("ned.view.current():set_selections({%d, %d}, {primary=%d})"):format(
      #base + #prefix, #original - 1, primary))
    t.keys "C-f"
    t.settle()
    if popup_open() then t.keys "TAB" end
    t.settle()
    t.expect_text(name, base .. (result .. "\r\n"):rep(2))
    t.keys "C-/"
    t.expect_text(name, original)
  end
end
