-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
t.resize(110, 38)
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
local function current()
  return t.lua "return ned.buffer.current().name"
end
local function point()
  return t.lua "return ned.view.current():selections()[1].head"
end
local function picker()
  g.command("git.log")
  g.wait(function()
    return t.lua "local s = ned.picker.session(); return s and s.current"
  end, "a commit to visit")
end

g.command("jump.clear")
t.lua "ned.view.current():set_selections({2})"
picker()
t.keys "RET"
t.ok(t.git.wait(20000))
t.eq(current(), "revision: linear")
g.command("jump.back")
t.eq(current(), "a.txt")
t.eq(point(), 2)
picker()
t.keys "C-g"
t.ok(t.git.wait(20000))
g.command("jump.back")
t.expect_echo "No earlier jump"
g.command("jump.forward")
t.eq(current(), "revision: linear", "a cancelled picker preserved Forward")

-- The wrapped visit selects another window. Only that window gets a new entry.
t.keys "C-x 1"
g.command("git.log_current")
t.ok(t.git.wait(20000))
g.point("log: linear", "Initial commit")
local row = point()
g.command("jump.clear")
g.command("move.buffer_start")
local first = point()
t.ok(first ~= row, "the log has another position")
g.command("jump.back")
t.eq(point(), row)
t.lua [[
  source = ned.window.current()
  ned.command.define("test.visit", {
    doc = "Visit a Git row.",
    run = function()
      ned.jump.push()
      ned.command.run("git.visit_other")
    end,
  })
]]
g.command("test.visit")
t.ok(t.git.wait(20000))
t.eq(current(), "revision: linear")
g.command("jump.back")
t.eq(current(), "log: linear")
t.eq(point(), row)
t.lua "source:select()"
g.command("jump.forward")
t.eq(point(), first, "the manual push left the source history alone")
