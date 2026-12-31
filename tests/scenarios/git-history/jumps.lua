-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

-- Follow a commit, a file in its diffstat, then the file itself.
local t = ned.test
t.resize(110, 38)
local dir = t.git.fixture("linear")

local function visit(keys)
  t.keys(keys)
  t.ok(t.git.wait(20000), keys)
end

local function place()
  return t.lua "return ned.buffer.current().name .. ':' .. ned.view.current():selections()[1].head"
end

local function round_trip(from)
  local to = place()
  t.keys "M-x jump.back RET"
  t.eq(place(), from, "back to the row visited")
  t.keys "M-x jump.forward RET"
  t.eq(place(), to, "forward to the target")
end

for _, scheme in ipairs { "emacs", "ned-adv360" } do
  t.scheme(scheme)
  t.open(dir .. "/a.txt")
  visit("M-x git.log_current RET")
  local log = t.buffer("log: linear")
  t.lua(("ned.view.current():set_selections({%d})"):format(#log))
  local blank = place()
  visit("RET")
  t.eq(place(), blank, "there is no commit on the blank final row")
  local commit = assert(log:find("\n%x+ Initial commit "))
  t.lua(("ned.view.current():set_selections({%d})"):format(commit))
  local row = place()
  visit("C-RET")
  t.eq(place(), row, "there is no worktree file on this commit row")
  visit("RET")
  local name = "revision: linear"
  t.eq(t.lua("return ned.buffer.current().name"), name)
  local text = assert(t.buffer(name))
  round_trip(row)

  -- The newline's one-based index is the following row's zero-based offset.
  local file = assert(text:find("\nb%.py +|"))
  local diff = assert(text:find("\nnew file +b%.py\n"))
  local line = t.lua(("return ned.buffer.current():line_col(%d).line"):format(file))
  t.keys "M-x goto.line RET"
  t.type(tostring(line))
  t.keys "RET"
  local listed = name .. ":" .. file
  local heading = name .. ":" .. diff
  t.eq(place(), listed)
  visit("C-RET")
  t.eq(place(), "b.py:0")
  t.keys "M-x jump.back RET"
  t.eq(place(), listed)
  visit("RET")
  t.eq(place(), heading)
  round_trip(listed)
  visit("C-RET")
  t.eq(place(), "b.py:0")
  round_trip(heading)
  t.keys "M-x jump.back RET"
  visit("RET")
  local blob = place()
  t.ok(blob:match("^b%.py @ "), blob)
  round_trip(heading)
  visit("RET")
  t.eq(place(), "b.py:0")
  round_trip(blob)

  -- Removing just the command bound to Enter must disable the same-buffer jump.
  t.keys "M-x jump.back RET M-x jump.back RET"
  t.lua(("ned.view.current():set_selections({%d})"):format(file))
  t.keys "M-x jump.clear RET"
  t.lua [[ ned.opt.remove("jump.commands", ned.keymap.lookup("RET").cmd) ]]
  visit("RET")
  t.eq(place(), heading)
  t.keys "M-x jump.back RET"
  t.expect_echo "No earlier jump"
  t.keys "C-x 1"
end
