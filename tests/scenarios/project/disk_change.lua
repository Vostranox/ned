-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: watch

-- External changes to project.toml take effect even while its buffer has unsaved edits.

local t = ned.test
t.area_keys()

local function name()
  t.settle()
  return t.lua "local p = ned.project.info() return p and p.name"
end

local toml = t.file("tool/.ned/project.toml", 'name = "before"\n')
t.lua(("ned.opt.project.trusted_dirs = { %q }"):format((toml:gsub("/%.ned/project%.toml$", ""))))
t.open "tool/.ned/project.toml"
t.ok(t.ext("watch", "wait_idle"), "the file is watched")
t.eq(name(), "before")

t.file("tool/.ned/project.toml", 'name = "after"\n')
t.ext("watch", "inject", toml, "modified")
t.ok(t.ext("watch", "wait_idle"), "the hub passed the change on")
t.eq(name(), "after")

t.keys "x"
for _, now in ipairs { "again", "after" } do
  t.file("tool/.ned/project.toml", ("name = %q\n"):format(now))
  t.ext("watch", "inject", toml, "modified")
  t.ok(t.ext("watch", "wait_idle"), "the hub passed the change on")
  t.eq(name(), now, "what is on disk, not what is typed")
end

assert(os.remove(toml))
t.ext("watch", "inject", toml, "removed")
t.ok(t.ext("watch", "wait_idle"), "the hub passed the removal on")
t.eq(name(), "tool", "without the file, its directory's name")
