-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "emacs"
t.lua [[ ned.opt.prompt.layout = "list" ]]
t.file(".project", "")
t.file("fruit.txt", "red APPLE\nred APRICOT\n")
t.open(t.file("notes.txt", ""))

t.keys "M-x"
t.settle()
t.record_screens()
t.keys "f i l e . s a v"
t.settle()
local final = assert(t.screen():match("Run command%s+(%d+/%d+)"))
for _, frame in ipairs(t.screens()) do
  local count = frame:match("file%.sav%s+Run command%s+(%d+/%d+)")
  if count then t.eq(count, final, frame) end
end
t.keys "C-g"

t.keys "M-s r"
t.type "red"
t.advance(300)
t.settle()
t.ok(t.screen():find("APRICOT", 1, true), t.screen())
t.record_screens()
t.keys "SPC a p p"
local pending = t.screen()
t.ok(pending:find("red app", 1, true) and not pending:find("APRICOT", 1, true), pending)
t.ok(not pending:find("1/2", 1, true), pending)
t.advance(300)
t.settle()
for _, frame in ipairs(t.screens()) do
  t.ok(not (frame:find("red app", 1, true) and frame:find("APRICOT", 1, true)), frame)
end
t.record_screens()
t.keys "C-. E"
t.settle()
for _, frame in ipairs(t.screens()) do
  t.ok(not frame:find("Results [0]", 1, true), frame)
end
t.ok(t.screen():find("APPLE", 1, true), t.screen())
