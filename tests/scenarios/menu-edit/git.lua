-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Git menu edits respect inherited entries, conflicting bindings and repository-specific state.
-- ext: git

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
local press, menu = h.press, h.menu
t.resize(120, 40)

local ok, err = t.config [[
  ned.menus.edit("git.notes", { ["git.notes_remove"] = { text = "remove it" } })
  for _, group in ipairs(require("ned.git.menus")["git.notes"].groups) do
    for i = #group, 1, -1 do
      if group[i].command == "git.notes_remove" then table.remove(group, i) end
    end
  end
]]
t.ok(ok, err)
h.status()
press "M-x git.notes RET"
h.eventually(function() return menu():find("Prune", 1, true) end, "the Notes menu opens")
press "C-g"
local log = t.buffer "Messages" or ""
t.ok(log:find("no entry git.notes_remove in git.notes", 1, true), log)

ok, err = t.config [[
  ned.menus.edit("git.branch", { ["git.checkout_remote_ref"] = { key = "r", detail = 4 } })
  ned.menus.edit("git.merge", { ["git.merge_abort"] = { key = "x" }, ["git.merge_absorb"] = { key = "x" } })
]]
t.ok(ok, err)
log = t.buffer "Messages" or ""
local clash = log:match("menu git%.branch:[^\n]+") or ""
t.ok(clash:find("git.checkout_remote_ref", 1, true) and clash:find("branch.rebase", 1, true), log)
t.ok(not log:find("menu git.merge:", 1, true), "entries that never show together share a key\n" .. log)

press "M-x git.branch RET"
h.eventually(function() return menu():find("Checkout", 1, true) end, "the Branch menu opens")
t.ok(menu():find("f  remote ref", 1, true), "revealed on its own key: " .. menu())
t.ok(menu():find("r  branch.main.rebase", 1, true), menu())
press "C-g"
press "M-x git.merge RET"
h.eventually(function() return menu():find("x  Absorb", 1, true) end, "the merge menu takes the shared key")
t.ok(not menu():find("Abort merge", 1, true), menu())

t.lua [[ ned.menus.edit("git.merge", { ["git.merge_squash"] = { text = "Squash it" }, ["git.merge_dissolve"] = false }) ]]
t.settle()
t.ok(menu():find("Squash it", 1, true) and not menu():find("Dissolve", 1, true), menu())
press "C-g"

local keys = t.lua "return ned.dirs.config" .. "/keys/"
local function write(name, text)
  t.lua(([[ ned.spawn(function() ned.fs.write(%q, %q, { create_parents = true }) end) ]]):format(keys .. name .. ".lua", text))
  t.settle()
end
local function use(name)
  t.scheme(name)
  t.settle()
  t.eq(t.lua [[ return require("ned.layouts").active() ]], name, t.buffer "Messages")
end
write("parent", [[
return { inherits = "ned-adv360", menus = { ["git.merge"] = { entries = {
  ["git.compare_dwim"] = { key = "F", text = "Compare first", group = "Actions", after = "git.merge_plain" },
} } } }
]])
write("child", [[
return { inherits = "parent", menus = { ["git.merge"] = { entries = { ["git.merge_plain"] = false } } } }
]])
use "child"
press "M-x keys.export RET flat RET"
local file = assert(io.open(keys .. "flat.lua", "rb"))
local text = file:read "a"
file:close()
t.ok(text:find('["git.merge_plain"] = false', 1, true), text)
t.ok(text:find('["git.compare_dwim"] = { key = "F", text = "Compare first", command = "git.compare_dwim", group = 2, after = "git.merge_plain" }', 1, true), text)
use "flat"
press "M-x git.merge RET"
h.eventually(function() return menu():find("F  Compare first", 1, true) end, "the exported addition loads")
local card = menu()
t.ok(card:find("F  Compare first", 1, true) < card:find("Merge and edit message", 1, true), card)
t.ok(not card:find("Commit merge", 1, true), card)
press "C-g"

write("parent2", [[
return { inherits = "ned-adv360", menus = { ["git.merge"] = { entries = { ["git.merge_preview"] = false } } } }
]])
write("child2", [[
return { inherits = "parent2", menus = { ["git.merge"] = { entries = {
  ["git.merge_preview"] = { key = "P", text = "Preview it", group = 2 },
} } } }
]])
use "child2"
press "M-x git.merge RET"
h.eventually(function() return menu():find("P  Preview it", 1, true) end, "the entry added back shows")
local live = menu()
press "C-g"
press "M-x keys.export RET flat2 RET"
file = assert(io.open(keys .. "flat2.lua", "rb"))
text = file:read "a"
file:close()
t.ok(text:find('["git.merge_preview"] = { key = "P", text = "Preview it", command = "git.merge_preview", group = 2, after = "git.merge_absorb" }', 1, true), text)
use "flat2"
press "M-x git.merge RET"
h.eventually(function() return menu():find("P  Preview it", 1, true) end, "the export loads")
t.eq(menu(), live)
press "C-g"

write("run1", [[
return { inherits = "ned-adv360", menus = { ["git.push"] = { entries = {
  ["git.push_upstream"] = { command = "git.push_push_remote" },
} } } }
]])
write("run2", [[
return { inherits = "run1", menus = { ["git.push"] = { entries = { ["git.push_upstream"] = false } } } }
]])
write("run3", [[
return { inherits = "run2", menus = { ["git.push"] = { entries = {
  ["git.push_upstream"] = { key = "U", text = "Upstream it" },
} } } }
]])
use "run3"
press "M-x git.push RET"
h.eventually(function() return menu():find("U  Upstream it", 1, true) end, "the entry added back shows")
live = menu()
press "C-g"
press "M-x keys.export RET flat3 RET"
file = assert(io.open(keys .. "flat3.lua", "rb"))
text = file:read "a"
file:close()
t.ok(text:find('["git.push_upstream"] = { key = "U", text = "Upstream it", command = "git.push_upstream",', 1, true), text)
use "flat3"
press "M-x git.push RET"
h.eventually(function() return menu():find("U  Upstream it", 1, true) end, "the export loads")
t.eq(menu(), live)
press "<f1> k U"
local help = t.buffer "Help" or ""
t.ok(help:find("(git.push_upstream)", 1, true) and not help:find("push_push_remote", 1, true), help)
press "q"
press "C-g"

write("typo", [[
return { inherits = "ned-adv360", menus = { ["git.push"] = { entries = { ["git.push_other"] = { menu = "git.typo" } } } } }
]])
use "typo"
press "M-x keys.export RET typo_flat RET"
for _ = 1, 2 do
  press "M-x git.push RET"
  h.eventually(function() return menu():find("explicit refspecs", 1, true) end, "the Push menu opens")
  t.ok(not menu():find("another branch", 1, true), menu())
  press "C-g"
end
log = t.buffer "Messages" or ""
t.ok(log:find("no menu git.typo", 1, true), log)
use "ned-adv360"

press "M-x git.branch RET"
h.eventually(function() return menu():find("branch.main.rebase", 1, true) end, "Branch on main")
press "C-g"
press "M-x git.push RET"
h.eventually(function() return menu():find("Push main to", 1, true) end, "Push on main")
press "C-g"
local other = t.git.fixture("demo")
t.eq(t.git.git(other, "checkout", "-q", "-b", "topic").code, 0)
t.git.open(other)
t.open(other .. "/a.txt")
press "M-x git.status_dwim RET"
press "M-x git.fetch RET"
h.eventually(function() return menu():find("Fetch from", 1, true) end, "Fetch on topic")
press "C-g"
t.lua [[ ned.menus.edit("git.push", { ["git.push_tags"] = { text = "every tag" } }) ]]
t.lua [[ ned.menu.open("git.push") ]]
t.settle()
t.ok(menu():find("Push main to", 1, true) and menu():find("every tag", 1, true), menu())
press "C-g"
press "M-x git.push RET"
h.eventually(function() return menu():find("Push topic to", 1, true) end, "Push on topic")
t.lua [[ ned.menus.edit("git.push", { ["git.push_other"] = { menu = "git.branch", text = "branch menu" } }) ]]
t.settle()
press "o"
h.eventually(function() return menu():find("branch.topic.rebase", 1, true) end, "the linked Branch menu reads topic")
press "C-g"
press "C-g"

t.eq(t.git.git(other, "remote", "add", "second", other).code, 0)
t.eq(t.git.git(other, "config", "remote.pushDefault", "origin").code, 0)
press "M-x git.branch RET"
h.eventually(function() return menu():find("remote.pushDefault [", 1, true) end, "Branch shows the push default")
t.lua [[ ned.menus.edit("git.branch", { ["git.clone"] = { key = "K", text = "clone", menu = "git.clone" } }) ]]
t.settle()
press "K"
h.eventually(function() return menu():find("Do not clone tags", 1, true) end, "the linked Clone menu opens")
press "C-g"
h.eventually(function() return menu():find("remote.pushDefault [", 1, true) end, "back in Branch")
press "P"
h.eventually(function() return t.git.git(other, "config", "remote.pushDefault").stdout == "second\n" end,
  "P sets the next remote")
press "C-g"

t.eq(t.git.git(other, "config", "remote.pushDefault", "origin").code, 0)
t.lua [[ ned.menus.edit("git.push", { ["git.branch_configure"] = { menu = "git.branch_configure" } }) ]]
press "M-x git.push RET"
h.eventually(function() return menu():find("p  origin/topic", 1, true) end, "Push previews origin")
press "C"
h.eventually(function() return menu():find("Configure branch creation", 1, true) end, "the configuration submenu opens")
press "P"
h.eventually(function() return t.git.git(other, "config", "remote.pushDefault").stdout == "second\n" end,
  "P sets the next remote")
press "C-g"
h.eventually(function() return menu():find("p  second/topic", 1, true) end, "Push previews the remote it pushes to")
t.ok(not menu():find("origin/topic", 1, true), menu())
press "C-g"

local function amends()
  local out = t.git.git(other, "reflog", "--format=%gs").stdout
  return select(2, out:gsub("commit %(amend%)", ""))
end
local function change(text)
  local f = assert(io.open(other .. "/a.txt", "wb"))
  f:write(text)
  f:close()
end
change "staged by --all\n"
local before = amends()
press "c"
press "- a"
press "e"
h.eventually(function() return amends() == before + 1 end, "Extend with --all amends HEAD")
t.eq(t.git.git(other, "diff", "--name-only", "HEAD").stdout, "", "--all took the change")
ok, err = t.config [[ ned.menus.edit("git.push", { ["git.commit_extend"] = { key = "E", text = "extend HEAD" } }) ]]
t.ok(not ok and tostring(err):find("git.commit_extend takes the Commit menu's switches; add it to git.commit", 1, true),
  tostring(err))
write("extend", [[
return { inherits = "ned-adv360", menus = { ["git.push"] = { entries = {
  ["git.commit_extend"] = { key = "E", text = "extend HEAD" },
} } } }
]])
use "extend"
press "M-x git.push RET"
h.eventually(function() return menu():find("explicit refspecs", 1, true) end, "the Push menu opens")
t.ok(not menu():find("extend HEAD", 1, true), menu())
press "C-g"
log = t.buffer "Messages" or ""
t.ok(log:find("git.commit_extend takes the Commit menu's switches; add it to git.commit", 1, true)
  and log:find("left out", 1, true), log)
use "ned-adv360"

ok, err = t.config [[
  ned.command.define("test.first", { doc = "Run first.", run = function() ran = "first" end })
  ned.command.define("test.second", { doc = "Run second.", run = function() ran = "second" end })
  ned.menu.define {
    name = "test.shared", title = "Shared",
    groups = {
      { title = "One", { "k", "First", command = "test.first", when = "status_file_lists" } },
      { title = "Two", { "k", "Second", command = "test.second", when = "status_lacks_staged" } },
    },
  }
]]
t.ok(ok, err)
write("cond1", [[
return { inherits = "ned-adv360", menus = { ["test.shared"] = { entries = { ["test.first"] = false } } } }
]])
write("cond2", [[
return { inherits = "cond1", menus = { ["test.shared"] = { entries = {
  ["test.first"] = { key = "k", text = "First", group = "One" },
} } } }
]])
use "cond2"
t.open(other .. "/a.txt")
t.lua [[ ran = nil ]]
t.lua [[ ned.menu.open("test.shared") ]]
t.settle()
press "k"
t.settle()
t.eq(t.lua "return ran", "first", "the entry added back runs")
press "M-x keys.export RET flat4 RET"
t.settle()
log = t.buffer "Messages" or ""
t.ok(log:find("Cannot export menu test.shared: test.first is added back after a removal", 1, true), log)
t.ok(not io.open(keys .. "flat4.lua", "rb"), "nothing is written")
write("cond3", [[
return { inherits = "cond1", menus = { ["test.shared"] = { entries = {
  ["first.again"] = { key = "k", text = "First", command = "test.first", group = "One" },
} } } }
]])
use "cond3"
press "M-x keys.export RET flat5 RET"
t.settle()
use "flat5"
t.lua [[ ran = nil; ned.menu.open("test.shared") ]]
t.settle()
press "k"
t.settle()
t.eq(t.lua "return ran", "first", "the exported entry runs its command")
use "ned-adv360"

press "M-x git.push RET"
h.eventually(function() return menu():find("every tag", 1, true) end, "Push shows its edit")
press "C-g"
t.lua [[
  for _, group in ipairs(require("ned.git.menus")["git.push"].groups) do
    for i = #group, 1, -1 do
      if group[i].command == "git.push_tags" then table.remove(group, i) end
    end
  end
]]
press "M-x git.push RET"
h.eventually(function() return menu():find("explicit refspecs", 1, true) end, "the Push menu opens")
press "C-g"
log = t.buffer "Messages" or ""
t.ok(log:find("no entry git.push_tags in git.push", 1, true), log)
