-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- Moving through video previews cancels obsolete thumbnail jobs.

local t = ned.test
t.area_keys()

for i = 1, 5 do
  t.file(("vids/v%d.mp4"):format(i), "not really a video " .. i)
end
local dir = t.file("vids/zz.txt", "text"):match("^(.*)/zz%.txt$")
local script = t.file("bin/ffmpegthumbnailer", [[#!/bin/sh
case "$2" in *v5.mp4) : > "$0.ready" ;; esac
exec tail -f "$0" >/dev/null
]])
local fake = t.proc.script(script)
local bin = fake:match("^(.*)/ffmpegthumbnailer")
t.lua(([[ ned.opt.env.path_prepend = { %q } ]]):format(bin))

local function running()
  return t.processes_naming(fake)
end

local function text()
  return t.lua [[ local b = ned.window.current().buffer return b:text(0, b:len()) ]]
end
local function go(name)
  local at = text():find(" " .. name .. "\n", 1, true)
  assert(at, "no line of " .. name .. " in " .. text())
  t.lua(("ned.window.current():set_selections({ %d })"):format(at))
  t.settle()
end

t.lua(([[ ned.dir.open(%q) ]]):format(dir))
t.settle()
go "v1.mp4"
t.keys "r"
t.settle()
for i = 2, 5 do
  go(("v%d.mp4"):format(i))
end
-- Earlier helpers may still be shutting down when the last one starts.
local started = false
for _ = 1, 300 do
  t.settle()
  local ready = io.open(script .. ".ready")
  if ready then
    ready:close()
    started = true
    if #t.proc.jobs() == 1 then break end
  end
  t.proc.run("sleep", "0.02")
end
t.ok(started, "the thumbnailer started on v5.mp4")
local jobs = t.proc.jobs()
t.eq(#jobs, 1, "only the final thumbnail job remains")
t.ok(jobs[1]:find("v5.mp4", 1, true), jobs[1])
t.eq(running(), 1, "only the previewed video's thumbnail is being made")

go "zz.txt"
t.ok(t.proc.wait_idle(3000), "moving to text stops the thumbnail job")
t.eq(running(), 0, "a thumbnail no window waits for is cancelled")
