-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Sparse checkout creates a linked worktree on a new branch with the selected directories.
-- ext: git

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")
t.file(dir .. "/docs/guide.md", "# Guide\n")
t.file(dir .. "/docs/guide/intro.md", "# Intro\n")
t.file(dir .. "/docs/api/index.md", "# API\n")
t.file(dir .. "/--no-cone/chosen", "literal directory\n")
t.file(dir .. "/tools/run.sh", "echo run\n")
for _, name in ipairs { "one", "two", "one,two" } do
  t.file(dir .. "/" .. name .. "/file", name)
end
t.git.git(dir, "add", "--", "docs", "tools", "--no-cone", "one", "two", "one,two")
t.git.git(dir, "commit", "-q", "-m", "Add docs and tools")
t.open(dir .. "/a.txt")
t.keys "M-x git.status_dwim RET"
t.git.wait(20000)
t.eq(t.lua "return ned.buffer.current().name", "demo", "the status shows")

t.keys "Z"
t.ok(t.git.wait(20000), "the worktree menu has read the available targets")
t.ok(t.screen():find("sparse worktree", 1, true), "the worktree menu shows its sparse suffix")
t.keys "s"
local function prompts(prompt)
  for _ = 1, 100 do
    t.git.wait(200)
    t.settle()
    if (t.lua "return ned.buffer.current():text()"):find(prompt, 1, true) then
      return true
    end
  end
  return false
end
t.ok(prompts("Sparse worktree of branch or revision"), "the revision is read")
t.type "sparse"
t.keys "RET"
t.ok(prompts("Create worktree"), "the directory is read:\n" .. t.screen())
-- A long directory can wrap the prompt across rows.
local prompt_text = (t.screen():gsub("\n", ""))
t.ok(prompt_text:find("demo-sparse", 1, true), "the sibling directory is offered:\n" .. t.screen())
t.keys "RET"
t.ok(prompts("Check out directories"), "the directories are read")
local function shown()
  return (t.screen():gsub("\n", ""))
end
t.type "gui"
for _ = 1, 100 do
  t.git.wait(200)
  t.settle()
  if shown():find("docs/guide/", 1, true) then break end
end
t.ok(shown():find("docs/guide/", 1, true), "a directory below the top completes:\n" .. t.screen())
t.keys "TAB"
t.type ",--no-cone/,one,^two"
t.settle()
t.keys "TAB"
t.type ",too"
t.settle()
t.eq(t.lua "return ned.picker.session().input", "docs/guide/,--no-cone/,one,two/,too", t.screen())
t.keys "RET"
t.git.wait(20000)
for _ = 1, 100 do
  if t.lua "return ned.buffer.current().name" == "demo-sparse" then
    break
  end
  t.git.wait(200)
  t.settle()
end

local sparse = dir:gsub("[/\\]demo$", "") .. "/demo-sparse"
local listed = t.git.git(sparse, "ls-files", "-t").stdout
t.ok(listed ~= "", "the worktree exists: " .. tostring(t.git.git(sparse, "status").stderr))
local top = t.git.git(sparse, "ls-tree", "--name-only", "HEAD").stdout
t.ok(top:find("tools", 1, true), "the commit has tools/")
local function exists(path)
  local f = io.open(path, "rb")
  if f then
    f:close()
  end
  return f ~= nil
end
t.ok(exists(sparse .. "/docs/guide/intro.md"), "docs/guide/ is checked out")
t.ok(exists(sparse .. "/docs/guide.md"), "with its parent's files, as cone mode has them")
t.ok(not exists(sparse .. "/docs/api/index.md"), "docs/api/ is not")
t.eq(t.git.git(sparse, "config", "--bool", "core.sparseCheckoutCone").stdout, "true\n")
t.ok(exists(sparse .. "/--no-cone/chosen"), "a directory named --no-cone is checked out literally")
t.ok(exists(sparse .. "/one/file") and exists(sparse .. "/two/file"))
t.ok(not exists(sparse .. "/one,two/file"), "completing two/ kept the preceding comma as a separator")
t.ok(exists(sparse .. "/tools/run.sh"), "tools/ is checked out too")
t.ok(not exists(sparse .. "/src/lib.rs"), "src/ is not")
t.ok(exists(sparse .. "/a.txt"), "cone mode keeps the top level's files")
t.eq(t.git.git(sparse, "status", "--porcelain").stdout, "", "a clean status")
t.eq(t.git.git(sparse, "branch", "--show-current").stdout, "sparse\n", "on the new branch")
t.ok(exists(dir .. "/tools/run.sh") and exists(dir .. "/src/lib.rs"), "the main worktree stays full")
t.eq(t.git.git(dir, "config", "--get", "core.sparseCheckout").code ~= 0, true,
  "the main worktree's configuration has no sparse checkout")
t.eq(t.lua "return ned.buffer.current().name", "demo-sparse", "the new worktree's status shows")

local function set_directories(query)
  t.keys "M-x git.sparse_checkout RET"
  t.ok(t.git.wait(20000))
  t.keys "s"
  t.ok(prompts("Include these directories"))
  t.type(query)
  t.settle()
end
set_directories("one two")
t.keys "TAB"
t.settle()
t.eq(t.lua "return ned.picker.session().input", "one,two/")
t.keys "RET"
t.ok(t.git.wait(20000))
t.ok(exists(sparse .. "/one,two/file"), "the comma inside a completion belongs to the directory")
t.ok(not exists(sparse .. "/one/file") and not exists(sparse .. "/two/file"))
set_directories("one,^two")
t.keys "RET"
t.ok(t.git.wait(20000))
t.ok(exists(sparse .. "/one/file") and exists(sparse .. "/two/file"))
t.ok(not exists(sparse .. "/one,two/file"))
