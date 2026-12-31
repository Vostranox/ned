-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git
-- Line blame follows new commits and preserves the clipboard on uncommitted lines.

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("changes")
local function active()
  return t.lua [[
    for _, mode in ipairs(ned.buffer.current().minors) do
      if mode == "git-blame-line" then return true end
    end
    return false
  ]]
end
t.open(dir .. "/a.txt")
t.git.wait(20000)
t.ok(not active(), "blame line is off by default")
local ok, err = t.config [[ ned.opt.git.blame_line = true ]]
t.ok(ok, err)
t.open(dir .. "/src/lib.rs")
for _ = 1, 100 do
  t.git.wait(200)
  t.settle()
  if (t.echo() or ""):find("Initial commit", 1, true) then break end
end
t.ok(active(), "the option enables the minor mode on a new repository file")
local root = t.git.git(dir, "rev-list", "--max-parents=0", "HEAD")
local head = t.git.git(dir, "rev-parse", "HEAD")
t.eq(root.code, 0, root.stderr)
t.eq(head.code, 0, head.stderr)
t.ok(root.stdout ~= head.stdout, "the first line belongs to an earlier commit")
local sha = root.stdout:gsub("%s+$", "")
t.ok((t.echo() or ""):find(sha:sub(1, 7), 1, true), "the echo identifies the current line's commit")
t.keys "SPC m f B w"
t.eq(t.lua "return ned.kill.get()", sha, "the copy command uses the full hash")
t.eq(t.echo(), sha, "the copy says what it copied")

t.lua [[ ned.buffer.current():insert(0, "// a note\n") ]]
t.lua [[ ned.view.current():set_selections({0}) ]]
t.settle()
t.eq(t.echo(), "Not Yet Committed", "a line put in has no commit")
t.keys "C-x C-s"
t.eq(t.git.git(dir, "commit", "-q", "-a", "-m", "Add a note").code, 0)
for _ = 1, 100 do
  t.git.wait(200)
  t.settle()
  if (t.echo() or ""):find("Add a note", 1, true) then break end
end
t.ok((t.echo() or ""):find("Add a note", 1, true), "after the commit the line names it: " .. (t.echo() or ""))
t.keys "M-x blame.line_toggle RET"
t.eq(t.lua "return ned.buffer.current().name", "lib.rs", "the toggle returned to the source buffer")
t.ok(not active(), "the mode toggles off in this buffer")
local link = dir .. "-link"
t.symlink(dir, link, true)
t.open(link .. "/new.txt")
for _ = 1, 100 do
  t.git.wait(200)
  if t.echo() == "Not Yet Committed" then break end
end
t.ok(active(), "a new file inside the repository can use blame line")
t.eq(t.echo(), "Not Yet Committed", "untracked lines have no commit")
t.keys "SPC m f B w"
t.eq(t.lua "return (ned.kill.get())", sha, "an uncommitted line preserves the previous clipboard value")
local outside = t.file("elsewhere/plain.txt", "hello\n")
t.open(outside)
t.git.wait(20000)
t.settle()
t.ok(not active(), "the option skips files outside repositories")
