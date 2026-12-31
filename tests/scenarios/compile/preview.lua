-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term, api

local t = ned.test
t.scheme "ned-adv360"
t.file("demo/.project", "")
t.open(t.file("demo/work.txt", ""))
t.keys "SPC n h"
t.type(t.windows and "powershell -NoProfile -Command \"echo ready; Start-Sleep 30\"" or "echo ready; sleep 30")
t.keys "RET"
t.ok(t.api.wait_screen("ready", 10000), t.screen())
t.keys "M-x jobs.list RET"
t.eq(t.lua [[ return ned.buffer.current().name ]], "jobs")
t.keys "<backspace>"
t.eq(t.lua [[ return ned.buffer.current().name ]], "jobs", "preview keeps focus on the job")
