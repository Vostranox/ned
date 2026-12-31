-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc, watch

-- Read only cached state before invoking a command. The watch alone must move open buffers.
local t = ned.test
t.scheme "ned-adv360"
t.lua [[
  ned.opt.prompt.layout = "list"
  ned.opt.modeline.path = "project"
]]

t.file("repo/sub/x.txt", "x\n")
t.file("repo/src/.keep", "")
local deep = t.file("repo/sub/deep/y.txt", "y\n")
local outer = t.file("repo/outer.txt", "outside\n")
local repo = outer:match("^(.*)/outer%.txt$")
local sub = repo .. "/sub"
t.file("repo/.git/HEAD", "ref: refs/heads/main\n")
t.file("repo/.git/refs/heads/.keep", "")
t.file("repo/.git/objects/.keep", "")
t.file("repo/.ned/project.toml", '[options]\n"files.editorconfig" = false\n')

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then return end
    t.proc.run("sleep", "0.02")
  end
  error("waiting for " .. what .. "\n" .. t.screen() .. "\n" .. (t.buffer("Messages") or ""))
end

local function cached(dir)
  return t.lua(("return ned.project.root(%q)"):format(dir))
end

local function project(root, nested)
  wait_for(function()
    return cached(sub) == root and cached(sub .. "/deep") == (nested or root)
      and cached(repo) == repo
  end, "the nearest marker at " .. root)
  local line = t.lua "return ned.modeline.format()"
  t.ok(line:find("sub/x.txt", 1, true), line)
  t.eq(line:find("repo/sub/x.txt", 1, true) ~= nil, root == repo, line)
  t.eq(t.lua "return ned.opt.files.editorconfig", root ~= repo)
end

local function files(outer_expected)
  t.keys "M-t"
  wait_for(function() return (t.buffer("completions") or ""):find("x.txt", 1, true) end, "project files")
  local rows = t.buffer("completions")
  t.ok(rows:find("y.txt", 1, true), rows)
  t.eq(rows:find("outer.txt", 1, true) ~= nil, outer_expected, rows)
  t.keys "C-g"
  t.settle()
end

local function change(command, path)
  local result = t.proc.run(command, path)
  t.eq(result.code, 0, result.stderr)
end

t.open(outer)
wait_for(function() return t.screen():find("Trust .ned/project.toml of repo?", 1, true) end, "project trust")
t.keys "M-y"
t.open(deep)
t.lua(([[
  ned.spawn(function()
    local file = ned.buffer.visit(%q)
    ned.window.current():set_buffer(file)
  end)
]]):format(repo .. "/src/../sub/x.txt"))
wait_for(function() return t.lua "return ned.buffer.current().name" == "x.txt" end, "the Lua visit")
project(repo)
files(true)
t.lua [[ ned.spawn(function() ned.command.run("dir.side_here") end) ]]
t.settle()
local function tree()
  return t.lua [[ return ned.window.side("left").buffer.dir ]]
end
t.eq(tree(), repo)

for _, marker in ipairs {
  { ".project", "M-+", "touch", "rm" },
  { ".ned", "+", "mkdir", "rmdir" },
} do
  local name, key, create, remove = (table.unpack or unpack)(marker)
  local path = sub .. "/" .. name
  t.lua(("ned.dir.open(%q)"):format(sub))
  t.settle()
  t.keys(key)
  t.type(name)
  t.keys "RET"
  wait_for(function() return cached(sub) == sub end, "a marker created in the listing")
  t.lua [[ ned.window.current():set_buffer(ned.buffer.get("x.txt")) ]]
  project(sub)
  files(false)
  change(remove, path)
  project(repo)
  t.eq(tree(), repo)

  change(create, path)
  project(sub)
  t.eq(tree(), sub)
  files(false)
  t.lua [[ ned.window.current():set_buffer(ned.buffer.get("outer.txt")) ]]
  t.keys "C-x b"
  t.lua [[ ned.picker.narrow("p") ]]
  t.settle()
  local rows = t.buffer("completions")
  t.ok(rows:find("outer.txt", 1, true) and not rows:find("x.txt", 1, true), rows)
  t.keys "C-g"
  t.lua [[ ned.window.current():set_buffer(ned.buffer.get("x.txt")) ]]
  change("touch", sub .. "/deep/.project")
  project(sub, sub .. "/deep")
  change(remove, path)
  project(repo, sub .. "/deep")
  change("rm", sub .. "/deep/.project")
  project(repo)
  files(true)
end

t.lua [[ ned.opt.project.root_markers = { ".git", ".workspace" } ]]
t.settle()
change("touch", sub .. "/.workspace")
project(sub)
change("rm", sub .. "/.workspace")
project(repo)

-- The marker belongs to sub, even though the event is in its .meta directory.
t.lua [[ ned.opt.project.root_markers = { ".git", ".meta/project" } ]]
t.settle()
change("mkdir", sub .. "/.meta")
change("touch", sub .. "/.meta/project")
project(sub)
change("rm", sub .. "/.meta/project")
project(repo)
change("touch", sub .. "/.meta/project")
project(sub)
t.eq(t.proc.run("mv", sub .. "/.meta", sub .. "/.saved").code, 0)
project(repo)
