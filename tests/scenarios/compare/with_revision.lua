-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Compare offers the refs of the file's repository, defaults to HEAD and shares history with
-- the other Git prompts. A range cannot identify a single file.
-- ext: git, proc

local t = ned.test
t.scheme "ned-adv360"
t.resize(120, 48)
t.lua [[ ned.opt.prompt.layout = "list" ]]
local dir = t.git.fixture("demo")

local function wait_for(ready, what)
  for _ = 1, 300 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s\n%s"):format(what, t.screen(), t.buffer("Messages") or ""))
end

local function session(field)
  return t.lua(([[ local s = ned.picker.session(); return s and s.%s ]]):format(field))
end

local function lines()
  local out = {}
  for line in (t.screen() .. "\n"):gmatch("(.-)\n") do
    local name = line:match("^%s*(%S+)")
    if name then out[name] = true end
  end
  return out
end

local function ask(command)
  t.keys "M-x"
  t.type(command)
  t.keys "RET"
end

t.open(dir .. "/README.md")
ask "compare.with_revision"
wait_for(function() return session("picker") == "git-recent-revisions" end, "the revision picker")
wait_for(function() return lines()["v1.0"] end, "the revisions")
t.ok(t.screen():find("Compare with revision (default HEAD)", 1, true), t.screen())
local shown = lines()
for _, rev in ipairs { "HEAD", "main", "feature/x", "origin/main", "origin/feature/x", "v1.0" } do
  t.ok(shown[rev], rev .. " is offered\n" .. t.screen())
end
t.eq(session("current"):match("^%S+"), "HEAD", "the default comes first")

t.type "v1.0..main"
t.keys "RET"
t.expect_echo("Compare takes one revision, not the range v1.0..main")

ask "git.show_commit"
wait_for(function() return t.screen():find("Show commit (default HEAD)", 1, true) end, "magit's prompt")
t.type "v1.0"
t.keys "RET"
wait_for(function() return t.lua [[ return ned.buffer.current().name ]] ~= "README.md" end, "the commit")
ask "compare.with_revision"
t.expect_echo_match("visits no file to compare")
t.ok(not session("picker"), "no prompt opened")
t.open(dir .. "/README.md")
ask "compare.with_revision"
wait_for(function() return session("picker") == "git-recent-revisions" end, "the revision picker again")
wait_for(function() return lines()["v1.0"] end, "the repository history")
t.keys "M-p"
t.eq(session("input"), "v1.0", "M-p offers the revision magit's prompt read")
t.keys "RET"
wait_for(function() return t.buffer("README.md @ v1.0") ~= nil end, "the comparison with v1.0")
t.eq(t.buffer("README.md @ v1.0"), "# Demo\n", "README.md as v1.0 holds it")
