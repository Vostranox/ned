-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Initial state rules choose a buffer's modal state. Without rules, buffers start modeless.

local t = ned.test
t.area_keys()

local function state() return t.lua "return ned.modal.current()" end
local function mode() return t.lua "return ned.mode.current()" end

t.eq(state(), "modeless", "without a table, scratch is modeless")

t.config [[ ned.modal.initial_state { prog = "normal" } ]]
t.eq(state(), "modeless", "an unknown mode cannot enable modal editing")

local ok, err = t.config [[
  local first = ned.modal.initial_state { plain = "late-state" }
  local second = ned.modal.initial_state { plain = "insert" }
  ned.modal.state { name = "late-state" }
  assert(ned.modal.current() == "insert")
  second:remove()
  assert(ned.modal.current() == "late-state")
  first:remove()
]]
t.ok(ok, err)
t.eq(state(), "modeless", "removing both rules leaves the unknown rule inactive")

t.config [[
  ned.mode.define_major("log", { files = { "*.log" } })
  ned.mode.define_major("listing", { parent = "list", files = { "*.lst" } })
  ned.mode.define_major("viewer", { files = { "*.view" }, initial_state = "special" })
  ned.modal.initial_state {
    plain = "normal", ["help-page"] = "normal", code = "normal", text = "normal",
  }
]]
t.eq(state(), "normal", "setting the table evaluates every buffer again (scratch is plain)")

local function visit(file, want_mode, want_state, why)
  t.file(file, "some text\n")
  t.open(file)
  t.eq(mode(), want_mode, file .. ": mode")
  t.eq(state(), want_state, file .. ": " .. why)
end
visit("notes.txt", "text", "normal", "the table")
visit("main.rs", "rust", "normal", "code's entry, through the parent chain")
visit("app.log", "log", "normal", "guessed: plain counts only for itself, and letters self-insert")
visit("dir.lst", "listing", "special", "guessed: page's descendants leave letters undefined")
visit("doc.view", "viewer", "special", "the mode's own initial state")
visit(".git/COMMIT_EDITMSG", "git-commit-message", "normal", "S18: text → normal")

t.lua 'ned.mode.set("help-page")'
t.eq(state(), "normal", "help-page derives from page, but the user's entry wins")
t.lua 'ned.modal.enter("insert")'
t.eq(state(), "insert", "entered by hand")
t.lua 'ned.mode.set("message-log")'
t.eq(state(), "special", "a mode change evaluates the initial state again")
t.eq(t.lua "return ned.modal.info().previous", "insert")
