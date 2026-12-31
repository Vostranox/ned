-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- Hold the upstream row above the tag while the user opens a fold and scrolls.
local t = ned.test
t.scheme "ned-adv360"
t.resize(120, 30)
local dir = t.git.fixture("demo")
local script = t.file("slow-git", [[
case " $* " in
  *" for-each-ref "*" refs/heads/main "*)
    : > "$0.entered"
    while test -f "$0.hold"; do sleep .02; done ;;
esac
]])
local hold = script .. ".hold"
assert(io.open(hold, "w")):close()
t.lua(("ned.opt.git.gutter = false; ned.opt.git.program = %q"):format(t.proc.script(script, "before_git")))
local repo = t.git.open(dir)
t.open(dir .. "/a.txt")

local function wait_for(check)
  for _ = 1, 500 do
    t.advance(20)
    if check() then return end
    t.git.wait_idle(repo, 20)
  end
  error(t.screen())
end

local function body(screen)
  return assert(screen:match("^(.*\n)[^\n]*\n[^\n]*\n$"))
end

local function spinning()
  local mode = t.screen():match("\n([^\n]*)\n[^\n]*\n$")
  return mode:find("git .-\226[\160-\163].")
end

t.record_screens()
t.keys "M-x git.status_dwim RET"
wait_for(function()
  local f = io.open(script .. ".entered")
  if not f then return false end
  f:close()
  local screen = t.screen()
  return screen:find("v1.0 (2)", 1, true) and screen:find("⊕ new.txt", 1, true)
    and screen:find("▶ Unstaged changes  2", 1, true)
    and screen:find("▶ Staged changes  1", 1, true)
end)
t.advance(300)
wait_for(spinning)
local first = t.screens()

local function position(line)
  return assert(("\n" .. t.buffer("demo")):find("\n" .. line .. "\n", 1, true)) - 1
end
local function go(line)
  t.lua(("ned.view.current():set_selections({%d})"):format(position(line)))
  t.settle()
end
go "Unstaged changes (2)"
t.keys "TAB"
wait_for(function() return t.screen():find("⊙ a.txt", 1, true) end)
local tag = "Tag:      v1.0 (2)"
t.lua(("ned.view.current():set_selections({%d, %d}, {primary=2})"):format(position(tag), position("modified   b.py")))
t.resize(120, 9)
t.lua "ned.view.current():recenter()"
t.settle()
local before = body(t.screen())
t.record_screens()
t.record_cursor()
assert(os.remove(hold))
t.ok(t.git.wait(20000))
t.ok(t.buffer("demo"):find("Merge:    origin/main Upstream change", 1, true))
t.eq(t.lua("return ned.view.current():selections()[1].head"), position(tag), "point stays on the tag")
t.keys "g"
t.ok(t.git.wait(20000))
local frames, cursors = t.screens(), t.cursor_lines()
for i, frame in ipairs(frames) do
  t.ok(cursors[i]:find("⊙ b.py", 1, true), cursors[i])
  t.eq(body(frame), before, ("frame %d keeps the same rows and folds"):format(i))
end
t.ok(not spinning(), t.screen())

-- Compare with the final listing at the original size and fold level.
t.resize(120, 30)
go "Unstaged changes (2)"
t.keys "TAB"
t.ok(t.git.wait(20000))
t.lua "ned.view.current():set_selections({0})"
t.settle()
local final = "\n" .. body(t.screen()):gsub(" +", " ")
t.ok(final:match("^\nHead +main Add helper\n"), final)
local seen, previous = false, {}
for i, frame in ipairs(first) do
  local mode = frame:match("\n([^\n]*)\n[^\n]*\n$")
  if seen or mode:find(" demo ", 1, true) then
    seen = true
    local rows = body(frame):gsub(" +", " ")
    t.ok(rows:match("^Head main"), frame)
    local current = {}
    for row in rows:gmatch("[^\n]+") do
      t.ok(row == "Head main" or final:find("\n" .. row .. "\n", 1, true),
        ("unexpected row in frame %d: %s\n%s"):format(i, row, frame))
      if row ~= "Head main" then current[row] = true end
    end
    for row in pairs(previous) do t.ok(current[row], ("lost %s in frame %d"):format(row, i)) end
    previous = current
  end
end
t.ok(seen, "status showed the head before the upstream arrived")
