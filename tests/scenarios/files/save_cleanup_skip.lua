-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Modes on the trim exclusion list keep trailing blanks on save, including Markdown by default.

local t = ned.test
t.scheme "ned-adv360"
local md = t.file("n.md", "line one\n")
local txt = t.file("w.txt", "abc\n")

local function disk(path)
  local f = io.open(path, "rb"); local text = f:read("a"); f:close()
  return text
end

local function save_with(text)
  t.lua(("local b = ned.buffer.current(); b:replace(0, #b:text(), %q)"):format(text))
  t.keys "C-x C-s"
  t.settle()
end

t.open "n.md"
save_with "hard  \nbreak\n"
t.eq(disk(md), "hard  \nbreak\n", "Markdown keeps its trailing blanks by default")

t.lua "ned.opt.whitespace.trim_skip_modes = {}"
save_with "hard  \nbreak  \n"
t.eq(disk(md), "hard\nbreak\n", "with no mode listed, Markdown is trimmed too")

t.lua 'ned.opt.whitespace.trim_skip_modes = { "text" }'
t.open "w.txt"
save_with "abc  \n"
t.eq(disk(txt), "abc  \n", "a listed mode keeps its blanks")
