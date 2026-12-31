-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Keys typed during a slow clipboard read wait for the paste. The interrupt key stops the wait.

local t = ned.test
t.scheme "emacs"
t.file("a.txt", "")
t.open "a.txt"

t.ext("clip", "slow", 350)

-- Type the next keys after the usual input delay but before the clipboard replies.
local function keys_meanwhile(reader, later)
  t.keys(reader)
  t.advance(250)
  t.keys(later)
  t.ext("clip", "wait")
end

t.ext("clip", "copy_elsewhere", "foreign")
keys_meanwhile("C-y", "M-x file.new RET")
t.ok(t.lua [[ return ned.buffer.current().name ]] ~= "a.txt", "the new document opened")
t.eq(t.lua [[ return ned.buffer.current():text() ]], "", "and is empty")
t.eq(t.lua [[ return ned.buffer.get("a.txt"):text() ]], "foreign", "the paste went into its own document")

t.ext("clip", "copy_elsewhere", "other")
keys_meanwhile("C-y", "C-g")
t.eq(t.lua [[ return ned.buffer.current():text() ]], "", "a stopped paste inserts nothing")
t.keys "C-y"
t.ext("clip", "wait")
t.eq(t.lua [[ return ned.buffer.current():text() ]], "other", "and leaves the text to the next one")

t.ext("clip", "copy_elsewhere", "found")
keys_meanwhile("C-s C-y", "1")
t.ok(t.screen():find("found1", 1, true), t.screen())
t.keys "RET"
keys_meanwhile("M-y", "f o C-g")
t.eq(t.lua [[ return ned.buffer.current():text() ]], "other", "quitting discards the picker's query")
t.ext("clip", "copy_elsewhere", "newest")
keys_meanwhile("M-y", "n e w")
t.keys "RET"
t.eq(t.lua [[ return ned.buffer.current():text() ]], "othernewest", "the keys chose the kill")
