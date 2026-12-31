-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Reading a masked prompt through the agent API returns only the displayed asterisks.
-- ext: api

local t = ned.test
t.area_keys()
local ok, err = t.config [[
  ned.command.define("test.secret", {
    doc = "Read a secret and insert its length.",
    run = function(cx)
      local secret = ned.prompt.text { prompt = "Password: ", masked = true }
      cx.buffer:insert("<" .. #secret .. ">")
    end,
  })
  ned.keymap.set("global", "<f5>", "test.secret")
]]
t.ok(ok, err)
t.api.start()
local agent = t.api.client { class = "agent" }
t.keys "<f5>"
t.settle()
t.type "hunter2"
t.settle()
local prompt
for _, b in ipairs(t.api.call(agent, "buffer.list", {}).buffers) do
  if tostring(b.name):find("Minibuf", 1, true) then
    prompt = b.buffer
  end
end
t.ok(prompt, "the agent lists the prompt's buffer")
local read = t.api.call(agent, "buffer.read", { buffer = prompt })
local text = type(read.text) == "table" and read.text.text or read.text
t.eq(text, "Password: *******", "and reads only the stars")
t.keys "RET"
t.settle()
t.expect_text("scratch", "<7>", "the command got the text")
