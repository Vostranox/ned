-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Lua repository handles refresh status, log writes and create worktree checkpoints.

local t = ned.test
local dir = t.git.fixture("demo")

t.lua(([[
  ned.spawn(function()
    local repo = ned.git.repo(%q)
    local result = { root = repo.root }
    result.generation = repo:refresh()
    local status = repo:status()
    result.branch = status.branch
    result.untracked = table.concat(status.untracked, " ")
    result.unstaged = table.concat(status.unstaged, " ")
    result.staged = table.concat(status.staged, " ")
    result.stashes = status.stashes
    result.head = repo:run({ "rev-parse", "--abbrev-ref", "HEAD" }).stdout
    result.unset_submodule = repo:run({ "config", "--get", "diff.submodule" }).code
    result.unset_blank = repo:run({ "config", "--get", "diff.suppressBlankEmpty" }).code
    repo:write({ "config", "diff.submodule", "log" }, { scope = { "config" } })
    repo:write({ "config", "diff.suppressBlankEmpty", "true" }, { scope = { "config" } })
    result.submodule = repo:run({ "config", "--get", "diff.submodule" }).stdout
    result.blank = repo:run({ "config", "--get", "diff.suppressBlankEmpty" }).stdout
    result.write = repo:write({ "add", "--", "new.txt" }, { scope = { "index" } })
    repo:refresh()
    result.after = table.concat(repo:status().staged, " ")
    result.checkpoint = repo:checkpoint("before the edit")
    result.checkpoint_subject = repo:run({ "log", "-1", "--format=%%s", result.checkpoint }).stdout
    local _, outside = pcall(ned.git.repo, "/")
    result.outside = tostring(outside)
    result.kind = outside.kind
    tested = repo
    git_result = result
  end)
]]):format(dir .. "/src"))

local function get(key)
  return t.lua("return git_result and git_result." .. key)
end

for _ = 1, 200 do
  if t.lua "return git_result ~= nil" then
    break
  end
  t.git.wait(100)
end
t.ok(t.lua "return git_result ~= nil", "the Lua task ends")
t.ok(get("root"):sub(-5) == "/demo", "the worktree's top level: " .. tostring(get "root"))
t.ok(get "generation" > 0)
t.eq(get "branch", "main")
t.eq(get "untracked", "new.txt tmpdir/")
t.eq(get "unstaged", "a.txt b.py")
t.eq(get "staged", "b.py")
t.eq(get "stashes", 1)
t.eq(get "head", "main\n")
t.eq(get "unset_submodule", 1)
t.eq(get "unset_blank", 1)
t.eq(get "submodule", "log\n")
t.eq(get "blank", "true\n")
t.ok(get "write" >= 1, "the write's number")
t.ok(get("after"):find("new.txt", 1, true), "the refresh after the write shows it: " .. get "after")
t.ok(get("checkpoint"):find("^refs/ned/checkpoints/demo[^/]*/user/%d+$"), get "checkpoint")
t.ok(get("checkpoint_subject"):find("before the edit", 1, true), get "checkpoint_subject")
t.ok(get("outside"):find("not inside a git repository", 1, true), get "outside")
t.eq(get "kind", "user")
t.lua [[
  checking = ned.spawn(function()
    checking:cancel()
    local ok, err = pcall(tested.run, tested, {"status"})
    read_cancel = not ok and err.kind
    ok, err = pcall(tested.checkpoint, tested, "cancelled")
    checkpoint_cancel = not ok and err.kind
  end)
]]
t.settle()
t.eq(t.lua "return read_cancel", "cancelled")
t.eq(t.lua "return checkpoint_cancel", "cancelled")
t.ok(t.lua [[ return ned.buffer.get("process: demo") ~= nil ]], "the write is logged in the process buffer")
t.lua [[ ned.view.current():set_buffer(ned.buffer.get("process: demo")) ]]
t.ok(t.git.wait(20000))
t.ok(t.buffer("process: demo"):find("  0 git … add -- new.txt", 1, true), t.buffer("process: demo"))
