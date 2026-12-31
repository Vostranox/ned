-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.prompt.layout = "list" ]]
local command = "return ned.opt.agents.acp_adapters.codex.command"
local bundled = t.lua(command)
local ok, err = t.config [[
  ned.opt.agents.acp_adapters = { codex = { command = "custom", env = { TEST_VALUE = "private-value" } } }
]]
t.ok(ok, err)

local function change(name)
  t.keys "M-x settings.change RET"
  t.type(name)
  t.keys "RET"
end

change "agents.acp_adapters"
t.keys "RET"
t.eq(t.lua(command), "custom")
change "agents.acp_adapters"
t.type ", broken"
t.keys "RET"
local retry = t.lua "return ned.buffer.current():text()"
t.ok(retry:find("Enter name = value pairs", 1, true) and retry:find(", broken$"))
t.keys "C-g"
change "agents.acp_adapters"
local incomplete = ', local = { label = "Local" }'
t.type(incomplete)
t.keys "RET"
retry = t.lua "return ned.buffer.current():text()"
t.ok(retry:find("missing command", 1, true) and retry:sub(-#incomplete) == incomplete)
t.keys "C-g"
t.eq(t.lua(command), "custom")
local history = t.lua [[ return table.concat(ned.history.get("minibuffer"), " ") ]]
t.ok(not history:find("private-value", 1, true), "no answer enters shared history")

t.file(t.lua("return ned.dirs.config") .. "/init.lua", "")
t.keys "M-x settings.reload RET"
t.settle()
t.eq(t.lua(command), bundled, "removing the assignment takes effect on reload")

change "buffers.kill_others_keep"
t.keys "DEL RET"
t.ok(t.lua [[ return ned.buffer.current():text():find("Enter a JSON array", 1, true) ~= nil ]])
t.keys "] RET"
t.eq(t.lua [[ return ned.option.info("buffers.kill_others_keep").source.kind ]], "default")

local source = [[ return ned.option.info("prompt.command_layouts").source.kind ]]
change "prompt.command_layouts"
t.keys "RET"
t.eq(t.lua(source), "default")
t.keys "M-x settings.menu RET c C RET"
t.eq(t.lua(source), "default")
t.keys "C-g C-g"
