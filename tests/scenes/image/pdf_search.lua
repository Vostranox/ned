-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc
-- size: 100x24

-- PDF search distinguishes the current hit from other matches on the page.

local t = ned.test
t.scheme "ned-adv360"
local home = t.lua [[ return ned.env.get("HOME") ]]

-- Invisible PDF text gives stable search boxes without depending on local font rendering.
local ops = { "0.85 0.9 1 rg 0 115 400 35 re f 0.25 0.3 0.45 rg 20 127 180 10 re f 0.55 g" }
for i, width in ipairs { 340, 360, 300, 350, 220 } do
  ops[#ops + 1] = ("20 %d %d 5 re f"):format(100 - 12 * i, width)
end
ops[#ops + 1] = "BT 3 Tr /F1 10 Tf 20 87 Td (find the needle here and another needle there) Tj ET"
local stream = table.concat(ops, " ")
local out = {
  "%PDF-1.4\n",
  "1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n",
  "2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n",
  "3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 400 150] /Contents 4 0 R",
  " /Resources << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >> >> endobj\n",
  ("4 0 obj << /Length %d >> stream\n%s\nendstream endobj\n"):format(#stream, stream),
  "trailer << /Root 1 0 R >>\n%%EOF\n",
}
t.eq(t.proc.run("mkdir", "-p", home .. "/docs").code, 0)
-- The project root keeps the render's temporary path out of the mode line.
t.eq(t.proc.run("touch", home .. "/docs/.project").code, 0)
local file = assert(io.open(home .. "/docs/search.pdf", "wb"))
file:write(table.concat(out))
file:close()
t.eq(t.proc.run("touch", "-d", "2020-01-02 03:04", home .. "/docs/search.pdf").code, 0)

local function ready(echo)
  local shows = t.lua [[
    local fold = ned.decor.namespace("image"):get(ned.buffer.current())[1]
    return fold ~= nil and fold.data == true and ned.modeline.format():find("Page 1/1", 1, true) ~= nil
  ]]
  return shows and (echo == nil or (t.echo() or ""):find(echo, 1, true) ~= nil)
end
local function wait(echo)
  for _ = 1, 300 do
    t.settle()
    if ready(echo) then
      break
    end
    t.proc.run("sleep", "0.02")
  end
  t.ok(ready(echo), "the page shows: " .. tostring(echo))
end

t.open(home .. "/docs/search.pdf")
wait()
t.keys "C-s"
t.type "needle"
t.keys "RET"
wait("page 1/1: find the needle")
t.keys "C-s"
t.proc.run("sleep", "0.1")
wait("page 1/1: find the needle")
t.settle()
