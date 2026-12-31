-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The custom scheme example overrides selected keys and inherits Emacs movement.

local t = ned.test
t.install_example_scheme "my-scheme"
t.scheme "emacs"
local ok, err = t.config [[ned.opt.keys.scheme = "my-scheme"]]
t.ok(ok, err)
t.settle()
t.eq(t.lua [[ return require("ned.layouts").active() ]], "my-scheme")

local function command(key)
  return t.lua(("return ned.keymap.lookup(%q).cmd"):format(key))
end
t.file(".project", "")
t.open(t.file("notes.txt", "one\n"))
t.eq(command "<f5>", "file.recent")
t.eq(command "C-z", nil)
t.eq(command "M-m v h", "compare.with_head", "a new group")
t.eq(command "M-m a S", "agents.send_target", "a new key in an inherited group")
t.eq(command "M-m a s", "agents.send")
t.eq(command "M-m p f", "file.find_project", "the inherited leader")
t.eq(command "C-x C-f", "file.find")
t.keys "C-z"
t.expect_text("notes.txt", "one\n")
t.keys "<f5>"
t.settle()
t.ok(t.lua [[ return ned.picker.session() ~= nil ]])
t.resize(120, 40)
t.keys "C-g M-m"
t.settle()
t.eq((t.buffer "key-hints" or ""):match "v → (%S+)", "+Compare", "the title of the new group")
t.keys "C-g"
t.keys "C-f"
t.eq(t.lua [[ return ned.view.current():selections()[1].head ]], 1, "Emacs moves right")

-- The commented line starts in normal state.
local file = assert(io.open(t.root() .. "/examples/keys/my-scheme.lua"))
local text = file:read("a")
file:close()
local modal, count = text:gsub("\n  %-%- initial_states", "\n  initial_states")
t.eq(count, 1, "one line to uncomment")
t.lua(("ned.modal.initial_state(load(%q)().initial_states)"):format(modal))
t.open(t.file("modal.txt", "one\n"))
t.eq(t.lua [[ return ned.modal.current() ]], "normal")
t.keys "l ESC l i X ESC"
t.expect_text("modal.txt", "onXe\n")
