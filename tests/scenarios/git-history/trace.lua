-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

-- Line history follows the selected range through commits that changed it.

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.prompt.inline_reveal = "always" ]]

local function git(dir, ...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, "git " .. table.concat({ ... }, " ") .. ": " .. out.stderr)
  return out.stdout
end

local file = t.file("trace/a.txt", "l1\nl2\nl3\n")
local dir = file:match("^(.*)/a%.txt$")
git(dir, "init", "-q")
git(dir, "-c", "user.name=T", "-c", "user.email=t@example.invalid", "add", "a.txt")
git(dir, "-c", "user.name=T", "-c", "user.email=t@example.invalid", "commit", "-qm", "one")
t.file("trace/a.txt", "l1\nL2\nl3\n")
git(dir, "-c", "user.name=T", "-c", "user.email=t@example.invalid", "commit", "-qam", "two")

-- Both commands must trace line 2 of the commit, now line 3 in the buffer.
t.file("trace/a.txt", "inserted\nl1\nL2\nl3\n")
t.open(file)
t.lua [[ local v = ned.view.current(); v:set_selections({ v.buffer:pos { line = 3, col = 0 } }) ]]
t.keys "M-x"
t.type "git.log_line"
t.keys "RET"
local picked = ""
for _ = 1, 200 do
  t.git.wait(100)
  t.settle()
  picked = t.lua "local s = ned.picker.session(); return s and s.current" or ""
  if picked:find("two", 1, true) then break end
end
t.ok(picked:find("two", 1, true), "the picker traces L2: " .. picked)
t.keys "C-g"
t.settle()
t.keys "M-x"
t.type "git.log_trace"
t.keys "RET"
local log = ""
for _ = 1, 200 do
  t.git.wait(100)
  t.settle()
  log = t.buffer("log: trace") or ""
  if log:find("\n+l2\n", 1, true) then
    break
  end
end
local two = log:find("two", 1, true)
local one = log:find("one", 1, true)
t.ok(two and one and two < one, "both commits, newest first:\n" .. log)
local under_two = log:sub(two, one)
t.ok(under_two:find("@@ -2,1 +2,1 @@", 1, true), "the traced hunk under its commit:\n" .. log)
t.ok(under_two:find("\n-l2\n+L2\n", 1, true), "its - and + lines:\n" .. log)
t.ok(log:sub(one):find("\n+l2\n", 1, true), "the first commit adds the line:\n" .. log)

-- Log patches have line tints but no diff model for word or syntax highlighting.
for _, scheme in ipairs { "emacs", "ned-adv360" } do
  t.scheme(scheme)
  t.settle()
  t.keys "D t"
  t.expect_echo_match("hunk refinement is not available here")
  t.keys "T"
  t.expect_echo_match("syntax highlighting is not available here")
  t.keys "C-q"
  t.settle()
  t.ok(t.lua [[
    for _, d in ipairs(ned.decor.namespace("git-diff-look"):get(ned.buffer.current())) do
      if d.kind == "line_face" and d.face == "git-diff-added-line" then return true end
    end
    return false
  ]], "the added line keeps its tint")
end

local removed = assert(log:find("-l2", two, true))
t.lua(("ned.view.current():set_selections({%d})"):format(removed - 1))
t.keys "M-w"
t.ok(t.git.wait(20000))
t.eq(t.lua "return ned.kill.get()", git(dir, "rev-parse", "HEAD"):match("%x+"), "commit containing the patch")
t.keys "RET"
t.git.wait(20000)
t.eq(t.lua "return ned.buffer.current():text()", git(dir, "show", "HEAD^:a.txt"), "removed line in its parent")
t.keys "q"
t.settle()
t.eq(t.lua "return ned.buffer.current().name", "log: trace")
t.eq(t.lua "return ned.view.current():selections()[1].head", removed - 1)

local function locked_trace(line)
  t.open(file)
  t.lua(("local v = ned.view.current(); v:set_selections({ v.buffer:pos { line = %d, col = 0 } })"):format(line))
  t.keys "SPC m f t"
  t.ok(t.git.wait(20000))
  t.keys "L b"
  t.ok(t.git.wait(20000))
  return t.lua "return ned.buffer.current():text()"
end
t.ok(locked_trace(2):find("\n+l1\n", 1, true))
t.ok(locked_trace(3):find("\n+L2\n", 1, true), "a second line has its own locked trace")
