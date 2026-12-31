-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Dired updates Git status markers and applies repository commands to the selected entry.
-- ext: git

local t = ned.test
t.scheme "ned-adv360"
local top = t.file("dvc/README", "fixture\n"):match("^(.*)/README$")
local dir = top .. "/repo"

local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, table.concat({ ... }, " ") .. ": " .. out.stderr)
  return (out.stdout:gsub("\n$", ""))
end

local function eventually(check, what)
  for _ = 1, 100 do
    if check() then
      return
    end
    t.git.wait(50)
    t.settle()
  end
  t.ok(check(), type(what) == "function" and what() or what)
end

local function markers()
  return t.lua [[
    local b = ned.buffer.current()
    local names = {}
    for _, e in ipairs(ned.dir.entries(b, 1, b:line_count())) do
      names[e.line] = e.name
    end
    local out = {}
    for _, d in ipairs(ned.decor.namespace("dired-vc"):get(b)) do
      out[#out + 1] = (names[b:line_col(d.from).line] or "?") .. ":" .. d.face:gsub("^dir%-git%-", "")
    end
    table.sort(out)
    return table.concat(out, " ")
  ]]
end

t.git.git(top, "init", "-q", "-b", "main", "repo")
t.file("dvc/repo/kept.txt", "kept\n")
t.file("dvc/repo/changed.txt", "one\n")
t.file("dvc/repo/sub/inner.txt", "inner\n")
git("add", ".")
git("commit", "-q", "-m", "First")
t.file("dvc/repo/changed.txt", "two\n")
t.file("dvc/repo/sub/inner.txt", "inner two\n")
t.file("dvc/repo/new.txt", "new\n")

t.lua(([[ ned.dir.open(%q) ]]):format(dir))
t.settle()
t.git.wait(2000)
t.settle()
t.eq(markers(), "", "off by default: no markers")

t.lua [[
  local b = ned.buffer.current()
  for _, e in ipairs(ned.dir.entries(b, 1, b:line_count())) do
    if e.name == ".git" then ned.view.current():set_selections({ e.start + e.cols.name[1] }) end
  end
]]
t.keys "v n"
eventually(function() return (t.echo() or ""):find("No file to act on", 1, true) end, ".git cannot be staged")
t.eq(git("diff", "--cached", "--name-only"), "")

t.lua [[ ned.opt.dir.git_state = true ]]
eventually(function()
  return markers() == "changed.txt:edited new.txt:unregistered sub:edited"
end, "the changed entries are marked: " .. markers())

git("add", "changed.txt")
os.remove(dir .. "/kept.txt")
t.keys "g"
eventually(function()
  return markers() == "changed.txt:edited new.txt:unregistered sub:edited"
end, "after the refresh: " .. markers())

t.lua [[
  local b = ned.buffer.current()
  for _, e in ipairs(ned.dir.entries(b, 1, b:line_count())) do
    if e.name == "new.txt" then ned.view.current():set_selections({ e.start + #b:line(e.line) - #e.name }) end
  end
]]
t.keys "v"
t.settle()
t.ok((t.buffer("menu") or ""):find("Stage marked files", 1, true), "the menu: " .. (t.buffer("menu") or ""))
t.keys "n"
eventually(function()
  return git("status", "--porcelain", "--", "new.txt") == "A  new.txt"
end, "v n added new.txt")
eventually(function()
  return markers():find("new.txt:added", 1, true) ~= nil
end, "new.txt shows as added: " .. markers())

local plain = t.file("dvc/plain/x.txt", "x\n"):match("^(.*)/x%.txt$")
t.lua(([[ ned.dir.open(%q) ]]):format(plain))
t.settle()
t.keys "v"
t.settle()
t.keys "c"
eventually(function()
  local f = io.open(plain .. "/.git/HEAD")
  if f then
    f:close()
  end
  return f ~= nil
end, "v c made a repository")
eventually(function()
  return markers() == "x.txt:unregistered"
end, function()
  return "the new repository's untracked file is marked: " .. markers()
end)

local link = top .. "/link"
t.symlink(dir, link, true)
t.lua(([[ ned.dir.open(%q) ]]):format(link))
eventually(function()
  return markers() == "changed.txt:edited new.txt:added sub:edited"
end, function()
  return "through the link: " .. markers()
end)
t.file("dvc/repo/linked.txt", "linked\n")
t.keys "g"
eventually(function()
  return markers():find("linked.txt:unregistered", 1, true) ~= nil
end, function()
  return "a new file through the link: " .. markers()
end)
t.lua [[
  local b = ned.buffer.current()
  for _, e in ipairs(ned.dir.entries(b, 1, b:line_count())) do
    if e.name == "linked.txt" then ned.view.current():set_selections({ e.start + #b:line(e.line) - #e.name }) end
  end
]]
t.keys "v"
t.settle()
t.keys "n"
eventually(function()
  return git("status", "--porcelain", "--", "linked.txt") == "A  linked.txt"
end, "v n through the link added linked.txt")

t.lua [[ ned.opt.dir.git_state = false ]]
eventually(function()
  return markers() == ""
end, function()
  return "off: " .. markers()
end)
t.lua [[ ned.opt.dir.git_state = true ]]
eventually(function()
  return markers():find("linked.txt:added", 1, true) ~= nil
end, function()
  return "on again: " .. markers()
end)
