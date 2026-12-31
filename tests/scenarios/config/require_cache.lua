-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- After startup, uncached modules require a task. Reloading settings refreshes the cache.

local t = ned.test
t.area_keys()
local function write(name, source)
  t.lua(([[
    ned.spawn(function()
      ned.fs.write(ned.dirs.config .. "/lua/" .. %q, %q, { create_parents = true })
    end)
  ]]):format(name, source))
  t.settle()
end
write("user/flat.lua", "flat_runs = (flat_runs or 0) + 1 return { name = 'flat' }")
write("user/tree/init.lua", "return { name = 'tree' }")
local ok, err = t.config [[
  flat = require("user.flat").name
  tree = require("user.tree").name
]]
t.ok(ok, err)
t.eq(t.lua "return flat .. ' ' .. tree", "flat tree", "startup requires read ?.lua and ?/init.lua")
t.expect_messages "^%[ned%]%[ok%] init%.lua [%d.]+ ms"

t.eq(t.lua "return require('user.flat').name", "flat", "a loaded module comes from package.loaded")
t.lua "package.loaded['user.flat'] = nil"
t.eq(t.lua "return require('user.flat').name", "flat", "a cached module loads outside a task")
t.eq(t.lua "return flat_runs", 2, "it ran again from the cache")

write("user/late.lua", "return { name = 'late' }")
local missed = t.lua "return tostring(select(2, pcall(require, 'user.late')))"
t.ok(missed:find("module 'user.late' not found", 1, true), missed)
t.ok(missed:find("module not cached", 1, true), missed)
t.lua [[
  ned.spawn(function()
    late = require("user.late").name
    local ok, why = pcall(require, "user.nowhere")
    nowhere = tostring(why)
  end)
]]
t.settle()
t.eq(t.lua "return late", "late", "inside a task a miss reads the module")
t.ok(t.lua("return nowhere"):find("no file '.*user/nowhere%.lua'"), t.lua "return nowhere")
t.lua "package.loaded['user.late'] = nil"
t.eq(t.lua "return require('user.late').name", "late", "the module a task read is cached")

write("user/later.lua", "return { name = 'later' }")
write("user/late.lua", "return { name = 'updated' }")
local config = t.lua "return ned.dirs.config"
t.file(config .. "/lua/user/large.lua", "--" .. string.rep(" ", 1024 * 1024) .. "\nreturn 42")
t.file(config .. "/lua/user/large/init.lua", "return 17")
ok, err = t.config [[ large = require("user.large") ]]
t.ok(ok, err)
t.eq(t.lua "return large", 42, "startup chooses the file before its init.lua")
t.lua "large = nil"
t.keys "M-x settings.reload RET"
t.settle()
t.eq(t.lua "return large", 42, "a large module still precedes a cached init.lua on reload")
t.eq(t.lua "return require('user.later').name", "later", "settings.reload refilled the cache")
t.eq(t.lua "return require('user.late').name", "updated", "reload drops modules first loaded outside init.lua")
local embedded = t.lua "return type(require('ned.popups'))"
t.eq(embedded, "table", "the embedded ned.* modules load from the binary")
write("ned/shadow.lua", "return 'shadowed'")
local shadow = t.lua "return tostring(select(2, pcall(require, 'ned.shadow')))"
t.ok(shadow:find("no embedded module", 1, true), "user files cannot shadow ned.*: " .. shadow)
t.lua [[ ned.spawn(function() in_task = tostring(select(2, pcall(require, "ned.shadow"))) end) ]]
t.settle()
local in_task = t.lua "return in_task"
t.ok(in_task:find("no embedded module", 1, true), "not inside a task either: " .. in_task)
t.keys "M-x settings.reload RET"
t.settle()
t.ok(not t.lua("return tostring(select(2, pcall(require, 'ned.shadow')))"):find("shadowed", 1, true),
  "nor once the cache is refilled")
