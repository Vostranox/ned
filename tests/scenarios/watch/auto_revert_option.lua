-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- With auto-revert off, a disk change shows a banner and leaves the buffer intact.

local t = ned.test
t.scheme "ned-adv360"
local path = t.file("a.txt", "one\n")
t.open "a.txt"
t.ok(t.ext("watch", "wait_idle"), "the file is watched")
t.settle()

local function rewrite(text)
  local f = assert(io.open(path, "wb")); f:write(text); f:close()
  t.ext("watch", "inject", path, "modified")
  t.ok(t.ext("watch", "wait_idle"), "the hub passed the change on")
  t.advance(400)
  t.settle()
end

rewrite "two\n"
t.expect_text("a.txt", "two\n")
t.eq(t.lua "return ned.buffer.current().modified", false, "in step with the file")

t.lua [[ ned.option.set("file.auto_revert", false, { buffer = ned.buffer.current() }) ]]
rewrite "three\n"
t.expect_text("a.txt", "two\n")
t.ok(t.screen():find("a.txt changed on disk by external", 1, true), "the banner: " .. t.screen())
t.keys "C-c m l"
t.settle()
t.expect_text("a.txt", "three\n")
t.eq(t.lua "return ned.buffer.current().modified", false, "C-c m l took the file's text")
t.ok(not t.screen():find("changed on disk", 1, true), "and the banner went")

t.keys "M-x file.auto_revert_toggle RET"
t.expect_echo "Auto-Revert mode enabled in current buffer"
rewrite "four\n"
t.expect_text("a.txt", "four\n")
