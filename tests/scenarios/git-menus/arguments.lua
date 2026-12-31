-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, pointer

-- The card, its keys and the arguments passed to Git agree after reopening.
local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
local press = h.press
local function args()
  return t.lua [[ return table.concat(ned.menu.args(), " ") ]]
end

h.status()
t.lua [[ require("ned.git.menus")["git.push"].detail = 7 ]]
press "P - u C-x C-s C-q"
t.lua [[ require("ned.git.menus")["git.push"].detail = 4 ]]
press "P"
t.ok(h.menu():find("Set upstream for pushed branches", 1, true), h.menu())
press "e"
h.answer "origin/published"
t.eq(h.git("config", "branch.main.merge"), "refs/heads/published", "the visible switch reaches Git")
press "P C-x C-k C-q"

t.lua [[ require("ned.git.menus")["git.cherry_pick"].detail = 7 ]]
press "A + s C-x C-s C-q"
t.lua [[ require("ned.git.menus")["git.cherry_pick"].detail = 4 ]]
press "A"
t.eq(args(), "--signoff")
press "- F"
t.eq(args(), "--ff", "fast-forward replaces the visible saved sign-off")
press "C-x C-k C-q"

t.lua [[ require("ned.git.menus")["git.rebase"].detail = 7 ]]
press "r - x"
t.type "echo test"
press "M-RET"
press "C-x C-s C-q"
t.lua [[ require("ned.git.menus")["git.rebase"].detail = 4 ]]
press "r"
t.ok(h.menu():find("--exec=echo test", 1, true), h.menu())
press "- x"
t.eq(args(), "--autostash", "the saved command can be cleared at lower detail")
press "C-x C-k C-q"

t.lua [[
  local menus = require("ned.git.menus")
  for _, name in ipairs { "stash", "clone", "shortlog", "log_refresh" } do
    menus["git." .. name].detail = 7
  end
  for _, switch in ipairs(menus["git.push"].switches) do
    if switch[2] == "--dry-run" then switch.exclusive = "push mode" end
    if switch[2] == "--tags" then switch.exclusive = "push tags" end
  end
]]
for _, pair in ipairs {
  { "f - v - j 2 RET", "--verbose --jobs=2" },
  { "P - n - T", "--dry-run --tags" },
  { "P - a - f - F", "--force --atomic" },
  { "P - a - F - f", "--force-with-lease --atomic" },
  { "m - n - f", "--ff-only" },
  { "z P - K - k", "--keep-index" },
  { "z - u - a", "--all" },
  { "z P - a - u", "--include-untracked" },
  { "C - s - l", "--no-local" },
  { "C - l - s", "--shared" },
  { "z - a - u P", "--include-untracked" },
  { "z P - u - a", "--all" },
  { "w - b - k", "--3way --keep" },
  { "w a", "--3way" },
  { "w - 3 a", "" },
  { "w - R", "--3way --reject" },
  { "w - R a", "" },
  { "w - 3 - R - 3 a", "--3way" },
  { "V - e - E - e", "--edit" },
} do
  press(pair[1])
  t.eq(args(), pair[2], h.menu())
  press "C-q"
end

t.lua [[
  ned.menus.edit("git.commit", {}, { detail = 7 })
  ned.menus.edit("git.diff", {}, { detail = 5 })
]]
press "c - D"
h.answer("2020-01-01T12:00:00Z")
t.eq(args(), "--date=2020-01-01T12:00:00Z")
press "C-q"
press "d - C - H"
t.ok(args():find("-C", 1, true) and args():find("--find-copies-harder", 1, true), h.menu())
press "C-q"

press "l - A"
t.type "^Alice, ^Bob"
press "M-RET"
t.ok(args():find("--author=^Alice --author=^Bob", 1, true), args())
press "C-q"

press "l s - f"
h.answer("SPECIAL %s")
t.eq(args(), "--numbered --format=SPECIAL %s")
press "- w"
h.answer("30,1,2")
t.eq(args(), "--numbered --format=SPECIAL %s -w30,1,2")
press "- s"
t.eq(args(), "--numbered --summary")
press "- w"
h.answer("30,1,2")
t.eq(args(), "--numbered -w30,1,2")
press "C-q"

press "w - 3 - 3 C-x C-s C-q"
press "w - R a"
t.eq(args(), "--3way", "an explicitly saved three-way choice survives Reject")
press "C-q"
press "w C-x C-k - R a"
t.eq(args(), "", "reset restores the implicit mail default")
press "C-q"

press "l l"
press "L = m = M"
t.ok(args():find("--merges", 1, true) and not args():find("--no-merges", 1, true), args())
press "= m"
t.ok(args():find("--no-merges", 1, true) and not args():find("--merges", 1, true), args())
press "C-q"

press "L L"
press "L - F"
h.answer("helper")
for _, key in ipairs { "L", "l", "d", "x", "b", "b" } do
  press(key)
  t.ok(args():find("--grep=helper", 1, true), h.menu())
end
press "C-q"

press "L - g"
local saved = args()
t.ok(saved:find("--graph", 1, true), h.menu())
press "C-x C-s q"
press "L"
t.eq(args(), saved, "saving the refresh menu takes precedence over the open log")
press "L"
t.eq(args(), "", "an untouched refresh menu closes even when saved defaults differ from the log")
press "L - g L"
t.ok(args():find("--max-count=", 1, true), "changing a saved default keeps the menu open")
press "- g L"
t.eq(args(), "", "undoing the edit restores the initial selection")
press "L"
for _, key in ipairs { "- G", "- S" } do
  press(key)
  t.type "helper"
  press "M-RET"
end
t.ok(args():find("-Shelper", 1, true) and not args():find("-Ghelper", 1, true), args())
press "C-q"
press "q"

t.resize(36, 26)
press "F"
for _, policy in ipairs { "true", "merges", "false" } do
  press "- r"
  local flag = "--rebase=" .. policy
  t.ok(((t.echo() or "") .. t.screen()):find(flag, 1, true), t.screen())
end
