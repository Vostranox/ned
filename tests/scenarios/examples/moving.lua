-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: clip
-- The movement example changes selection and subword display without changing the text.

local t = ned.test
t.scheme "emacs"
local ok, err = t.config(t.key_example "moving")
t.ok(ok, err)
t.settle()

local sample = "foo.bar  fooBar(x)"
t.open(t.file("words.c", sample))
local function point(at)
  t.lua(("ned.view.current():set_selections({%d}, {region='inactive'})"):format(at))
end
local function select_to(key, from, to, why)
  point(from)
  t.keys(key)
  local s = t.ext("clip", "state")
  t.ok(s.active, why)
  t.eq(s.mark, from, why)
  t.eq(s.head, to, why)
end

t.eq(t.lua [[ return ned.opt.editing.word_style ]], "vim")
t.eq(t.lua [[ return ned.opt.editing.subwords ]], "motion")
select_to("M-f", 0, 3, "select foo")
t.keys "<right>"
local state = t.ext("clip", "state")
t.eq(state.active, false, "right ends the selection")
t.eq(state.head, 3)
select_to("M-e", 4, 7, "select to the end of bar")
select_to("M-b", 9, 4, "select back to the start of bar")

for _, row in ipairs {
  { "emacs", 4, 16 }, { "vim", 3, 15 }, { "helix", 3, 15 }, { "whitespace", 9, 18 },
} do
  local style, first, second = row[1], row[2], row[3]
  for _, parts in ipairs { "off", "motion", "visual", "on" } do
    t.lua(([[ ned.opt.editing.word_style = %q; ned.opt.editing.subwords = %q ]]):format(style, parts))
    t.settle()
    local why = style .. " with " .. parts
    local split = style ~= "whitespace" and (parts == "motion" or parts == "on")
    select_to("M-f", 0, first, why)
    select_to("M-f", 9, split and 12 or second, why)
    t.eq(t.screen():find("foo_Bar", 1, true) ~= nil, parts == "visual" or parts == "on", why)
    t.expect_text("words.c", sample, why)
  end
end
