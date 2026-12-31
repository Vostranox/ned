-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- In normal state a digit followed by a command must not edit half a byte.
local t = ned.test
t.scheme "ned-adv360"
local path = t.file("letter.bin", "A")
local function bytes()
  local file = assert(io.open(path, "rb"))
  local text = file:read("a")
  file:close()
  return text
end

t.lua(([[ ned.spawn(function() ned.command.run("hex.find_file", { %q }) end) ]]):format(path))
t.settle()
t.eq(t.lua "return ned.modal.current()", "normal")
t.keys "5 n"
t.eq(t.lua "return ned.buffer.current().modified", false)
t.eq(t.lua "return ned.view.current():selections()[1].head", 10)
t.keys "C-x C-s"
t.settle()
t.eq(bytes(), "A")

t.keys "t"
t.eq(t.lua "return ned.modal.current()", "insert")
t.keys "5 a C-x C-s"
t.settle()
t.eq(bytes(), "Z")
