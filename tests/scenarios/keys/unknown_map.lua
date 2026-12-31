-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Unknown keymap warnings name the defining file and line and respect rollback.

local t = ned.test
for _, scheme in ipairs { "emacs", "ned-adv360" } do
  t.scheme(scheme)
end
local ok, err = t.config [[
  ned.keys.set("term-char", "C-c a", "file.save")
  ned.keymap.set_many("term-char", { x = "file.save", y = "file.find" })
  ned.keymap.set_maps({ typo = { z = "file.save" } })
  ned.keys.set("hex", "<f6>", "hex.exit")
  ned.keys.set("prompt:compile-command", "<f6>", "prompt.abort")
  ned.keys.set("leader.buffers", "<f6>", "buffer.kill")
  local own = ned.keymap.define("plugin.keys")
  ned.keys.set(own, "a", "file.save")
  ned.keymap.set_many("plugin.prefix", { b = "file.find" })
  ned.keymap.global("<f7>", ned.keymap.ref("plugin.prefix"))
  ned.keymap.global("<f8>", own)
  ned.keys.set("plugin.layer", "<f9>", "file.find")
  ned.keymap.layer { name = "plugin.layer", map = "plugin.layer", priority = 700 }
  ned.keys.set("notes", "<f9>", "file.save")
  ned.mode.define_major("notes", { parent = "text" })
]]
t.ok(ok, err)
t.settle()
local log = t.buffer "Messages" or ""
local _, count = log:gsub("unknown keymap ", "")
t.eq(count, 2, log)
t.ok(log:find("[ned][warning] init.lua:1: unknown keymap term-char", 1, true), log)
t.ok(log:find("[ned][warning] init.lua:3: unknown keymap typo", 1, true), log)
t.eq(t.lua [[ return ned.keymap.lookup("<f7> b").cmd ]], "file.find")
t.eq(t.lua [[ return ned.keymap.lookup("<f8> a").cmd ]], "file.save")
t.eq(t.lua [[ return ned.keymap.lookup("<f9>").cmd ]], "file.find")

-- Getting a reference or naming a parent does not define a map.
ok, err = t.config([[
  ned.keys.set(ned.keymap.ref("term-ref"), "a", "file.save")
  ned.keymap.define("plugin.child", { parents = { "term-parent" } })
  ned.keys.set("term-parent", "a", "file.save")
]], "local.lua")
t.ok(ok, err)
t.settle()
log = t.buffer "Messages" or ""
t.ok(log:find("local.lua:1: unknown keymap term-ref", 1, true), log)
t.ok(log:find("local.lua:3: unknown keymap term-parent", 1, true), log)

local failed = t.config([[
  ned.keymap.define("plugin.gone")
  ned.keys.set("dropped", "a", "file.save")
  error("broken plugin")
]], "local.lua")
t.eq(failed, false)
ok, err = t.config([[ ned.keys.set("plugin.gone", "a", "file.save") ]], "local.lua")
t.ok(ok, err)
t.settle()
log = t.buffer "Messages" or ""
t.ok(not log:find("unknown keymap dropped", 1, true), log)
t.ok(log:find("local.lua:1: unknown keymap plugin.gone", 1, true), log)

t.lua [[
  ned.config.eval('ned.keys.unset("term-char", "C-c a")', { name = "my-keys.lua" })
]]
t.expect_messages "^%[ned%]%[warning%] my%-keys%.lua:1: unknown keymap term%-char$"

ok, err = t.config [[
  ned.keys.set("global", "C-x C-s", "file.svae")
  ned.keys.set("global", "<f6>", { cmd = "file.typo", when = function() return false end })
  ned.keys.set("global", "<f7>", "user.later")
  ned.command.define("user.later", { doc = "Runs later.", run = function() end })
]]
t.ok(ok, err)
t.settle()
log = t.buffer "Messages" or ""
t.ok(log:find("init.lua:1: unknown command `file.svae` for global C-x C-s", 1, true), log)
t.ok(log:find("init.lua:2: unknown command `file.typo`", 1, true), log)
t.ok(not log:find("unknown command `user.later`", 1, true), log)

t.scheme "emacs"
ok, err = t.config [[
  ned.keymap.global("M-u", ned.keymap.ref("gone"))
  ned.keymap.global("<f16>", "file.save")
  ned.keymap.global("<f16>", { cmd = ned.keymap.ref("missing"), when = function() return true end })
]]
t.ok(ok, err)
t.settle()
t.eq(t.lua [[ return ned.keymap.lookup("M-u").cmd ]], "case.upcase_word")
t.eq(t.lua [[ return ned.keymap.lookup("<f16>").cmd ]], "file.save")
t.ok((t.buffer "Messages"):find("unknown keymap missing", 1, true))

-- An invalid leaf can empty its parent, whichever row was written first.
ok, err = t.config [[
  ned.keymap.global("M-u", ned.keymap.ref("outer-first"))
  ned.keymap.set("outer-first", "x", ned.keymap.ref("bad-leaf"))
  ned.keymap.set("inner-first", "x", ned.keymap.ref("other-bad-leaf"))
  ned.keymap.global("<f18>", "file.find")
  ned.keymap.global("<f18>", ned.keymap.ref("inner-first"))
]]
t.ok(ok, err)
t.settle()
t.eq(t.lua [[ return ned.keymap.lookup("M-u").cmd ]], "case.upcase_word")
t.eq(t.lua [[ return ned.keymap.lookup("<f18>").cmd ]], "file.find")
