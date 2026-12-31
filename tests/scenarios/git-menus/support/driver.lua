-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "ned-adv360"
local h = { dir = t.git.fixture("demo") }

function h.git(...)
  local out = t.git.git(h.dir, ...)
  t.eq(out.code, 0, table.concat({ ... }, " ") .. ": " .. out.stderr)
  return (out.stdout:gsub("\n$", ""))
end

function h.settle()
  t.ok(t.git.wait(20000), "the repository and the git buffers settle")
end

function h.press(keys)
  t.keys(keys)
  h.settle()
end

function h.status()
  t.git.open(h.dir)
  t.open(h.dir .. "/a.txt")
  h.press "M-x git.status_dwim RET"
end

function h.answer(text)
  if text ~= "" then
    t.type(text)
    t.settle()
  end
  h.press "RET"
end

-- A multi-step command can leave the repository idle between two Git calls.
function h.eventually(check, what)
  for _ = 1, 100 do
    if check() then return end
    h.settle()
    t.settle()
  end
  t.ok(check(), what .. "\n" .. t.screen())
end

function h.menu()
  return t.buffer("menu") or "<no menu>"
end

return h
