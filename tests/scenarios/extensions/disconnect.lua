-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: api, proc
-- Keep the process alive while its serving connection closes after a rejected reply.
local t = ned.test
t.scheme "ned-adv360"
t.api.start()
local script = t.file("serve", [=[#!/bin/sh
printf '%s' "$NED_EXTENSION_TOKEN" > "$0.token"
while [ ! -f "$0.release" ]; do sleep 0.05; done
]=])
local program = t.proc.script(script)
t.lua(([[ned.extension.add("example", { program = %q })]]):format(program))
local token
for _ = 1, 500 do
  t.settle()
  local f = io.open(script .. ".token", "rb")
  if f then
    token = f:read("a")
    f:close()
    if #token == 32 then break end
  end
  t.proc.run("sleep", "0.02")
end
t.ok(token and #token == 32, "the extension started")
local function attach()
  local c = t.api.client()
  t.api.call(c, "extension.attach", { token = token })
  return c
end
local client = attach()
local pid = t.lua [[return ned.extension.list()[1].pid]]
t.ok(pid, "the extension process is registered")
t.api.call(client, "command.register", { name = "example.run", doc = "Run the example." })
t.api.call(client, "keymap.bind", { keys = "<f7>", command = "example.run" })
t.keys "<f7>"
local call = t.api.call(client, "extension.next")
t.eq(call.name, "example.run")
local rejected = t.api.try(client, "extension.reply", { id = call.id, message = false })
t.ok(rejected.error, "a malformed reply was refused")
t.api.close(client)
local next_client = attach()
t.ok(t.api.wait_screen("Extension example stopped before it answered", 5000), t.screen())
t.eq(t.lua [[return ned.extension.list()[1].pid]], pid, "the same process is still running")
t.keys "<f7>"
call = t.api.call(next_client, "extension.next")
t.api.call(next_client, "extension.reply", { id = call.id, message = "answered again" })
t.ok(t.api.wait_screen("answered again", 5000), t.screen())
t.api.close(next_client)
t.file("serve.release", "")
