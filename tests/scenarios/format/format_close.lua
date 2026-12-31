-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc
-- Closing a buffer stops its running formatter.

local t = ned.test
t.scheme "emacs"
local script = t.proc.script(t.file("slow-formatter", "#!/bin/sh\nexec sleep 60\n"))
t.lua(([[ ned.opt.format.with = "formatter"; ned.opt.format.clang_format_program = %q ]]):format(script))
t.open(t.file("main.cpp", "int main() {}\n"))
local baseline = #t.proc.jobs()
t.keys "M-x format.buffer RET"
local function formatting()
  for _, label in ipairs(t.proc.jobs()) do
    if label:match("^format with ") then return true end
  end
end
for _ = 1, 200 do
  t.advance(10)
  if formatting() then break end
  t.proc.run("sleep", "0.02")
end
t.ok(formatting(), "formatter is running before the close")
t.lua [[ ned.spawn(function() ned.buffer.get("main.cpp"):kill() end) ]]
t.settle()
t.eq(t.lua [[ return ned.buffer.get("main.cpp") ~= nil ]], false)
t.ok(t.proc.wait_idle(5000), "closing the buffer ended its formatter")
t.eq(#t.proc.jobs(), baseline)
