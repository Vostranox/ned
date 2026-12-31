-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Cancelling or disconnecting an API caller closes its pending question or review.
-- ext: api, proc

local t = ned.test
t.scheme "ned-adv360"
t.api.start()
local client = t.api.client()

local function give_up(pending, question, what)
  t.ok(t.api.wait_screen(question, 5000), what .. ": the question shows")
  t.api.cancel(pending)
  for _ = 1, 50 do
    if not t.screen():find(question, 1, true) then
      break
    end
    t.api.wait_screen("never shown", 20)
    t.settle()
  end
  t.ok(not t.screen():find(question, 1, true), what .. ": the question closed with the call")
end

local path = t.file("withdraw.txt", "old\n")
local proposal = t.api.send(client, "review.propose", { path = path, text = "new\n" })
give_up(proposal, "Proposal  withdraw.txt", "review.propose")
t.eq(t.buffer("proposal: withdraw.txt"), nil)
local original = assert(io.open(path, "rb"))
t.eq(original:read("a"), "old\n")
original:close()

local protected = t.file("ro.txt", "one\n")
t.open "ro.txt"
t.lua [[ ned.buffer.get("ro.txt"):insert("x") ]]
t.settle()
t.proc.run("chmod", "0444", protected)
give_up(t.api.send(client, "buffer.save", { path = protected }), "write-protected", "buffer.save")
local file = assert(io.open(protected, "rb"))
t.eq(file:read("a"), "one\n", "nothing was written")
file:close()
t.proc.run("chmod", "0644", protected)

give_up(t.api.send(client, "buffer.revert", { path = protected }), "Discard edits", "buffer.revert")
t.eq(t.lua [[ return ned.buffer.get("ro.txt").modified ]], true, "the edits stay")

local leaving = t.api.client()
t.api.send(leaving, "buffer.revert", { path = protected })
t.ok(t.api.wait_screen("Discard edits", 5000), "the question shows")
t.api.close(leaving)
for _ = 1, 100 do
  if not t.screen():find("Discard edits", 1, true) then
    break
  end
  t.api.wait_screen("never shown", 50)
  t.settle()
end
t.ok(not t.screen():find("Discard edits", 1, true), "the question closed with the connection")
t.eq(t.lua [[ return ned.buffer.get("ro.txt").modified ]], true, "and the edits stay")
