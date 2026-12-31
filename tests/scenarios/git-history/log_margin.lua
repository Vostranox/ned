-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
local subject = ("A long subject 東京 "):rep(8) .. "end"
g.git("commit", "--allow-empty", "-qm", subject)
local hash = g.git("rev-parse", "--short", "HEAD")
t.file(g.dir .. "/README.md", "stashed\n")
g.git("stash", "push", "-qm", subject)
t.resize(80, 32)

local function check(name, prefix)
  g.point(name, prefix)
  local function shown(tail, panes)
    local pattern = prefix .. "[^\n]*…[^\n]*" .. tail .. "\n"
    g.wait(function()
      local _, rows = t.screen():gsub(pattern, "")
      return rows == (panes or 1)
    end, pattern)
    t.ok(t.buffer(name):find(subject, 1, true), "clipping must leave the subject intact")
  end
  t.keys "L l"
  shown("Research Bot +%d+ %a+")
  t.keys "L l"
  shown("Research Bot +%d+%a")
  t.keys "L l"
  local date = "%d%d%d%d%-%d%d%-%d%d %d%d:%d%d"
  shown("Research Bot +" .. date)
  t.keys "C-x 3"
  t.eq(t.lua("return #ned.window.list()"), 2)
  shown(date, 2)
  t.keys "C-x 1"
  shown("Research Bot +" .. date)
  t.keys "L L"
  g.wait(function() return not t.screen():match(prefix .. "[^\n]*" .. date) end, "margin hidden")
end

for _, scheme in ipairs { "emacs", "ned-adv360" } do
  t.scheme(scheme)
  t.settle()
  g.command("git.status")
  check("linear", hash)
  g.command("git.stash_list")
  check("stashes: linear", "stash@{0}")
end
