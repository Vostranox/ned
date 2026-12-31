-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- WSL share paths and /wsl: paths refer to the same files in the project tree.
-- ext: proc

local t = ned.test
t.area_keys()
local distro = os.getenv("NED_TEST_WSL_DISTRO")
if t.lua [[ return ned.os ]] ~= "windows" or not distro or distro == "" then
  print("dir/side_wsl: needs Windows and NED_TEST_WSL_DISTRO")
  return
end
local function wsl(line)
  return t.proc.run("wsl.exe", "-d", distro, "--exec", "/bin/sh", "-c", line)
end
local home = wsl("printf %s \"$HOME\"").stdout
local base = home .. "/ned-side-tree"
t.eq(wsl(("rm -rf '%s' && mkdir -p '%s/proj/src/deep' '%s/proj/docs' && echo '# proj' > '%s/proj/README.md'"
  .. " && echo '// inner' > '%s/proj/src/deep/inner.rs' && echo guide > '%s/proj/docs/guide.md'")
  :format(base, base, base, base, base, base)).code, 0, "the project made in " .. distro)
local share = "//wsl.localhost/" .. distro .. base
local proj = "/wsl:" .. distro .. ":" .. base .. "/proj"
t.lua [[ ned.opt.project.root_markers = {} ]]

local function run(command)
  t.lua(([[ ned.spawn(function() ned.command.run(%q) end) ]]):format(command))
  t.settle()
end
local function tree()
  return t.lua [[ local v = ned.window.side("left") return v and v.buffer.name ]]
end
local function listed()
  return t.lua [[
    local b = ned.window.side("left").buffer
    local paths = {}
    for _, e in ipairs(ned.dir.entries(b, 1, b:line_count())) do paths[#paths + 1] = e.path end
    return table.concat(paths, "|")
  ]]
end
local function current()
  return t.lua [[ return ned.window.current().buffer.name ]]
end
-- A cold WSL distribution can take a minute to start.
local function wait_for(ready, what)
  for _ = 1, 240 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("ping.exe", "-n", "1", "-w", "250", "192.0.2.1")
  end
  error("timed out waiting for " .. what .. "\n" .. t.screen())
end
local function shows(...)
  local want = { ... }
  return function()
    local ok, list = pcall(listed)
    if not ok then
      return false
    end
    for _, path in ipairs(want) do
      if not list:find(path, 1, true) then
        return false
      end
    end
    return true
  end
end
local function at_point()
  return t.lua [[
    local v = ned.window.side("left")
    local e = ned.dir.entry_at(v.buffer, v:selections()[1].head)
    return e and e.path
  ]]
end

t.open(share .. "/proj/README.md")
wait_for(function() return current() == "README.md" end, "README.md")
t.eq(t.lua [[ return ned.window.current().buffer.path ]], proj .. "/README.md",
  "the share's file visits as its /wsl: name")
run "dir.side"
wait_for(shows(proj .. "/src", proj .. "/README.md"), "the tree's listing")
t.ok(tree(), "a tree")
t.ok(listed():find(proj .. "/src", 1, true) and listed():find(proj .. "/README.md", 1, true),
  "the project's root in the distribution: " .. listed())

run "dir.side_focus"
local inner = proj .. "/src/deep/inner.rs"
local inner_share = (share .. "/proj/src/deep/inner.rs"):gsub("/", "\\")
t.lua(([[ ned.spawn(function() ned.command.run("file.find", { %q }) end) ]]):format(inner_share))
wait_for(function() return current() == "inner.rs" end, "inner.rs")
wait_for(shows(inner), "inner.rs revealed")
t.ok(listed():find(inner, 1, true), "src and deep expanded: " .. listed())
t.eq(at_point(), inner, "the tree's point on it")

run "dir.side_focus"
t.keys "^"
wait_for(function() return at_point() == proj end, "the root one level up")
t.ok(listed():find(inner, 1, true) and not listed():find(proj .. "/docs/guide.md", 1, true),
  "proj and src/deep open, docs closed: " .. listed())
t.eq(at_point(), proj, "point on proj")
t.keys "^"
wait_for(function() return at_point() == "/wsl:" .. distro .. ":" .. base end, "the root two levels up")
t.ok(listed():find(inner, 1, true), "still open one more level up: " .. listed())

run "dir.side_root"
t.type "ned-side-tree/proj/src"
t.keys "RET"
wait_for(function() return shows(inner)() and not listed():find(proj .. "/README.md", 1, true) end,
  "the root moved to src")
t.ok(listed():find(inner, 1, true) and not listed():find(proj .. "/README.md", 1, true), "the root is src: " .. listed())
t.keys "^"
wait_for(shows(proj .. "/README.md"), "the root back on proj")
t.ok(listed():find(inner, 1, true), "proj again, src open: " .. listed())

run "dir.side"
t.eq(tree(), nil, "the tree hidden")
t.eq(wsl(("touch '%s/proj/.project'"):format(base)).code, 0, "the marker made")
t.lua [[ ned.opt.project.root_markers = { ".project" } ]]
t.open(share .. "/proj/docs/guide.md")
wait_for(function() return current() == "guide.md" end, "guide.md")
run "dir.side"
wait_for(shows(proj .. "/README.md", proj .. "/docs/guide.md"), "the marked root, guide.md revealed")
t.eq(at_point(), proj .. "/docs/guide.md", "the tree's point on guide.md")
wsl(("rm -rf '%s'"):format(base))
