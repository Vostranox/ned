-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Buffer and mode settings override frame options, which override global defaults.
-- ext: api, term

local t = ned.test
t.area_keys()
t.config [[
  ned.option.define {
    name = "test.width", type = ned.t.int { min = 1, max = 16 }, default = 4,
    doc = "Columns of something.", scopes = { "global", "frame", "mode", "buffer" },
  }
  ned.opt.test.width = 6
]]
t.eq(t.lua "return ned.opt.test.width", 6, "the global value")
t.lua [[ ned.option.set("test.width", 8, { frame = ned.frame.current() }) ]]
t.eq(t.lua "return ned.opt.test.width", 8, "the frame's value beats the global one")
t.eq(t.lua [[ return ned.option.info("test.width").scope ]], "frame")
t.lua [[ ned.option.set("test.width", 10, { mode = "plain" }) ]]
t.eq(t.lua "return ned.opt.test.width", 10, "the mode's value beats the frame's")
t.eq(t.lua [[ return ned.option.get("test.width", "global") ]], 6, "the global value is still there")
t.lua [[ ned.option.set("test.width", 2, { buffer = ned.buffer.current() }) ]]
t.eq(t.lua "return ned.opt['test.width']", 2, "the buffer's own value beats the mode's")
t.eq(t.lua [[ return ned.option.info("test.width").scope ]], "buffer")
t.lua [[ ned.option.reset("test.width", { buffer = ned.buffer.current() }) ]]
t.eq(t.lua "return ned.opt.test.width", 10, "the mode's value shows again")
t.lua [[ ned.option.reset("test.width", { mode = "plain" }) ]]
t.eq(t.lua [[ return ned.option.get("test.width", { frame = ned.frame.current() }) ]], 8)
t.lua [[ ned.option.reset("test.width", { frame = ned.frame.current() }) ]]
t.eq(t.lua "return ned.opt.test.width", 6, "reset: the global value shows again")
t.lua [[ ned.option.reset("test.width") ]]
t.eq(t.lua "return ned.opt.test.width", 4, "and the default below everything")
t.eq(t.lua [[ return ned.option.info("test.width").source.kind ]], "default")

t.lua [[ ned.option.set("font.size", 12, { frame = ned.frame.current() }) ]]
t.eq(t.lua [[ return ned.option.get("font.size", { frame = ned.frame.current() }) ]], 12,
  "a frame's own font size")
t.eq(t.lua [[ return ned.option.get("font.size", "global") ]], 10.5, "the other frames keep the global one")
t.lua [[ ned.option.reset("font.size", { frame = ned.frame.current() }) ]]
local refused = t.lua [[
  return tostring(select(2, pcall(ned.option.set, "font.family", "Iosevka", { frame = ned.frame.current() })))
]]
t.ok(refused:find("font.family cannot be set at that scope", 1, true), refused)

if t.term.engine() ~= "ghostty" then
  print("options/frame: this build has no terminal engine")
  return
end
t.api.start()
local me = t.api.client { class = "user" }
local opened = t.api.call(me, "frame.new", {
  options = { ["frame.class"] = "com.local.quake", ["frame.opacity"] = "70" },
  terminal = { "/bin/sh" },
})
t.eq(opened.status, "opened")
t.lua(([[ quake = nil; for _, f in ipairs(ned.frame.list()) do if f.id == %d then quake = f end end ]]):format(opened.frame))
t.eq(t.lua [[ return ned.option.get("frame.opacity", { frame = quake }) ]], 70, "the new frame's own")
t.eq(t.lua [[ return ned.option.get("frame.class", { frame = quake }) ]], "com.local.quake")
t.eq(t.lua [[ return ned.option.get("frame.opacity", "global") ]], 100, "the other frames keep theirs")
t.ok(t.lua [[ return ned.window.current().buffer.name:find("sh", 1, true) ~= nil ]], "it shows a terminal")
local bad = t.api.try(me, "frame.new", { options = { ["frame.opacity"] = "170" } })
t.eq(bad.error and bad.error.kind, "invalid_argument", "a value that does not fit opens no frame")
t.ok(bad.error.message:find("frame.opacity", 1, true), bad.error.message)
t.eq(t.lua [[ return #ned.frame.list() ]], 2, "no third frame")
