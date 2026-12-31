-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 100x24
-- ext: git, proc

-- The merge view aligns the read-only Rust versions above the editable conflict.

local t = ned.test
t.scheme "ned-adv360"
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
t.open(dir .. "/src/main.rs")
local function wait_for(ready, what)
  for _ = 1, 300 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s"):format(what, t.screen()))
end
wait_for(function() return t.screen():find("ours (HEAD)", 1, true) ~= nil end, "the conflict mode")
t.keys "m ="
wait_for(function() return tonumber(t.lua [[ return #ned.window.list() ]]) == 3 end, "the merge view")
t.ok(t.buffer("main.rs @ ours") and t.buffer("main.rs @ theirs"), "the panes")
t.lua [[ ned.message("") ]]
t.settle()
