-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: proc
-- Terminal children exit even when the editor crashes.
local t = ned.test
if not t.windows then return end

local project = t.file("crash-project/sub/file.txt", "fixture"):gsub("\\", "/"):match("^(.*)/sub/file.txt$")
local script = t.file("term/private-editor.lua", ([[
local t = ned.test
local term = t.lua([=[
  return ned.terminal.open {
    cwd = %q, cmd = {"cmd.exe", "/d", "/c", "cd sub && ping -n 60 127.0.0.1"},
    name = "child"
  }:buffer().name
]=])
t.term.wait_gone(t.term.pid(term), 60000)
]]):format(project))
t.ext("proc", "crash_editor", script, project)
