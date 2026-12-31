-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- The interrupt key stops a visit of an old line, and git.find_file, while Git is silent.
local t = ned.test
local script = t.file("held-git", [[
case " $* " in *" blame "*" --contents "*) : > .git/contents ;; esac
if test -f .git/hold; then
  case " $* " in
    *"$(cat .git/hold)"*)
      : > .git/entered
      while test -f .git/hold; do sleep 0.05; done ;;
  esac
fi
]])
t.lua(([[
  ned.opt.git.gutter = false
  ned.opt.git.diff_text = "git"
  ned.opt.git.program = %q
]]):format(t.proc.script(script, "before_git")))
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
local hold, entered = g.dir .. "/.git/hold", g.dir .. "/.git/entered"

local function current()
  return t.lua "return ned.buffer.current().name"
end

-- Hold Git before it runs the command containing `held`.
local function held_git(held, visit)
  os.remove(entered)
  local file = assert(io.open(hold, "w"))
  file:write(held)
  file:close()
  visit()
  local running = false
  for _ = 1, 200 do
    t.advance(100)
    local reached = io.open(entered)
    if reached then
      reached:close()
      running = true
      break
    end
    t.git.wait(50)
  end
  t.ok(running, "the visit reached " .. held .. "\n" .. t.screen())
end

local function stopped(held, visit, from, blob)
  t.record_screens()
  held_git(held, visit)
  t.keys "C-g"
  t.ok(t.git.wait(5000), "the key stops Git while it is silent: " .. held)
  assert(os.remove(hold))
  t.settle()
  t.eq(current(), from)
  for _, screen in ipairs(t.screens()) do
    t.ok(not screen:find(blob, 1, true), screen)
  end
end

t.keys "M-x git.status_dwim RET"
t.ok(t.git.wait(20000))
t.keys "M-4"
t.ok(t.git.wait(20000))
g.point("demo", "-line 30")
local function visit()
  t.keys "RET"
end
stopped(" cat-file ", visit, "demo", "a.txt @ ")
stopped(" ls-tree ", visit, "demo", "a.txt @ ")
visit()
g.wait(function() return current():find("a.txt @ ", 1, true) end, "visiting the old line again")
t.eq(t.lua "return ned.buffer.current():line(30)", "line 30")

t.open(g.dir .. "/a.txt")
local function find_file()
  g.command("git.find_file")
  g.selected("main")
  t.keys "RET"
  g.selected("a.txt")
  t.keys "RET"
end
stopped(" cat-file ", find_file, "a.txt", "a.txt @ main")
stopped(" diff --no-ext-diff ", find_file, "a.txt", "a.txt @ main")
find_file()
g.wait(function() return current() == "a.txt @ main" end, "finding the file again")

-- Stop the root check before Git offers a file or opens either side.
g.command("git.compare_commit")
g.selected("main")
t.type "v1.0"
g.selected("v1.0")
stopped(" cat-file commit ", visit, "a.txt @ main", "a.txt @ v1.0")

-- A slow visit finishes in the window that requested it, even after focus moves.
t.keys "C-x 1 C-x 2 C-x o"
t.open(g.dir .. "/README.md")
g.command("jump.clear")
t.keys "C-x o"
g.command("jump.clear")
local blob = current()
local from = t.lua "origin = ned.window.current(); return origin:selections()[1].head"
held_git(" diff --no-ext-diff ", function() g.command("git.blob_visit_file") end)
t.advance(250)
t.keys "C-x o"
t.eq(current(), "README.md")
assert(os.remove(hold))
g.wait(function() return t.lua "return origin.buffer.name" == "a.txt" end, "the visit in the original window")
t.eq(current(), "README.md")
g.command("jump.back")
t.expect_echo "No earlier jump"
t.keys "C-x o"
t.eq(current(), "a.txt")
g.command("jump.back")
t.eq(current(), blob)
t.eq(t.lua("return ned.view.current():selections()[1].head"), from)
g.command("jump.forward")
t.keys "C-x 1"
g.wait(function() return current() == "a.txt" end, "working file before history")
local function previous()
  g.command("git.blob_previous")
end
stopped(" --follow ", previous, "a.txt", "a.txt @ ")
held_git(" --follow ", previous)
t.advance(1000)
t.open(g.dir .. "/README.md")
g.wait(function() return current() == "README.md" end, "switched files while Git waits")
assert(os.remove(hold))
t.ok(t.git.wait(20000))
t.eq(current(), "README.md", "late history leaves the new file in the window")

-- The merge base still hears quit after the input gate opens.
held_git(" merge-base ", function()
  g.command("git.compare_range")
  g.wait(function() return t.screen():find("Compare range or commit", 1, true) end, "the range prompt")
  t.type "HEAD~1...HEAD"
  t.keys "RET"
end)
t.advance(1000)
t.keys "C-g"
t.ok(t.git.wait(5000), "quit stopped the silent merge-base lookup")
assert(os.remove(hold))
t.eq(current(), "README.md")

-- Blame must read the text from before the insertion, even after a save.
local path = g.dir .. "/src/lib.rs"
t.open(path)
t.ok(t.git.wait(20000))
held_git(" blame ", function() g.command("blame.line_toggle") end)
t.eq(io.open(g.dir .. "/.git/contents"), nil, "a clean file needs no upload")
t.lua [[ ned.buffer.current():insert(0, "// new\n") ]]
t.keys "C-x C-s"
g.wait(function()
  local file = assert(io.open(path, "r"))
  local first = file:read("l")
  file:close()
  return first == "// new"
end, "saved before blame reads the file")
assert(os.remove(hold))
t.ok(t.git.wait(20000))
assert(io.open(g.dir .. "/.git/contents")):close()
t.lua [[ ned.view.current():set_selections({7}) ]]
g.command("blame.copy_hash")
t.eq(t.lua "return ned.kill.get()", g.git("rev-list", "--max-parents=0", "HEAD"), "the original first line")

held_git(" blame ", function() t.keys "SPC m f B - w w" end)
t.lua [[ ned.kill.new("newer copy") ]]
assert(os.remove(hold))
t.ok(t.git.wait(20000))
t.eq(t.lua("return ned.kill.get()"), "newer copy", "a late blame cannot overwrite the clipboard")

t.keys "SPC m f b"
t.ok(t.git.wait(20000))
held_git(" blame ", function() t.keys "B - w w" end)
t.lua [[ ned.view.current():set_selections({ ned.buffer.current():text():find("helper()", 1, true) - 1 }) ]]
t.keys "w"
t.eq(t.lua("return ned.kill.get()"), "newer copy", "the old chunks cannot answer a second copy")
assert(os.remove(hold))
t.ok(t.git.wait(20000))
t.eq(t.lua("return ned.kill.get()"), g.git("rev-parse", "HEAD"), "only the last requested line is copied")
t.keys "q"

-- A second menu must not replace the ref chosen for a pending removal.
g.git("notes", "add", "-m", "Keep", "HEAD~1")
g.git("notes", "--ref=review", "add", "-m", "Remove", "HEAD~1")
g.command("git.status_dwim")
t.ok(t.git.wait(20000))
t.keys "T"
t.ok(t.git.wait(20000))
t.keys "- r"
t.ok(t.git.wait(20000))
t.type "refs/notes/review"
g.selected("refs/notes/review")
t.keys "RET"
t.ok(t.git.wait(20000))
t.keys "r"
g.wait(function() return t.screen():find("Remove notes", 1, true) end, "the note target")
t.type "HEAD~1"
held_git(" --end-of-options HEAD~1 ", function() t.keys "RET" end)
t.advance(1000)
t.keys "d s"
g.wait(function() return current() == "diff: demo" end, "another menu command")
assert(os.remove(hold))
t.ok(t.git.wait(20000))
t.eq(g.git("notes", "show", "HEAD~1"), "Keep")
t.ok(t.git.git(g.dir, "notes", "--ref=review", "show", "HEAD~1").code ~= 0)

-- A different window buffer's point falls inside the two-byte é in the message.
t.keys "q"
g.point("demo", "Head:     main")
t.keys "M-w"
t.ok(t.git.wait(20000))
local draft = "# é.txt\n"
t.open(t.file("COMMIT_EDITMSG", draft))
g.wait(function() return current() == "COMMIT_EDITMSG" and t.buffer("COMMIT_EDITMSG") == draft end, "the draft opens")
held_git(" --format=%h%x00%H%x00%s ", function() t.keys "C-c C-w" end)
t.advance(1000)
t.lua [[
  local v = ned.view.current()
  v:set_buffer(ned.buffer.get("a.txt"))
  v:set_selections({3})
]]
assert(os.remove(hold))
t.ok(t.git.wait(20000))
t.eq(t.buffer("COMMIT_EDITMSG"), draft)
t.eq(t.lua("return ned.view.current():selections()[1].head"), 3)
t.lua [[ ned.view.current():set_buffer(ned.buffer.get("COMMIT_EDITMSG")) ]]
t.keys "C-c C-w"
t.ok(t.git.wait(20000))
t.ok(t.buffer("COMMIT_EDITMSG"):find("[1: ", 1, true), "the copied revision is still available")
