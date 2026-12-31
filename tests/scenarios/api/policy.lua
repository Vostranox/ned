-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The API checks caller permissions and keeps password input out of the key log.
-- ext: api

local t = ned.test
t.area_keys()
local path = t.file("notes.txt", "abc\n")
t.api.start()
local user = t.api.client()
t.api.call(user, "file.open", { path = path, focus = false })
local agent = t.api.client { class = "agent" }

local function edit(revision)
  return {
    path = path,
    base_revision = revision,
    edits = { { range = { start = { line = 0, character = 0 }, ["end"] = { line = 0, character = 1 } }, text = "A" } },
  }
end
t.eq(t.api.try(agent, "buffer.edit", edit(nil)).error.kind, "invalid_argument", "an agent names its revision")
local revision = t.api.call(user, "buffer.read", { path = path }).revision
-- The default review policy would open a proposal instead of a notification.
t.lua [[ ned.api.set_policy("agent", "buffer.edit", "prompt") ]]
local pending = t.api.send(agent, "buffer.edit", edit(revision))
t.ok(t.api.wait_screen("wants buffer.edit notes.txt", 5000), "the user is asked in the echo area")
t.type "yes it"
t.eq(t.api.poll(pending), nil, "typing answers nothing")
t.eq(t.buffer("scratch"), "yes it", "and no key is taken")
t.ok(t.api.wait_screen("wants buffer.edit notes.txt", 5000), "the echo area shows it while it waits")
t.keys "M-x notify.act RET"
t.ok(t.api.wait_screen("wants buffer.edit notes.txt", 5000), "notify.act's prompt says what it answers")
t.keys "allow RET"
t.ok(t.api.wait(pending).result, "allowed by the user")
t.expect_text("notes.txt", "Abc\n")
local audit = t.api.audit()
t.eq(audit[#audit].decision, "allowed by the user")

t.eq(t.api.try(agent, "lua.eval", { code = "return 1" }).error.kind, "permission_denied")
t.eq(t.api.try(agent, "askpass.read", { prompt = "Password: " }).error.kind, "permission_denied")
local job = t.api.client { class = "job" }
t.eq(t.api.try(job, "buffer.read", { path = path }).error.kind, "permission_denied")

local asked = t.api.send(job, "askpass.read", { prompt = "Password for 'https://host': " })
t.ok(t.api.wait_screen("Password for", 5000), "the askpass prompt opens")
t.keys "p w DEL a s s RET"
t.eq(t.api.wait(asked).result.answer, "pass")
t.ok(not t.screen():find("pass", 1, true), "the secret was never shown")
t.keys "M-x help.lossage RET"
local lossage = t.buffer("Help")
t.ok(lossage:find("command.execute", 1, true), "lossage shows the keys around the password")
t.ok(not lossage:find("delete_backward_char", 1, true), "but not the password's")
