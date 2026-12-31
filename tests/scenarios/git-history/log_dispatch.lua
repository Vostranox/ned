-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
t.file(g.dir .. "/README.md", "# Demo  \nmore\n")
t.resize(160, 48)
t.lua [[ ned.opt.git.side_by_side = "never" ]]

local function binding(key, command)
  local buffer = t.lua "return ned.buffer.current().name"
  t.eq(t.lua(("return ned.keymap.lookup(%q).cmd"):format(key)), command, key .. " in " .. buffer)
end

local function bindings()
  binding("L", "git.log_refresh")
  binding("D", "git.diff_refresh")
end

local function unused(key)
  t.ok(t.lua(("return ned.keymap.lookup(%q).undefined"):format(key)), key .. " must stay in the menu")
end

local function menu(keys, title)
  t.keys(keys)
  g.wait(function() return (t.buffer("menu") or ""):find(title, 1, true) end, keys .. " opens " .. title)
end

local function close()
  t.keys "C-q"
  t.settle()
end

-- A key can still resolve to a command that refuses to open the menu.
local function check_menus()
  bindings()
  for _, key in ipairs { "L", "D" } do
    local label = key == "L" and "Log" or "Diff"
    menu(key, label .. " refresh")
    if key == "D" then unused("L") end
    close()
    menu("h", "Dispatch")
    t.ok(t.buffer("menu"):find(label .. " (change)", 1, true), t.screen())
    binding(key, "menu.dispatch")
    menu(key, label .. " refresh")
    close()
  end
end

local function visit(command, name, needle)
  g.command(command)
  g.point(name, needle)
  check_menus()
end

local function margin(name, row)
  t.keys "L l"
  g.wait(function() return t.buffer(name):match(row .. " +Research Bot +%d+") end, "author and date beside " .. row)
  t.keys "L L"
  g.wait(function() return t.buffer(name):find(row .. "\n", 1, true) end, "margin hidden")
end

local function lock(key)
  local function name() return t.lua "return ned.buffer.current().name" end
  local original = name()
  t.keys("h " .. key .. " b")
  g.wait(function() return name() ~= original end, "buffer locked through Dispatch")
  t.keys(key .. " b")
  g.wait(function() return name() == original end, "buffer unlocked")
end

local function normal(scheme)
  local state = t.lua "return ned.modal.current()"
  t.lua [[ ned.modal.enter("normal") ]]
  binding("L", "git.log_refresh")
  binding("D", scheme == "emacs" and "git.diff_refresh" or "move.symbol_backward")
  if scheme == "ned-adv360" then
    menu("SPC m h", "Dispatch")
    menu("D", "Diff refresh")
    close()
  end
  t.lua(("ned.modal.enter(%q)"):format(state))
end

for _, scheme in ipairs { "emacs", "ned-adv360" } do
  t.scheme(scheme)
  t.settle()
  visit("git.status", "demo", "Add helper")
  t.keys "M-4"
  t.ok(t.git.wait(20000))
  local commit = g.git("rev-parse", "--short", "HEAD") .. " main Add helper"
  for _, row in ipairs { commit, "WIP stash", "modified   a.txt", "+line 3 changed" } do
    g.point("demo", row)
    bindings()
  end
  local state = t.lua "return ned.modal.current()"
  t.lua [[ ned.modal.enter("insert") ]]
  bindings()
  t.lua(("ned.modal.enter(%q)"):format(state))
  normal(scheme)
  t.lua [[
    local v = ned.view.current()
    local p = v:selections()[1].head
    v:set_selections({{head = p, mark = p + 1}}, {region = "active"})
  ]]
  bindings()
  g.point("demo", "+line 3 changed")
  menu("c", "Commit")
  local function check_commit()
    for _, key in ipairs { "L", "D", "X", "x" } do unused(key) end
    t.keys "X x"
    binding("c", "menu.dispatch")
  end
  check_commit()
  t.keys "C-n"
  check_commit()
  close()
  bindings()

  margin("demo", commit)
  menu("D", "Diff refresh")
  t.keys "g"
  t.expect_echo_match("not available here")
  t.keys "t"
  t.expect_echo_match("Hunk refinement off")
  t.keys "D t"
  t.expect_echo_match("Hunk refinement on")
  menu("h D", "Diff refresh")
  t.keys "T"
  t.expect_echo_match("Syntax highlighting off")
  t.keys "D T"
  t.expect_echo_match("Syntax highlighting on")

  visit("git.log_current", "log: demo", "Add helper")
  lock("D")
  normal(scheme)
  visit("git.reflog_head", "reflog: demo", "Add helper")
  t.open(g.dir .. "/a.txt")
  visit("git.log_buffer_file", "log(main -- a.txt): demo", "Initial commit")
  visit("git.show_refs_head", "refs: demo", "feature/x")
  t.keys "D -w C-x C-s"
  t.expect_echo_match("Saved Diff refresh")
  close()
  visit("git.stash_list", "stashes: demo", "WIP stash")
  margin("stashes: demo", "WIP stash")
  t.keys "d t"
  t.type "stash@{0}"
  t.keys "RET"
  g.point("stash: demo", "+stash me")
  check_menus()
  margin("stash: demo", "WIP stash")

  visit("git.diff_unstaged", "diff: demo", "+line 3 changed")
  local function shows_readme()
    return t.buffer("diff: demo"):find("modified   README.md", 1, true)
  end
  g.wait(shows_readme, "the initial diff includes the whitespace-only change")
  t.keys "D g"
  g.wait(function()
    return not shows_readme() and t.buffer("diff: demo"):find("+line 3 changed", 1, true)
  end, "refresh uses Ignore all whitespace saved in refs")
  t.keys "D C-x C-k C-q"
  menu("D", "Diff refresh")
  t.ok(t.lua [[ return table.concat(ned.menu.args()):find("--ignore-all-space", 1, true) ~= nil ]],
    "after resetting the override, the menu uses the diff's own switches")
  close()
  lock("L")
  normal(scheme)
  t.lua [[ ned.opt.git.side_by_side = "always" ]]
  t.ok(t.git.wait(20000))
  bindings()
  t.lua [[ ned.opt.git.side_by_side = "never" ]]
  t.ok(t.git.wait(20000))
  g.command("git.show_commit")
  g.wait(function() return t.screen():find("Show commit", 1, true) end, "the commit prompt")
  t.type "main"
  t.keys "RET"
  g.point("revision: demo", "Add helper")
  check_menus()
  g.command("git.process_buffer")
  g.wait(function() return t.lua "return ned.buffer.current().name" == "process: demo" end, "command log")
  check_menus()
end
