-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc
-- Closing a buffer cancels its pending zoxide update.

local t = ned.test
t.scheme "ned-adv360"
local program = t.proc.script(t.file("bin/slow-zoxide", "#!/bin/sh\nexec sleep 60\n"))
local db = assert(t.file("db/fixture", ""):match("^(.*)[/\\]fixture$"))
t.lua(([[ ned.opt.zoxide.program = %q; ned.env.set("_ZO_DATA_DIR", %q) ]]):format(program, db))
local file = t.file("project/recorded.txt", "one\n")
t.open(file)
local function recording()
  for _, label in ipairs(t.proc.jobs()) do
    if label:find("slow-zoxide", 1, true) and label:find(" add ", 1, true) then return true end
  end
end
for _ = 1, 100 do
  t.settle()
  if recording() then break end
  t.proc.run("sleep", "0.02")
end
t.ok(recording(), "opening the file started zoxide add")
t.lua [[ ned.spawn(function() ned.buffer.get("recorded.txt"):kill() end) ]]
t.settle()
t.ok(t.proc.wait_idle(5000), "closing the buffer stopped its zoxide add")
