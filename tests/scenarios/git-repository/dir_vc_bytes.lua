-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

-- Dired stages the selected path even when another name displays the same replacement character.
local t = ned.test
if t.windows then return end
local dir = t.git.fixture("demo", "clean")
local raw, lookalike = "name-" .. string.char(255), "name-�"

local function write(folder, name, text)
  local f = io.open(folder .. "/" .. name, "wb")
  if not f then return false end
  assert(f:write(text))
  f:close()
  return true
end

-- macOS refuses names that are not UTF-8.
if not write(dir, raw, "the raw one\n") then return end
write(dir, lookalike, "x\n")

local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, out.stderr)
  return out.stdout
end

local function eventually(check, what)
  for _ = 1, 200 do
    t.git.wait(50)
    t.settle()
    if check() then return end
  end
  error(what .. "\n" .. t.screen() .. "\n" .. git("status", "--porcelain"))
end

local function next_action(size)
  t.settle()
  t.lua(([[
    local b = ned.buffer.current()
    for _, e in ipairs(ned.dir.entries(b, 1, b:line_count())) do
      if e.name:find("^name%%-") and e.size == %d then
        ned.view.current():set_selections({ e.start + e.cols.name[1] })
      end
    end
  ]]):format(size))
  t.keys "M-x"
  t.type "dir.git_menu"
  t.keys "RET"
  t.settle()
  t.keys "n"
end

t.lua(([[ ned.dir.open(%q) ]]):format(dir))
next_action(12)
eventually(function() return git("diff", "--cached", "--name-only"):find('"name-\\377"', 1, true) end,
  "the raw name is staged")
t.eq(git("diff", "--cached", "--name-only"), '"name-\\377"\n', "and nothing else")
t.ok(tostring(t.echo()):find('Staged "name-\\377"', 1, true), "the message names it: " .. tostring(t.echo()))
