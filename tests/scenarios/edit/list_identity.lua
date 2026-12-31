-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- List commands leave unrelated buffers with the same name intact.

local t = ned.test
t.scheme "ned-adv360"
for _, kind in ipairs { "jobs", "agents" } do
  t.open(t.file(kind, "important\n"))
  t.lua(([[ ned.buffer.current().kind = %q ]]):format(kind))
end
t.open(t.file("other", ""))
t.lua [[ ned.buffer.current().name = "renamed" ]]
t.settle()
for _, kind in ipairs { "jobs", "agents" } do
  t.eq(t.buffer(kind), "important\n")
  t.keys("M-x " .. kind .. ".list RET")
  t.eq(t.buffer(kind), "important\n")
  t.ok(t.buffer(kind .. "<2>"))
end
