-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Keep the display clock independent of Git's wall-clock time while an external edit is read.
-- ext: git
local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")
-- The fixture's own configuration names programs, which run only in a trusted project.
t.lua(("ned.opt.project.trusted_dirs = { %q }"):format(dir))
local function write(path, contents)
  local f = assert(io.open(dir .. "/" .. path, "wb"))
  assert(f:write(contents))
  f:close()
end
local function read(path)
  local f = io.open(path, "rb")
  if not f then return end
  local contents = f:read("a")
  f:close()
  return contents
end
local trace = t.file("trace/git.log", "")
t.lua(("ned.env.set('GIT_TRACE', %q)"):format(trace))
local function status_runs()
  local _, n = read(trace):gsub("trace: built%-in: git status ", "")
  return n
end

local file = dir .. "/README.md"
local original = assert(read(file))
-- Hold only the full scan. A path-limited read of README.md can still finish.
write(".git/info/attributes", "b.py filter=gate\n")
write(".git/gate.sh", [[
if test -s .git/hold; then
  printf entered > .git/entered
  n=0
  while test -s .git/hold && test "$n" -lt 500; do sleep .02; n=$((n+1)); done
fi
cat
]])
local config = t.git.git(dir, "config", "filter.gate.clean", "sh .git/gate.sh")
t.eq(config.code, 0, config.stderr)
-- A clean file sharing the index timestamp can trigger unrelated background scans.
local fixed = t.git.git(dir, "update-index", "--assume-unchanged", "src/lib.rs")
t.eq(fixed.code, 0, fixed.stderr)
local repo = t.git.open(dir)
t.open(file)
t.keys "M-x git.status_dwim RET"
t.ok(t.git.wait(20000))
t.keys "M-2"
t.ok(t.git.wait(20000))
local pos = assert(("\n" .. t.buffer("demo")):find("\nmodified   a.txt\n", 1, true))
t.lua(("ned.view.current():set_selections({%d})"):format(pos - 1))
t.settle()

local function until_shown(check, what)
  for _ = 1, 300 do
    t.advance(0)
    if check() then return end
    t.git.wait_idle(repo, 10)
  end
  error(what .. "\n" .. t.screen())
end

local function body(screen)
  return assert(screen:match("^(.*\n)[^\n]*\n[^\n]*\n$"))
end

local function refresh(contents, count, burst)
  local runs = status_runs()
  local before = t.screen()
  local echo = t.echo()
  -- Removing a marker on Windows would delay later events while the watcher waits for a possible move.
  write(".git/entered", "")
  write(".git/hold", "hold")
  t.record_screens()
  t.record_cursor()
  t.record_rows()
  write("README.md", contents)
  if burst then
    for _ = 1, 3 do
      t.ext("watch", "inject", file, "modified")
      t.advance(15)
    end
    t.ext("watch", "inject", file, "renamed", file .. "~")
  end
  t.ok(t.ext("watch", "wait_idle"))
  t.advance(100)
  until_shown(function() return read(dir .. "/.git/entered") == "entered" end, "the external edit reaches Git")
  until_shown(function() return t.buffer("README.md") == contents end, "the open README auto-reverts")
  t.advance(299)
  t.git.wait_idle(repo, 10)
  t.advance(0)
  t.eq(t.screen(), before, "the whole old frame stays visible below the delay")
  if not burst then
    t.advance(1)
    until_shown(function() return t.screen():find("git status", 1, true) end, "the slow read is marked")
    t.advance(500)
    t.eq(t.echo(), echo, "a slow automatic refresh leaves the echo area alone")
    t.ok(not (t.buffer("Messages") or ""):find("Running git status", 1, true))
  end
  write(".git/hold", "")
  t.ok(t.git.wait_idle(repo, 20000))
  t.ok(t.git.wait(20000))
  if burst then
    t.ok(t.ext("watch", "wait_idle"))
    t.advance(500)
    t.ok(t.git.wait(20000))
  end
  local after = t.screen()
  local frames, cursors = t.screens(), t.cursor_lines()
  local rows = t.row_hashes()
  t.eq(#frames, #cursors, "one cursor sample per frame")
  t.eq(#frames, #rows, "one set of drawn rows per frame")
  t.ok(#rows[1] > 0, "the selected status window has rows")
  t.eq(status_runs() - runs, 1, "one git status for the external write")
  t.ok(after:match("⊙ README%.md +%+" .. count .. "%f[%D]"), "the new count is visible:\n" .. after)
  t.ok(after ~= before and not after:find("git status", 1, true), after)
  t.eq(after:match("^[^\n]*"), before:match("^[^\n]*"), "the top row stays on the same item")
  local changed = false
  for i, frame in ipairs(frames) do
    t.ok(cursors[i]:find("a.txt", 1, true), ("frame %d cursor: %s"):format(i, cursors[i]))
    changed = changed or frame == after
    local marked = frame:find("git status", 1, true) and body(frame) == body(before)
    t.ok(frame == after or (not changed and (frame == before or marked)),
      ("intermediate frame %d/%d\n%s"):format(i, #frames, frame))
    local expected_rows = rows[changed and #rows or 1]
    t.eq(#rows[i], #expected_rows, "all rows are present")
    for j, hash in ipairs(rows[i]) do
      t.eq(hash, expected_rows[j], ("frame %d row %d keeps its text and styles"):format(i, j))
    end
  end
  t.ok(changed, "the recording includes the complete new frame")
end

refresh(original .. "one\n", 1, true)
refresh(original .. "one\ntwo\nthree\n", 3, false)

write(".git/entered", "")
write(".git/hold", "hold")
t.keys "g"
until_shown(function() return read(dir .. "/.git/entered") == "entered" end, "manual refresh reaches Git")
t.advance(500)
t.ok((t.echo() or ""):find("Running git status", 1, true), t.screen())
write(".git/hold", "")
t.ok(t.git.wait(20000))
t.ok(not (t.echo() or ""):find("Running git status", 1, true), t.screen())
