-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Closing a persistent server's frame keeps its buffers alive for the next client.
-- ext: api

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.server.persistent = true ]]
local server = t.api.start()
local me = t.api.client { class = "user" }

local file = t.file("work/notes.txt", "saved\n")
t.open(file)
t.lua [[ ned.buffer.current():insert("unsaved ") ]]
t.lua [[ ned.window.current():split("right") ]]
local windows = t.lua [[ return #ned.window.list() ]]
t.eq(windows, 2)

t.keys "C-x C-c"
t.settle()
t.ok(not (t.echo() or ""):find("exit", 1, true), "nothing was asked")
local listed = t.api.call(me, "frame.list", {})
t.eq(#listed.frames, 0, "no frame is shown")
t.ok(listed.parked, "the last frame is parked")
t.eq(t.lua [[ return ned.buffer.get("notes.txt").modified ]], true, "the modified buffer stays")
t.eq(t.buffer "notes.txt", "unsaved saved\n")
local info = t.api.call(me, "server.info", {})
t.ok(info.persistent and info.parked and info.frames == 0, "the server runs on without a frame")

local back = t.api.call(me, "frame.new", {})
t.eq(back.status, "restored", "the next frame is the parked one")
t.eq(back.frame, listed.parked)
t.eq(t.lua [[ return #ned.window.list() ]], windows, "its windows came back")
t.eq(t.lua [[ return ned.buffer.current().name ]], "notes.txt")

local second = t.api.call(me, "frame.new", {})
t.eq(second.status, "opened")
t.eq(#t.api.call(me, "frame.list", {}).frames, 2)
t.keys "C-x C-c"
t.settle()
listed = t.api.call(me, "frame.list", {})
t.eq(#listed.frames, 1, "only the frame of C-x C-c closed")
t.eq(listed.frames[1].id, back.frame)
t.eq(listed.parked, nil)

t.eq(t.api.call(me, "frame.new", { if_none = true }).status, "existing")

local agent = t.api.client { class = "agent" }
local opened = pcall(t.api.call, agent, "frame.new", {})
t.ok(not opened, "an agent is refused frame.new")

local handed = t.file("work/from-agent.txt", "an agent's file\n")
local run = t.api.wait_process(t.api.spawn({ server.cli, handed }, { as = "agent" }), 20000)
t.eq(run.code, 0, "an agent's ned FILE succeeds: " .. tostring(run.stderr))
t.ok(t.lua [[ return ned.buffer.get("from-agent.txt") ~= nil ]], "the agent's file is open")
t.eq(#t.api.call(me, "frame.list", {}).frames, 1, "and no frame was opened for it")
