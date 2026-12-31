-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc
-- Status commands must wait for the data they need and refuse bulk writes after a failed read.

local t = ned.test
t.scheme "ned-adv360"
local file = t.file("changes/tracked", "original\n")
local dir = file:match("^(.*)/tracked$")
local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, out.stderr)
  return out.stdout
end
git("init", "-q", "-b", "main")
git("add", "tracked")
git("commit", "-qm", "Base")
t.file("changes/tracked", "index\n")
git("add", "tracked")
t.file("changes/tracked", "worktree\n")

local wrapper = t.file("held-reads", [[
case " $* " in
  *" diff --ita-invisible-in-index --cached "*) gate="$0.staged" ;;
  *" diff --ita-visible-in-index "*) gate="$0.unstaged" ;;
  *" status -z --porcelain=v2 "*) gate="$0.status" ;;
  *" status --porcelain=v2 -z --no-renames --branch "*) gate="$0.bulk" ;;
  *) exit 0 ;;
esac
if test -f "$gate"; then
  : > "$gate.entered"
  while test -f "$gate"; do sleep .02; done
fi
if test -f "$gate.fail"; then cat "$gate.fail" >&2; exit 1; fi
]])
for _, name in ipairs {".staged", ".status"} do
  assert(io.open(wrapper .. name, "wb")):close()
end
t.lua(("ned.opt.git.program = %q"):format(t.proc.script(wrapper, "before_git")))
local repo = t.git.open(dir)
t.ok(t.git.wait(20000))
t.open(file)
t.keys "M-x git.status_dwim RET"
local function until_shown(check, step)
  for _ = 1, 600 do
    t.advance(step or 20)
    if check() then return end
    t.git.wait_idle(repo, 10)
  end
  error(t.screen())
end
local function body() return t.buffer("changes") or "" end
local function at(line)
  local pos = assert(("\n" .. body()):find("\n" .. line .. "\n", 1, true))
  t.lua(("ned.view.current():set_selections({%d})"):format(pos - 1))
  t.settle()
end
local function entered(name)
  local f = io.open(wrapper .. name .. ".entered", "rb")
  if f then f:close() end
  return f ~= nil
end
local function screen_has(text)
  return t.screen():find(text, 1, true)
end

until_shown(function() return screen_has("⊙ tracked") end)
at("modified   tracked")
t.keys "TAB"
until_shown(function() return entered(".staged") and t.screen():match("\n +1 +index\n") end)
at("-index")
t.keys "RET"
until_shown(function() return t.lua("return ned.buffer.current().name") ~= "changes" end)
t.eq(t.lua("return ned.buffer.current().name"), "tracked @ index")
t.eq(t.buffer("tracked @ index"), "index\n")
t.keys "M-x git.status_dwim RET"
until_shown(function() return t.lua("return ned.buffer.current().name") == "changes" end)

-- The bulk guard can ask while the staged patch is still being read.
assert(io.open(wrapper .. ".bulk", "wb")):close()
at("Unstaged changes (1)")
t.keys "s"
t.advance(100)
until_shown(function() return entered(".bulk") and screen_has("Reading Git changes") end)
t.eq(git("show", ":tracked"), "index\n")
assert(os.remove(wrapper .. ".bulk"))
until_shown(function() return screen_has("Stage all changes? (y or n)") end)
t.keys "n"
assert(os.remove(wrapper .. ".staged"))
t.eq(git("show", ":tracked"), "index\n")

at("modified   tracked")
t.keys "k"
t.advance(100)
until_shown(function() return screen_has("Reading Git changes") end)
t.advance(500)
t.keys "C-g"
assert(os.remove(wrapper .. ".status"))
t.ok(t.git.wait(20000))
t.ok(not screen_has('(y or n)'), "cancelling the waiting discard leaves no prompt")

assert(os.remove(wrapper .. ".status.entered"))
assert(io.open(wrapper .. ".status", "wb")):close()
at("modified   tracked")
t.keys "g k"
t.advance(100)
until_shown(function() return entered(".status") and screen_has("Reading Git changes") end)
assert(os.remove(wrapper .. ".status"))
until_shown(function() return screen_has('Discard unstaged changes in "tracked"? (y or n)') end)
t.keys "y"
t.ok(t.git.wait(20000))
t.eq(git("diff", "--name-only"), "")
t.eq(git("show", ":tracked"), "index\n")

git("restore", "--staged", "tracked")
t.keys "g"
t.ok(t.git.wait(20000))
t.eq(t.git.snapshot(repo).staged, 0)

-- If status fails, an empty cached diff must not trigger the Commit All prompt.
t.file(wrapper .. ".bulk.fail", "commit read failed\n")
t.keys "c c"
until_shown(function() return (t.buffer("Messages") or ""):find("commit read failed", 1, true) end)
t.ok(not screen_has("Commit all changes to tracked files?"), t.screen())
assert(os.remove(wrapper .. ".bulk.fail"))
t.keys "g"
t.ok(t.git.wait(20000))

-- Quit a read that would write without asking, before the notice's timer runs.
assert(os.remove(wrapper .. ".bulk.entered"))
assert(io.open(wrapper .. ".bulk", "wb")):close()
t.keys "S"
until_shown(function() return entered(".bulk") end, 0)
t.ok(not screen_has("Reading Git changes"), t.screen())
t.keys "C-g"
assert(os.remove(wrapper .. ".bulk"))
t.ok(t.git.wait_idle(repo, 20000))
t.advance(0)
t.ok(t.git.wait(20000))
t.eq(git("diff", "--cached", "--name-only"), "")

assert(os.remove(wrapper .. ".bulk.entered"))
assert(io.open(wrapper .. ".bulk", "wb")):close()
at("Unstaged changes (1)")
t.keys "g s"
t.advance(100)
until_shown(function() return entered(".bulk") and screen_has("Reading Git changes") end)
assert(os.remove(wrapper .. ".bulk"))
t.ok(t.git.wait(20000))
t.eq(git("diff", "--cached", "--name-only"), "tracked\n")
t.ok(not screen_has("Reading Git changes"), t.screen())
git("restore", "--staged", "tracked")
t.keys "g"
t.ok(t.git.wait(20000))
t.eq(t.git.snapshot(repo).staged, 0)
assert(os.remove(wrapper .. ".bulk.entered"))
assert(io.open(wrapper .. ".bulk", "wb")):close()
git("add", "tracked")
t.file("changes/tracked", "more work\n")
t.keys "g S"
t.advance(100)
until_shown(function() return entered(".bulk") and screen_has("Reading Git changes") end)
assert(os.remove(wrapper .. ".bulk"))
until_shown(function() return screen_has("Stage all changes? (y or n)") end)
t.keys "n"
t.ok(t.git.wait(20000))
t.eq(git("show", ":tracked"), "index\n")

-- A failed status read cannot authorize a bulk write from the retained diff.
t.file("changes/tracked", "after discard\n")
assert(os.remove(wrapper .. ".bulk.entered"))
assert(io.open(wrapper .. ".bulk", "wb")):close()
t.file(wrapper .. ".bulk.fail", "bulk read failed\n")
t.keys "g"
t.ok(t.git.wait(20000))
at("Unstaged changes (1)")
t.keys "s"
t.advance(100)
until_shown(function() return entered(".bulk") and screen_has("Reading Git changes") end)
assert(os.remove(wrapper .. ".bulk"))
t.ok(t.git.wait(20000))
t.ok((t.buffer("Messages") or ""):find("bulk read failed", 1, true), t.screen())
t.ok(not screen_has("Stage all changes? (y or n)"), t.screen())
t.eq(git("show", ":tracked"), "index\n")

assert(os.remove(wrapper .. ".bulk.fail"))
file = t.file("placement/only", "staged\n")
dir = file:match("^(.*)/only$")
git("init", "-q", "-b", "main")
git("add", "only")
assert(io.open(wrapper .. ".unstaged", "wb")):close()
t.file(wrapper .. ".unstaged.fail", "unstaged read failed\n")
repo = t.git.open(dir)
t.ok(t.git.wait(20000))
t.open(file)
t.keys "M-x git.status_dwim RET"
until_shown(function()
  return entered(".unstaged") and (t.buffer("placement") or ""):find("Staged changes (1)", 1, true)
end)
local function point()
  return t.lua [[local b = ned.buffer.current()
    return b:line(b:line_col(ned.view.current():selections()[1].head).line)]]
end
t.ok(not point():find("only", 1, true), t.screen())
assert(os.remove(wrapper .. ".unstaged"))
t.ok(t.git.wait(20000))
t.ok(t.git.snapshot(repo).error, "the unstaged read failed")
t.eq(point(), "new file   only", t.screen())
