-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A name can be defined later in the same load. A typo does not end the file.
local t = ned.test
t.scheme "emacs"
local ok, err = t.config [[
ned.modal.initial_state { prog = "normal" }
ned.modal.keys("global", { ["<f16>"] = "file.save" })
ned.session.recipe("scratch", { save = print, restore = print })
ned.mode.define_major("typo", { language = "bogus" })
ned.mode.opt("sample").editing.tab_width = 7
ned.command.define("sample.go", { doc = "Go.", modes = { "sample" }, run = print })
ned.keymap.layer { name = "later", map = "later-keys", priority = 700, state = "sample-state" }
ned.keymap.set("later-keys", "<f17>", "sample.go")
ned.modal.initial_state { sample = "sample-state" }
ned.modal.keys("sample-state", { ["<f18>"] = "file.save" })
ned.mode.define_major("sample", { parent = "later-parent", language = "later-lang" })
ned.modal.state { name = "sample-state" }
ned.mode.define_major("later-parent", { parent = "code" })
ned.language.define("later-lang", { display_name = "Sample" })
assert(ned.mode.opt("sample").editing.tab_width == 7)
ned.command.define("sample.menu", {
  doc = "Show.", run = print, states = { "menu:git.commit", "menu:settings.display", "leader.tabs" },
})
ned.keys.set("menu:settings.display", "<f17>", "file.save")
ned.keys.set("leader.tabs", "<f18>", "file.save")
ned.modal.keys("nav", { x = "file.save" })
local nav = ned.modal.state { name = "nav", keys = { x = "file.find" } }
assert(ned.keymap.get("nav", "x") == "file.find")
nav:remove()
assert(ned.keymap.get("nav", "x") == "file.save")
]]
t.ok(ok, err)
t.settle()
local log = t.buffer "Messages" or ""
t.ok(log:find("init.lua:1: unknown mode prog", 1, true), log)
t.ok(log:find("init.lua:2: unknown state global", 1, true), log)
t.ok(log:find("init.lua:3: unknown mode scratch", 1, true), log)
t.ok(log:find("init.lua:4: unknown language bogus", 1, true), log)
t.ok(not log:find("unknown %w+ menu:") and not log:find("unknown %w+ leader.tabs"), log)
t.ok(not log:find("unknown [%w ]+ sample") and not log:find("unknown [%w ]+ later"), log)
t.eq(t.lua [[ return ned.keymap.get("global", "<f16>") == nil ]], true)
t.lua [[ ned.mode.set("sample") ]]
t.eq(t.lua [[ return ned.modal.current() ]], "sample-state")
t.eq(t.lua [[ return ned.language.of(ned.buffer.current()) ]], "later-lang")
t.eq(t.lua [[ return ned.keymap.lookup("<f17>").cmd ]], "sample.go")
t.eq(t.lua [[ return ned.keymap.lookup("<f18>").cmd ]], "file.save")
