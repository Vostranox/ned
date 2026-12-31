-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: git

-- Adv360 marks determine which files stage, even across status sections.

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("staging")
t.open(dir .. "/a.txt")
t.keys "M-x git.status_dwim RET"
t.ok(t.git.wait(20000), "the status settles")
t.keys "C-x 1 M-2"
t.ok(t.git.wait(20000), "the files show")

for key, cmd in pairs { [";"] = "git.mark", ["M-u"] = "git.unmark", ["M-U"] = "git.unmark_all" } do
  t.eq(t.lua(("return ned.keymap.lookup(%q).cmd"):format(key)), cmd, key .. " in the status buffer")
end
t.ok(t.lua [[return ned.keymap.lookup("M-m").cmd]] ~= "git.mark", "M-m stays the leader")

local function at(text)
  local found = ("\n" .. t.buffer("staging")):find("\n" .. text .. "\n", 1, true)
  t.ok(found, "no line " .. text)
  return found - 1
end

local function go(text)
  t.lua(("ned.view.current():set_selections({%d})"):format(at(text)))
end

local function line()
  return t.lua [[
    local b, v = ned.buffer.current(), ned.view.current()
    return b:line(b:line_col(v:selections()[1].head).line)
  ]]
end

go "new.txt"
t.keys ";"
t.eq(line(), "tmpdir/", "; moves to the next file")
t.keys "; M-u"
t.eq(line(), "tmpdir/", "the last file keeps point; M-u unmarks it")
go "modified   b.py"
t.keys "; s"
t.ok(t.git.wait(20000), "the stage settles")
local out = t.git.git(dir, "diff", "--cached", "--name-only")
t.eq(out.code, 0, out.stderr)
t.eq(out.stdout, "b.py\nnew.txt\n", "s stages the marked files only")
local status = t.buffer("staging")
t.ok(status:find("\nUntracked files (1)\ntmpdir/\n", 1, true), status)
t.ok(status:find("\nUnstaged changes (1)\nmodified   a.txt\n", 1, true), "only a.txt stays unstaged")
