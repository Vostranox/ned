-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A new prune operation must show its own candidates even if the previous report was edited.
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("clone", "-q", "--bare", ".", "../origin.git")
r.git("remote", "add", "origin", "../origin.git")
r.git("tag", "old")
r.open()
r.run "git.status_dwim"
r.idle()
t.lua [[
  status_window = ned.window.current()
  status_window:set_buffer(ned.buffer.create { name = "ahead" })
]]
r.run "buffer.previous"
r.idle()
r.run "git.show_refs_head"
r.idle()
t.lua [[ refs_window = ned.window.current() ]]
local function windows()
  return t.lua [[
    local names = {}
    for _, w in ipairs(ned.window.list()) do names[#names+1] = w.buffer.name end
    return table.concat(names, ",")
  ]]
end
local before = windows()

local function preview()
  r.run "git.tag_prune"
  r.answer("Prune tags using remote", "")
  r.shows "Delete the 1 local tags listed in"
end
local function walk(command, name)
  r.run(command)
  r.idle()
  t.eq(t.lua "return ned.buffer.current().name", name, command)
end
for _, key in ipairs { "C-g", "n" } do
  preview()
  t.keys(key)
  r.idle()
  t.eq(windows(), before, "leaving the preview restored the displaced pane")
  t.lua [[ status_window:select() ]]
  walk("buffer.previous", "README")
  walk("buffer.next", "repo")
  walk("buffer.next", "ahead")
  walk("buffer.previous", "repo")
  t.lua [[ refs_window:select() ]]
end
t.lua [[
  for _, b in ipairs(ned.buffer.list()) do
    if b.name:find("Tag prune: ", 1, true) == 1 then
      previous = b
      b.read_only = false
      b:insert(0, "Keep these notes\n")
    end
  end
]]
r.git("push", "-q", "origin", "refs/tags/old")
r.git("tag", "new")
preview()
t.ok(t.lua [[
  for _, w in ipairs(ned.window.list()) do
    local b = w.buffer
    if b.name:find("Tag prune: ", 1, true) == 1 and b.read_only and b:text():find("\nnew\n", 1, true) then
      return true
    end
  end
  return false
]], t.screen())
t.keys "y"
r.eventually(function() return not r.has "refs/tags/new" end, "the previewed tag goes")
t.ok(r.has "refs/tags/old")
t.ok(t.lua [[ return previous.modified and previous:text():find("Keep these notes", 1, true) == 1 ]])

r.idle()
r.git("tag", "local-only")
r.git("-C", "../origin.git", "tag", "remote-only")
preview()
local tip = r.commit("Replacement", { ["new"] = "new\n" })
r.git("tag", "-f", "local-only")
r.git("push", "-q", "origin", "refs/tags/local-only")
t.keys "y"
r.shows "Delete the 1 tags on origin"
r.git("tag", "remote-only")
r.git("push", "-q", "--force", "origin", "refs/tags/remote-only")
t.keys "y"
r.idle()
t.eq(r.git("rev-parse", "refs/tags/local-only"), tip)
t.eq(r.git("-C", "../origin.git", "rev-parse", "refs/tags/remote-only"), tip)
