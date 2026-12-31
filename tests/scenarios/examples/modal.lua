-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The modal example combines normal-state edits with a leader key for project search.

local t = ned.test
t.scheme "emacs"
local ok, err = t.config(t.key_example "modal")
t.ok(ok, err)
t.settle()

t.file(".project", "")
t.open(t.file("notes.txt", "one two three\nfour\nfive\n"))
t.eq(t.lua [[ return ned.modal.current() ]], "normal")
t.keys "w"
t.eq(t.lua [[ return ned.view.current():selections()[1].head ]], 4)
t.keys "d w"
t.expect_text("notes.txt", "one three\nfour\nfive\n")
t.keys "d b"
t.expect_text("notes.txt", "three\nfour\nfive\n")
t.keys "d $"
t.expect_text("notes.txt", "\nfour\nfive\n")
t.keys "j d d"
t.expect_text("notes.txt", "\nfive\n")
t.keys "z"
t.expect_text("notes.txt", "\nfive\n", "an unbound letter in normal state")
t.keys "i X ESC"
t.eq(t.lua [[ return ned.modal.current() ]], "normal")
t.expect_text("notes.txt", "\nXfive\n")
t.keys "u"
t.expect_text("notes.txt", "\nfive\n")
t.keys "j $ b ESC l"
local head = "return ned.view.current():selections()[1].head"
t.eq(t.lua(head), 2, "ESC in normal state takes no second key")
t.eq(t.lua [[ return ned.keymap.lookup("SPC s h").cmd ]], "grep.here")
t.keys "SPC s h"
t.settle()
t.ok(t.lua [[ return ned.picker.session() ~= nil ]], "the leader searches this directory")
t.keys "C-g"

t.open(t.file("counted.txt", "one two three\nfour five six\n"))
t.keys "v ESC j C-2 d w"
t.expect_text("counted.txt", "one two three\nsix\n")

t.open(t.file("rectangle.txt", "abcd\n  efgh"))
t.keys "C-x SPC d w"
t.expect_text("rectangle.txt", "cd\nefgh")

t.open(t.file("old.txt", "alpha\nbeta\ngamma\n"))
t.open(t.file("live.txt", "alpha\ngamma\n"))
t.lua [[
  ned.opt.compare.layout = "inline"
  ned.spawn(function() ned.command.run("compare.buffers", { "old.txt", "live.txt" }) end)
]]
t.settle()
t.keys "j"
for _, keys in ipairs { "d $", "C-2 d $" } do
  t.keys(keys)
  t.expect_echo_match("The old lines are read%-only")
  t.expect_text("live.txt", "alpha\ngamma\n")
  t.ok(t.screen():find("old 2:0", 1, true), "the cursor stays on beta")
end
