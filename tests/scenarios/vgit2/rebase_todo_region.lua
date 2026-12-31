-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git
-- Dropping commits in a rebase uses the active region and otherwise affects only the row at point.

local t = ned.test
t.lua [[ ned.opt.language.cc_program = "no-grammar-compiler" ]] -- Edit the todo list offline.
t.scheme "ned-adv360"
t.open(t.file("git-rebase-todo", ""))
local first = "pick 1111111 one\npick 2222222 two\n"
local third = "pick 3333333 three\n"
local function drop(region)
  t.lua(([[
    local b = ned.buffer.current()
    b.read_only = false
    b:replace(0, b:len(), %q)
  ]]):format(first .. third))
  t.settle()
  t.lua(("ned.view.current():set_selections({{mark = 0, head = %d}}, {region = %q})"):format(#first, region))
  t.keys "d"
  return t.buffer("git-rebase-todo")
end
t.eq(drop("inactive"), first .. third:gsub("pick", "drop"), "only the commit at point")
t.eq(drop("active"), first:gsub("pick", "drop") .. third, "stop before the third commit")
