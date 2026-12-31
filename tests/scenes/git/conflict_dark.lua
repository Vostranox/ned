-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 100x24
-- ext: git

-- A diff3 conflict in dark status keeps Rust highlighting on all three versions.

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.ui.theme = "solarized-dark" ]]
local dir = t.git.fixture("demo")
t.git.git(dir, "stash", "push", "-q", "-u")
t.git.git(dir, "config", "merge.conflictStyle", "diff3")
local function commit(greeting)
  t.file(dir .. "/src/main.rs", ('fn main() {\n    println!("%s, world!");\n}\n'):format(greeting))
  t.git.git(dir, "add", "src/main.rs")
  t.git.git(dir, "commit", "-q", "-m", greeting)
end
commit "Hello"
t.git.git(dir, "checkout", "-q", "-b", "new_feature")
commit "aaaaa"
t.git.git(dir, "checkout", "-q", "main")
commit "bbbbb"
t.ok(t.git.git(dir, "merge", "new_feature").code ~= 0, "the merge stops on a conflict")
t.open(dir .. "/a.txt")
t.git.wait(20000)
t.keys "C-x g"
t.git.wait(20000)
t.keys "C-x 1 M-4"
t.git.wait(20000)
local at = ("\n" .. t.buffer("demo")):find("\nUnstaged changes (1)\n", 1, true)
t.ok(at, t.buffer("demo"))
t.lua(("ned.view.current():set_selections({%d})"):format(at - 1))
local function strings()
  return t.lua [[
    local n = 0
    for _, d in ipairs(ned.decor.namespace("git-diff-look"):get(ned.window.current().buffer)) do
      if (d.face or ""):find("string", 1, true) then
        n = n + 1
      end
    end
    return n
  ]]
end
for _ = 1, 100 do
  if strings() >= 3 then
    break
  end
  t.git.wait(100)
  t.settle()
end
t.eq(strings(), 3, "ours, the base and theirs coloured")
t.settle()
t.ok(t.screen():find("<<<<<<< HEAD", 1, true), t.screen())
