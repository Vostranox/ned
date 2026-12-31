-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc, pointer, watch

-- Hold the two independent reads in either order while reusing the revision window.
local t = ned.test
t.resize(138, 52)
local script = t.file("hold-revision", [[
case " $* " in
  *" show "*" -p "*) part=patch ;;
  *" log --no-walk "*) part=card ;;
  *" diff --ita-invisible-in-index --cached "*) part=staged ;;
  *" diff "*" --ignore-all-space "*) part=space ;;
  *" diff "*" -- b.py "*) part=filter ;;
  *" show -s --format=%H%n%P%n%s "*) part=stash ;;
  *) part= ;;
esac
if test -n "$part" && test -f "$0.$part"; then
  echo "$*" > "$0.$part.started"
  while test -f "$0.$part"; do sleep .02; done
fi
]])
t.lua(("ned.opt.git.gutter = false; ned.opt.git.program = %q"):format(t.proc.script(script, "before_git")))
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
local log, revision = "log: linear", "revision: linear"
local a, b = "src/lib.rs", "README.md"
local function body(screen)
  return assert(screen:match("^(.*\n)[^\n]*\n[^\n]*\n$"))
end

local function windows(layout)
  -- Cursor blinking and spinner styles can change without moving a window.
  return (layout:match("^(.-) styles="):gsub("%[.-%]", ""))
end

local function select_commit(subject)
  t.lua "log:select()"
  g.point(log, subject)
  t.settle()
end

local function hold(part)
  os.remove(script .. "." .. part .. ".started")
  t.file(script .. "." .. part, "")
end

local function started(part, oid)
  g.wait(function()
    local f = io.open(script .. "." .. part .. ".started")
    if not f then return false end
    local line = f:read()
    f:close()
    return line and line:find(oid, 1, true)
  end, "Git started reading " .. part)
end

local function release(part)
  assert(os.remove(script .. "." .. part))
end

local function stop(part, command)
  t.keys "$"
  g.point("process: linear", "run git " .. command .. " --no-ext-diff")
  t.keys "k"
  g.wait(function() return t.screen():find("Kill git " .. command .. " ", 1, true) end, "stop the patch")
  t.keys "y"
  t.keys "q"
  t.ok(t.git.wait(5000), "the stopped patch settles without another read")
  release(part)
  t.ok(t.git.wait(20000))
end

local first = g.git("rev-parse", "HEAD")
local second = g.git("rev-parse", "HEAD^")
g.command("git.log_current")
g.point(log, second:sub(1, 7) .. " Update readme")
t.lua "log = ned.view.current()"
-- No revision window yet. Movement and Enter still belong to the log.
hold("patch")
t.record_screens()
t.keys "RET"
started("patch", second)
t.keys ". RET"
started("patch", first)
t.eq(t.lua("return ned.buffer.current().name"), log)
release("patch")
t.ok(t.git.wait(20000))
for _, screen in ipairs(t.screens()) do
  t.ok(not body(screen):find(b, 1, true), screen)
  if screen:find(revision, 1, true) then t.ok(body(screen):find(a, 1, true), screen) end
end
t.ok(t.buffer(revision):find(a, 1, true), t.screen())
select_commit("Update readme")
local old, rows = t.buffer(revision), body(t.screen())
t.ok(rows:find(a, 1, true), rows)
hold("patch")
t.record_screens()
t.record_rows()
t.keys "RET"
started("patch", second)
t.advance(500)
g.wait(function() return t.screen():find("git .-\226[\160-\163].") end, "the slow Git spinner")
local waiting = t.buffer(revision)
release("patch")
t.ok(t.git.wait(20000))
local frames, layouts = t.screens(), t.ext("pointer", "layouts")
t.eq(#frames, #layouts)
local switched = false
for i, screen in ipairs(frames) do
  local content = body(screen)
  if content:find(b, 1, true) then
    switched = true
    t.ok(not content:find(a, 1, true), screen)
  else
    t.ok(not switched, screen)
    t.eq(content, rows, "old patch until the first new file, frame " .. i)
    t.eq(windows(layouts[i]), windows(layouts[1]), "window and scroll, frame " .. i)
    t.ok(screen:find(log, 1, true), screen)
  end
end
t.ok(switched and t.buffer(revision):find("+more", 1, true), t.screen())
t.eq(waiting, old, "the old patch stays usable during the read")

t.scheme "emacs"
select_commit("Update readme")
local function patch(screen)
  return body(screen):match("(1 file .-more)\n")
end
rows = assert(patch(t.screen()))
t.record_screens()
t.keys "RET"
t.ok(t.git.wait(20000))
for _, screen in ipairs(t.screens()) do
  -- Point can reveal the otherwise folded full object ID.
  t.eq(patch(screen), rows, "same commit")
end

-- A card still in flight must neither delay the patch nor leave decorations from its predecessor.
select_commit("Add helper")
hold("card")
t.record_screens()
t.keys "RET"
started("card", first)
g.wait(function() return body(t.screen()):find(a, 1, true) end, "patch before the card")
release("card")
t.ok(t.git.wait(20000))
for _, screen in ipairs(t.screens()) do
  local content = body(screen)
  t.ok(content:find(a, 1, true) or content:find(b, 1, true), screen)
  if content:find(a, 1, true) and not content:find("Follows", 1, true) then
    t.ok(not content:find("◇", 1, true), screen)
  end
end

-- The next visit supersedes the pending one without sending the next keys to the diff.
select_commit("Update readme")
hold("patch")
t.record_screens()
t.keys "RET"
started("patch", second)
select_commit("Initial commit")
t.keys "RET"
started("patch", g.git("rev-parse", "HEAD~2"))
release("patch")
t.ok(t.git.wait(20000))
for _, screen in ipairs(t.screens()) do
  local content = body(screen)
  t.ok(content:find(a, 1, true) or content:find("a.txt", 1, true), screen)
end
t.ok(t.buffer(revision):find("\nnew file +a%.txt\n"), t.screen())

-- A stopped argument change has no rows, even though the commit card is cached.
t.scheme "ned-adv360"
t.lua "ned.window.delete_others()"
old = t.buffer(revision)
hold("patch")
t.keys "D -w g"
started("patch", "--ignore-all-space")
stop("patch", "show")
t.eq(t.buffer(revision), old, "stopping a refresh keeps the installed patch")

-- The index starts clean. Staging on the source heading would stage both files.
t.lua [[ ned.opt.git.diff_text = "git" ]]
t.open(g.dir .. "/README.md")
t.file(g.dir .. "/a.txt", (g.git("show", "HEAD:a.txt"):gsub("line 3\n", "changed in a\n")) .. "\n")
t.file(g.dir .. "/b.py", "old value in b\n")
g.command("git.status_dwim")
g.point("linear", "Unstaged changes (2)")
t.lua "status = ned.view.current()"
t.keys "d w"
local diff = "diff: linear"
g.point(diff, "+changed in a")
t.lua "status:select()"
g.point("linear", "Unstaged changes (2)")
hold("space")
t.keys "d -w u"
started("space", "--ignore-all-space")
t.eq(t.lua("return ned.buffer.current().name"), "linear")
t.keys "s"
t.expect_echo "The diff is still loading"
release("space")
t.ok(t.git.wait(20000))
t.eq(g.git("diff", "--cached"), "", "type-ahead must not stage the status heading")
t.lua "ned.window.delete_others()"
t.keys "D -w g"
t.ok(t.git.wait(20000))

-- Changing flags in place must also block a macro trying to stage the old hunk.
g.point(diff, "+changed in a")
hold("space")
t.lua [[ ned.macro.define("stage_hunk", "D -w -W g s", { key = "<f8>" }) ]]
t.keys "<f8>"
started("space", "--ignore-all-space")
t.expect_echo "The diff is still loading"
t.eq(g.git("diff", "--cached"), "", "the macro left the index clean during the read")
release("space")
t.ok(t.git.wait(20000))
g.point(diff, "+changed in a")
t.keys "s"
t.expect_echo "Show whitespace changes before applying this diff"
t.eq(g.git("diff", "--cached"), "", "neither patch can be staged with whitespace hidden")
t.keys "D -w -W g"
t.ok(t.git.wait(20000))

local function limit_to_b()
  g.point(diff, "+changed in a")
  t.keys "D F"
  g.selected("a.txt")
  t.type "b.py"
  g.selected("b.py")
  t.keys "RET"
end

-- The visible hunk still belongs to a.txt while the filter is loading.
hold("filter")
limit_to_b()
started("filter", "b.py")
old = t.buffer(diff)
t.keys "s"
t.expect_echo "The diff is still loading"
stop("filter", "diff")
t.eq(t.buffer(diff), old, "cancelling also restores the unfiltered request")
t.eq(g.git("diff", "--cached"), "", "the preceding hunk was not staged")
limit_to_b()
t.ok(t.git.wait(20000))
t.ok(not t.buffer(diff):find("changed in a", 1, true), t.screen())
t.keys "D F"
g.point(diff, "+changed in a")
t.file(g.dir .. "/b.py", "new value in b\n")
t.keys "g"
g.point(diff, "+new value in b")
t.ok(t.git.wait(20000))
old = t.buffer(diff)
hold("filter")
t.record_screens()
t.keys "D F"
started("filter", "b.py")
t.advance(500)
t.eq(t.buffer(diff), old, "the old filtered result cannot replace a newer snapshot")
release("filter")
t.ok(t.git.wait(20000))
for _, screen in ipairs(t.screens()) do
  t.ok(not body(screen):find("old value in b", 1, true), screen)
end
t.ok(t.buffer(diff):find("+new value in b", 1, true), t.screen())
t.ok(not t.buffer(diff):find("changed in a", 1, true), t.screen())

-- A rescan of the previously empty index is still pending when we switch sides.
t.keys "D F"
g.point(diff, "+changed in a")
hold("staged")
g.git("add", "--", "a.txt")
t.keys "g"
started("staged", "--cached")
t.record_screens()
t.keys "d s"
t.advance(500)
t.ok(t.buffer(diff):find("+new value in b", 1, true), t.screen())
release("staged")
t.ok(t.git.wait(20000))
for _, screen in ipairs(t.screens()) do
  local content = body(screen)
  if content:find("Staged changes", 1, true) then t.ok(content:find("changed in a", 1, true), screen) end
end
t.ok(t.buffer(diff):find("Staged changes", 1, true), t.screen())
t.ok(t.buffer(diff):find("+changed in a", 1, true), t.screen())

-- The index can change during the first scan, before a diff window is visible.
t.lua "ned.window.delete_others()"
local dir = t.git.fixture("demo"):gsub("\\", "/")
t.open(dir .. "/a.txt")
hold("staged")
g.command("git.diff_staged")
started("staged", "--cached")
t.file(dir .. "/README.md", "staged while reading\n")
t.eq(t.git.git(dir, "add", "README.md").code, 0)
t.ext("watch", "inject", dir .. "/.git/index", "modified")
t.ok(t.ext("watch", "wait_idle"))
t.advance(500)
release("staged")
g.point("diff: demo", "+staged while reading")

-- A directory row identifies a file even though the listing visits no file itself.
t.lua "ned.window.delete_others()"
t.lua(("ned.dir.open(%q)"):format(dir))
t.settle()
local listing = t.lua "folder = ned.view.current(); return folder.buffer.name"
g.point(listing, "a.txt")
local function file_diff(needle)
  t.lua [[ ned.spawn(function() ned.command.run("git.diff_buffer_file") end) ]]
  g.wait(function() return body(t.screen()):find(needle, 1, true) end, "diff should show " .. needle)
  t.ok(t.git.wait(20000))
end
file_diff("line 3 changed")
t.lua "folder:select()"
g.point(listing, "b.py")
t.record_screens()
file_diff("return 10")
for _, screen in ipairs(t.screens()) do
  local content = body(screen)
  t.ok(content:find("line 3 changed", 1, true) or content:find("return 10", 1, true), screen)
end
t.ok(body(t.screen()):find("return 10", 1, true), t.screen())

-- Leaving the stash list during parent lookup must cancel the read before it opens a window.
t.lua "ned.window.delete_others()"
t.open(dir .. "/a.txt")
g.command("git.stash_list")
g.point("stashes: demo", "WIP stash")
hold("stash")
t.keys "RET"
started("stash", "--format=%H%n%P%n%s")
t.advance(500)
t.open(dir .. "/README.md")
t.ok(t.git.wait(5000), "leaving the source stops the lookup")
release("stash")
t.ok(t.git.wait(20000))
t.eq(t.lua("return ned.buffer.current().path"), dir .. "/README.md")
t.ok(not t.buffer("stash: demo"), "the abandoned stash never opened")
