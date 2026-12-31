-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: watch
-- Replacing a directory with a file clears its expanded rows and releases its watch.

local t = ned.test
t.area_keys()
local dir = t.file("tree/keep", ""):match("^(.*)[/\\]keep$")
local path = dir .. "/entry"
local moved = dir .. "/../moved"
t.mkdir(path)
t.lua(([[ ned.dir.open(%q) ]]):format(dir))
t.settle()

local function entry()
  return t.lua [[
    local b = ned.buffer.current()
    local at = assert(b:text(0, b:len()):find(" entry\n", 1, true))
    local kind = ned.dir.entry_at(b, at).kind
    for _, d in ipairs(ned.decor.namespace("dirvish-collapse"):get(b)) do
      if d.from == at then return kind .. " " .. d.face end
    end
    return kind
  ]]
end

local function changed(kind)
  t.ext("watch", "inject", path, kind)
  t.ok(t.ext("watch", "wait_idle"))
  t.settle()
end

t.eq(entry(), "dir dir-collapse-empty-dir")
assert(os.rename(path, moved))
t.file("tree/entry", "file contents")
changed("modified")
t.eq(entry(), "file", "the replacement file loses the empty-directory face")
assert(os.remove(path))
assert(os.rename(moved, path))
changed("created")
t.eq(entry(), "dir dir-collapse-empty-dir", "the replacement directory is probed again")

t.file("tree/entry/child", "")
changed("modified")
t.eq(entry(), "dir", "a non-empty directory loses its empty face")
local function subscriptions()
  return t.ext("watch", "stats").subscriptions
end
local before = subscriptions()
t.lua [[
  local b = ned.buffer.current()
  local at = assert(b:text(0, b:len()):find(" entry\n", 1, true))
  ned.view.current():set_selections({ at })
]]
t.keys "TAB"
t.settle()
local function shows_child()
  return t.lua [[ local b = ned.buffer.current(); return b:text(0, b:len()):find(" child\n", 1, true) ~= nil ]]
end
t.ok(shows_child())
t.eq(subscriptions(), before + 1, "expanding the subtree watches its directory")
assert(os.rename(path, moved))
t.file("tree/entry", "replacement")
changed("modified")
t.eq(entry(), "file")
t.ok(not shows_child(), "a file cannot keep the previous directory's expanded rows")
t.eq(subscriptions(), before, "refresh releases the missing subtree's watch")
