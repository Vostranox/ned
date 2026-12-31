-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: clip
-- Emacs key sequences include prompt answers and must leave point and focus in the expected place.

local t = ned.test
t.scheme "emacs"

t.file("destination.txt", "other buffer\n")
t.file("side.txt", "beside\n")
t.file("locked.txt", "look\n")
t.open "side.txt"
t.open "destination.txt"
local cases = {
  -- Keys, initial text, point, final text, point, optional observable effect.
  { "C-k C-k", "abc def\nnext", 3, "abcnext", 3, kill = " def\n" },
  { "C-k C-k C-y", "abc def\nnext", 3, "abc def\nnext", 8 },
  { "M-d", "one, two!", 3, "one!", 3, kill = ", two" },
  { "C-SPC M-f C-w", "one two", 0, " two", 0, kill = "one" },
  { "C-SPC M-f M-w", "cat dog", 0, "cat dog", 3, kill = "cat" },
  { "C-= C-= C-w", "a ((b)) c", 4, "a  c", 2, kill = "((b))" },
  { "C-x C-t C-x C-t", "A\nB\nC\n", 2, "A\nB\nC\n", 2 },
  { "C-SPC C-n C-x C-t", "A\nB\nC\n", 2, "A\nB\nC\n", 4, mark = 2, active = true },
  { "C-SPC M-f M-w C-f C-SPC M-f C-w C-y M-y", "cat dog", 0, "cat cat", 7 },
  { "C-SPC M-f C-<insert> C-e S-<insert>", "red blue", 0, "red bluered", 11, kill = "red" },
  { "C-SPC M-f S-<delete>", "red blue", 0, " blue", 0, kill = "red" },
  { "C-e ! C-x C-s", "save\n", 0, "save!\n", 5, saved = true },
  { "C-x b d e s t i n a t i o n . t x t RET", "source", 3, "other buffer\n", 0, buffer = "destination.txt" },
  { "C-x 2", "split", 2, "split", 2, layout = "below" },
  { "C-x 3", "split", 2, "split", 2, layout = "right" },
  { "C-x 5 2", "frame", 0, "frame", 0, new_frame = true },
  { "C-x 2 C-f C-x o", "other", 1, "other", 1, window = 2 },
  { "C-x 3 C-x o C-f C-x 0", "delete", 2, "delete", 2, window = 1 },
  { "C-x 3 C-x o C-f C-x 1", "only", 1, "only", 2, window = 1 },
  { "C-x 3 C-x 2 C-x O", "back", 2, "back", 2, window = 3, count = 3 },
  { "C-x 4 f s i d e . t x t RET", "here", 1, "beside\n", 0, buffer = "side.txt", window = 2 },
  { "C-x 4 C-f s i d e C-g", "stay", 2, "stay", 2, window = 1, prompt = "side" },
  { "C-x 4 b s i d e . t x t RET", "here", 1, "beside\n", 0, buffer = "side.txt", window = 2 },
  { "C-x 4 C-o s i d e . t x t RET", "here", 1, "here", 1, window = 1, count = 2, preview = "side.txt" },
  { "C-x 4 r l o c k e d . t x t RET", "here", 1, "look\n", 0, buffer = "locked.txt", window = 2, locked = true },
  { "C-x C-r s i d e . t x t RET", "here", 1, "beside\n", 0, buffer = "side.txt", window = 1, locked = true },
  { "C-s a b RET C-s C-s RET", "ab xx ab", 0, "ab xx ab", 8 },
  { "C-s a b C-s DEL RET", "ab xx ab", 0, "ab xx ab", 2 },
  { "C-s a b z C-g C-g !", "xx ab", 0, "!xx ab", 1 },
  { "C-s TAB RET", "a\tb", 0, "a\tb", 2 },
  { "C-M-r a . b RET", "xx a-b yy", 9, "xx a-b yy", 3 },
  { "C-M-s a . b RET", "xx a-b yy", 0, "xx a-b yy", 6 },
  { "M-% f o o RET x RET y n y", "foo foo foo", 0, "x foo x", 7 },
  { "M-% C-g", "cancel", 2, "cancel", 2, prompt = "Query replace" },
  { "C-x r t", "no mark", 2, "no mark", 2, echo = "The mark is not set now, so there is no region" },
  { "C-SPC C-n C-f C-f C-x r t X RET", "abcd\nefgh", 1, "aXd\neXh", 6 },
  { "C-SPC C-n C-f C-f C-x r t X RET C-x u", "abcd\nefgh", 1, "abcd\nefgh", 8 },
  { "C-SPC C-n C-f C-f C-x r t C-g", "abcd\nefgh", 1, "abcd\nefgh", 8,
    prompt = "String rectangle (default X)", mark = 1, active = true },
  { "C-SPC C-n C-f C-x r t X RET C-n C-a C-f C-SPC C-n C-f C-x r t RET",
    "abc\ndef\n123\n456", 1, "aXc\ndXf\n1X3\n4X6", 14, mark = 9 },
  { "C-SPC C-p C-b C-b C-x r t x y RET", "abcd\nefgh", 8, "axyd\nexyh", 8 },
  { "C-SPC C-n C-n C-f C-x r t Z RET", "ab12\nx\ncd34", 2, "abZ2\nx Z\ncdZ4", 12 },
  { "C-SPC C-n C-f C-f C-x r k", "abcd\nefgh", 1, "ad\neh", 4, kill = "bc\nfg" },
  { "C-SPC C-n C-f C-x r M-w M-> C-x r y", "abc\ndef", 1, "abc\ndefb\n   e", 13 },
  { "C-SPC C-n C-f C-x r d", "abc\ndef", 1, "ac\ndf", 4 },
  { "C-SPC C-n C-f C-x r c", "abc\ndef", 1, "a c\nd f", 5 },
  { "C-SPC C-n C-f C-x r o", "abc\ndef", 1, "a bc\nd ef", 1 },
  { "C-SPC C-n C-b C-b C-x r o", "abcdef\nghijkl\n", 3, "a  bcdef\ng  hijkl\n", 3 },
  { "C-SPC C-n C-f C-x r t X RET", "山a\n水b", 3, "山X\n水X", 9 },
  { "C-SPC C-n C-f C-f C-x r t X RET", "abc\r\ndef", 1, "aX\r\ndX", 6 },
  { "C-x SPC C-n C-f C-x r s a M-> C-x r i a", "abc\ndef", 1, "abc\ndefb\n   e", 13, mark = 7 },
  { "C-SPC C-n C-f C-x r r a M-> C-x r i a", "abc\ndef", 1, "abc\ndefb\n   e", 13, mark = 7 },
  { "C-SPC M-f C-g C-x r s a M-> C-x r i a", "red blue", 0, "red bluered", 11, mark = 8 },
  { "C-SPC M-f C-x r s a M-> C-x r i a", "red blue", 0, "red bluered", 11, mark = 8 },
  { "C-SPC M-f C-x r SPC a M-> C-x r j a", "red blue", 0, "red blue", 3, mark = 8, active = true },
  { "C-x r SPC a C-f C-x r SPC b M-> C-x r j a C-x r j b", "red blue", 0, "red blue", 1, mark = 8 },
  { "C-SPC M-f C-x r SPC a C-x r j a", "red blue", 0, "red blue", 3, mark = 0, active = true },
  { "C-x r SPC a M-> C-x b s i d e . t x t RET C-x r j a", "red blue", 3, "red blue", 3, mark = 8 },
  { "x C-x u", "undo", 2, "undo", 2 },
  { "M-x m o v e . b u f f e r _ e n d RET", "palette", 0, "palette", 7 },
  { "C-o", "abc", 1, "a\nbc", 1 },
  { "M-u M-l", "one TWO", 0, "ONE two", 7 },
  { "C-SPC M-f C-x C-u", "one two", 0, "ONE two", 3 },
  { "C-SPC M-b C-x C-l", "ONE two", 3, "one two", 0 },
  { "C-h c C-o", "help", 1, "help", 1, echo = "C-o runs the command edit.open_line (found in global, scheme class)" },
  { "M-m m t r", "  leader", 6, "  trleader", 4 },
  { "C-SPC C-n C-x r t X RET", "abc\ndef", 1, "aXbc\ndXef", 7 },
  { "C-SPC M-> C-b C-b C-b C-b C-x r t X RET",
    ("alpha42\n"):rep(9000) .. "omega42", 2, ("alXha42\n"):rep(9000) .. "omXga42", 72003 },
  { "C-M-<backspace>", "a (b c)", 7, "a ", 2 },
}

local function run_case(i, row)
  local keys, before, start, after, finish = (table.unpack or unpack)(row, 1, 5)
  local name = ("example-%d.txt"):format(i)
  local path = t.file(name, before)
  t.open(name)
  t.lua(("ned.view.current():set_selections({%d})"):format(start))
  local window = row.layout and t.lua [[ return ned.window.current().id ]]
  local frame = row.new_frame and t.lua [[ return ned.frame.current().id ]]
  if row.prompt then
    t.keys(assert(keys:match("^(.*) C%-g$")))
    t.settle()
    t.eq(t.lua [[ return ned.view.current().role ]], "prompt", keys)
    t.ok(t.screen():find(row.prompt, 1, true), t.screen())
    t.keys "C-g"
  else
    t.keys(keys)
  end
  t.settle()
  t.eq(t.lua [[ return ned.view.current().buffer.name ]], row.buffer or name, keys)
  t.expect_text(row.buffer or name, after)
  t.eq(t.lua [[ return ned.view.current():selections()[1].head ]], finish, keys)
  t.eq(t.lua [[ return ned.modal.current() ]], "modeless", keys)
  t.eq(t.lua [[ return ned.view.current().role ]], "window", keys)
  if row.mark then
    local selection = t.ext("clip", "state")
    t.eq(selection.mark, row.mark, keys)
    t.eq(selection.active, row.active or false, keys)
    t.eq(selection.rect, false, keys)
  end
  if row.echo then t.expect_echo(row.echo) end
  if row.kill then t.eq(t.ext("clip", "state").ring[1], row.kill, keys) end
  if row.locked then t.ok(t.lua [[ return ned.buffer.current().read_only ]], keys) end
  if row.preview then t.eq(t.lua [[ return ned.window.list()[2].buffer.name ]], row.preview, keys) end
  if row.saved then
    local f = assert(io.open(path, "rb"))
    t.eq(f:read("a"), after, keys)
    f:close()
  end
  if row.new_frame then
    t.eq(t.lua [[ return #ned.frame.list() ]], 2, keys)
    t.ok(t.lua [[ return ned.frame.current().id ]] ~= frame, keys)
    t.keys "C-x 5 0"
    t.settle()
    t.eq(t.lua [[ return ned.frame.current().id ]], frame, keys)
  elseif row.layout then
    t.eq(t.lua [[ return ned.window.current().id ]], window, keys)
    t.eq(t.lua [[ return #ned.window.list() ]], 2, keys)
    t.eq(t.lua [[ return ned.window.list()[2]:geometry().cols < 80 ]], row.layout == "right", keys)
  elseif row.window then
    t.eq(t.lua [[ return #ned.window.list() ]], row.count or row.window, keys)
    t.ok(t.lua(("return ned.window.current() == ned.window.list()[%d]"):format(row.window)), keys)
    if row.buffer and row.window == 2 then
      t.eq(t.lua [[ return ned.window.list()[1].buffer.name ]], name, keys)
    end
  end
end

local failures = {}
for i, row in ipairs(cases) do
  local ok, failure = pcall(run_case, i, row)
  if not ok then
    failures[#failures + 1] = row[1] .. " — " .. tostring(failure)
    t.keys "C-g C-g"
  end
  if row.layout or row.window or not ok then t.keys "C-x 1" end
end
t.ok(#failures == 0, table.concat(failures, "\n"))

t.open(t.file("search.txt", "xx ab"))
t.keys "C-s a b z"
t.expect_echo_match "^abz  Failing"
t.ok(t.lua [[ return ned.keymap.lookup("ESC ESC ESC").undefined ]], "no unconditional search cancel")
t.keys "ESC ESC ESC"
t.eq(t.lua [[ return ned.keymap.lookup("a").cmd ]], "edit.self_insert", "left the search")

local original = t.lua [[ return ned.frame.current().id ]]
t.keys "C-x 3 C-x o"
t.open "destination.txt"
t.eq(t.lua [[ return #ned.window.list() ]], 2)
t.keys "C-x w ^ f"
t.settle()
t.eq(t.lua [[ return #ned.frame.list() ]], 2)
t.ok(t.lua [[ return ned.frame.current().id ]] ~= original, "selected the new frame")
t.eq(t.lua [[ return ned.buffer.current().name ]], "destination.txt")
t.keys "M-x window.pop_in RET"
t.settle()
t.eq(t.lua [[ return #ned.frame.list() ]], 1)
t.eq(t.lua [[ return ned.frame.current().id ]], original)
t.eq(t.lua [[ return #ned.window.list() ]], 2)
t.eq(t.lua [[ return ned.buffer.current().name ]], "destination.txt")
t.keys "C-x o"
t.eq(t.lua [[ return ned.buffer.current().name ]], "search.txt")
t.keys "C-x 1"

t.open(t.file("empty.txt", "abc\ndef"))
t.keys "C-f C-SPC C-n C-f"
t.lua [[ ned.spawn(function() ned.command.run("edit.string_rectangle", { "" }) end) ]]
t.settle()
t.expect_text("empty.txt", "ac\ndf")

t.open(t.file("changed.txt", "abc\ndef"))
t.keys "C-f C-SPC C-n C-f C-x r t X"
t.settle()
t.expect_text("changed.txt", "abc\ndef")
t.lua [[ ned.buffer.get("changed.txt"):insert(0, "new\n") ]]
t.keys "RET"
t.settle()
t.expect_echo "The buffer changed while the edit was prepared"
t.expect_text("changed.txt", "new\nabc\ndef")

for _, keys in ipairs { "C-x b", "C-x 4 b", "C-x 4 C-o" } do
  t.keys(keys)
  t.type "unused-buffer-name"
  t.keys "RET"
  t.settle()
  t.eq(t.lua [[ return ned.view.current().role ]], "prompt", keys)
  t.keys "C-g"
  t.eq(t.lua [[ return #ned.window.list() ]], 1, keys)
  t.eq(t.lua [[ return ned.buffer.current().name ]], "changed.txt", keys)
  t.eq(t.buffer "unused-buffer-name", nil, keys)
end
