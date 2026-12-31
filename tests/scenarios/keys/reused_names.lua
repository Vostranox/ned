-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- An old state or mode cannot pick up a new owner's bindings.
local t = ned.test
t.scheme "emacs"
t.lua [[
  local state = ned.modal.state { name = "panel" }
  ned.modal.enter("panel")
  state:remove()
  ned.keymap.set("panel", "<f17>", "file.save")
  panel = ned.mode.define_major("panel", {})
]]
t.ok(t.lua [[ return ned.keymap.lookup("<f17>").cmd ~= "file.save" ]])
t.lua [[ ned.mode.set("panel") ]]
t.eq(t.lua [[ return ned.keymap.lookup("<f17>").cmd ]], "file.save")
t.lua [[
  ned.keymap.set("panel", "<f18>", "file.find")
  ned.keymap.set("panel", "<f20> a", "file.save")
  local prefix = ned.keymap.get("panel", "<f20>")
  panel:remove()
  local ref = ned.keymap.ref("panel")
  local forward = ned.keymap.set(ref, "<f19>", "file.save")
  ned.keymap.set_maps { panel = { ["<f20> b"] = "file.find" } }
  panel = ned.mode.define_major("panel", {})
  assert(ned.keymap.lookup("<f18>").cmd == "file.find")
  assert(ned.keymap.lookup("<f19>").cmd == "file.save")
  assert(ned.keymap.get(ref, "<f20>") == prefix)
  assert(ned.keymap.lookup("<f20> a").cmd == "file.save")
  assert(ned.keymap.lookup("<f20> b").cmd == "file.find")
  forward:remove()
  assert(ned.keymap.get("panel", "<f19>") == nil)
  panel:remove()
  ned.modal.state { name = "panel", keys = { ["<f17>"] = "buffer.list" } }
  assert(ned.keymap.get("panel", "<f18>") == nil)
  assert(not pcall(ned.keymap.set, prefix, "x", "file.save"))
]]
t.ok(t.lua [[ return ned.keymap.lookup("<f17>").cmd ~= "buffer.list" ]])
t.lua [[
  for _, name in ipairs { "copy", "button", "global C-x" } do
    assert(not pcall(ned.mode.define_major, name, {}))
  end
  assert(not pcall(ned.modal.state, { name = "normal:terminal-copy" }))
  assert(not pcall(ned.keymap.define, "global C-x"))
  ned.keymap.global("<f17> a", "file.save")
  local prefix = ned.keymap.get("global", "<f17>")
  assert(ned.keymap.get(prefix, "a") == "file.save")
  ned.keymap.set(prefix, "b", "file.find")
  assert(ned.keymap.get("global", "<f17> b") == "file.find")
  assert(not pcall(ned.keymap.set, prefix.name, "c", "file.save"))
  assert(not pcall(ned.keymap.define, "cyclic", { parents = { "cyclic" } }))
  ned.mode.define_major("cyclic", {})
]]
