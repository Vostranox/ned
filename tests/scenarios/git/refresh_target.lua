-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- A refresh must preserve the command's target when nothing changed and
-- refuse staging when the files, marks or hunk contents have changed.
-- ext: git
local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")
local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, out.stderr)
  return out.stdout
end
local repo = t.git.open(dir)
t.open(dir .. "/README.md")
t.keys "M-x git.status_dwim RET"
t.ok(t.git.wait(20000))

t.ext("git", "hold_display", true)
t.keys "r"
for _ = 1, 200 do
  t.git.wait_idle(repo, 100)
  t.settle()
  if t.buffer("menu") then break end
end
t.ok((t.buffer("menu") or ""):find("interactively", 1, true), t.screen())
t.keys "- i"
t.ok(t.lua("return table.concat(ned.menu.args(), ' ')"):find("--interactive", 1, true), t.screen())
t.keys "q"
t.ext("git", "hold_display", false)
t.ok(t.git.wait(20000))

t.keys "M-2"
t.ok(t.git.wait(20000))

local function go(line)
  local at = assert(("\n" .. t.buffer("demo")):find("\n" .. line .. "\n", 1, true))
  t.lua(("ned.view.current():set_selections({%d})"):format(at - 1))
  t.settle()
end

local function write(contents)
  local f = assert(io.open(dir .. "/a.txt", "wb"))
  assert(f:write(contents))
  f:close()
  t.ok(t.ext("watch", "wait_idle"))
  t.advance(100)
  t.ok(t.git.wait_idle(repo, 20000))
  t.settle()
end

local function stage_while_held(contents, cursor, check)
  local index = git("diff", "--cached")
  local before = t.screen()
  t.ext("git", "hold_display", true)
  t.record_cursor()
  write(contents)
  check(t.buffer("demo"))
  t.eq(t.screen(), before, "the replacement rows are still being decorated")
  t.keys "s"
  local refusal = t.echo() or ""
  local held = t.cursor_lines()
  t.ok(#held > 0)
  for _, line in ipairs(held) do
    t.ok(line:find(cursor, 1, true), line)
  end
  -- Keep type-ahead in the picker. Otherwise the s in settings.reload
  -- can stage a different file as the refresh finishes.
  t.keys "M-x"
  t.ok(t.lua "return ned.picker.session() ~= nil", t.echo())
  t.type "settings.reload"
  t.eq(t.lua "return ned.picker.session().input", "settings.reload")
  t.keys "C-g"
  t.keys "M-x git.stage RET"
  t.expect_echo_match "The section is changing"
  t.ok(t.git.wait_idle(repo, 20000))
  t.eq(git("diff", "--cached"), index, "the index stays unchanged while the old rows are displayed")
  t.record_cursor()
  t.ext("git", "hold_display", false)
  t.ok(t.git.wait(20000))
  t.eq(git("diff", "--cached"), index, "redisplay must not replay the refused command")
  t.ok(refusal:find("The section is changing", 1, true), refusal)
  local ready = t.cursor_lines()
  return ready[#ready]
end

local original = git("show", ":a.txt")
local edited = original:gsub("line 30\n", "line 30 changed\n")
local function restore(mark)
  go "modified   a.txt"
  if mark then
    t.keys ";"
    t.settle()
  end
  local ready = stage_while_held(original, mark and "⊙ b.py " or "⊙ a.txt ", function(live)
    t.ok(not live:find("modified   a.txt", 1, true), live)
  end)
  t.ok(ready:find("⊙ b.py ", 1, true), t.screen())
end
restore(false)
write(edited)
t.ok(t.git.wait(20000))
restore(true)
t.keys "s"
t.ok(t.git.wait(20000))
t.eq(git("diff", "--name-only"), "", "staging works once b.py is displayed")

-- The heading and its offset stay the same while the added line changes.
write(edited)
t.ok(t.git.wait(20000))
t.keys "M-4"
t.ok(t.git.wait(20000))
local heading = "@@ -27,7 +27,7 @@ line 26"
go(heading)
t.lua "ned.view.current():recenter()"
t.settle()
t.ok(t.screen():find("line 30 changed", 1, true), t.screen())
local replacement = edited:gsub("line 30 changed", "line 30 changed again")
local ready = stage_while_held(replacement, "line 26", function(live)
  t.ok(live:find(heading, 1, true) and live:find("+line 30 changed again", 1, true), live)
end)
t.ok(ready:find("line 26", 1, true) and t.screen():find("line 30 changed again", 1, true), t.screen())
t.keys "s"
t.ok(t.git.wait(20000))
t.eq(git("show", ":a.txt"), replacement, "stage the new hunk once it is visible")
