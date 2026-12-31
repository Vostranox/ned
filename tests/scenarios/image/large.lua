-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- A large JPEG opens without prompting and decodes off the core at reduced resolution.

local t = ned.test
t.area_keys()

-- Comment segments pad the file. Two one-bit codes per grey block pack four blocks into a byte.
local function large_jpeg(w, h, padding)
  local function be16(n)
    return string.char(n // 256, n % 256)
  end
  local parts = { "\255\216" }
  local comment = "\255\254\255\255" .. string.rep(" ", 65533)
  for _ = 1, padding do
    parts[#parts + 1] = comment
  end
  parts[#parts + 1] = "\255\219\0\67\0" .. string.rep("\1", 64)
  parts[#parts + 1] = "\255\192\0\11\8" .. be16(h) .. be16(w) .. "\1\1\17\0"
  for _, class in ipairs { "\0", "\16" } do
    parts[#parts + 1] = "\255\196\0\20" .. class .. "\1" .. string.rep("\0", 15) .. "\0"
  end
  parts[#parts + 1] = "\255\218\0\8\1\1\0\0\63\0"
  parts[#parts + 1] = string.rep("\0", (w // 8) * (h // 8) // 4)
  parts[#parts + 1] = "\255\217"
  return table.concat(parts)
end

local bytes = large_jpeg(8000, 6000, 470)
t.ok(#bytes > 30 * 1000 * 1000, "a 30 MB file: " .. #bytes)
local path = t.file("big.jpg", bytes)

local function picture()
  return t.lua "return ned.modeline.format()"
end

local function shows(pattern, why)
  for _ = 1, 600 do
    t.settle()
    if picture():find(pattern) then
      break
    end
    t.proc.run("sleep", "0.05")
  end
  t.ok(picture():find(pattern), why .. ": " .. picture())
end

t.open(path)
t.ok(not t.screen():find("is large", 1, true), "no question")
shows("JPEG 8000x6000 %d+%%", "fitted to the window")
t.eq(t.lua "return ned.buffer.current().mode", "image")
local fitted = tonumber(picture():match "8000x6000 (%d+)%%")
t.keys "0"
shows("JPEG 8000x6000 100%%", "1:1")
t.ok(t.buffer("Messages"):find("within 32 MB", 1, true), "the cap is said")

t.keys "s w -"
shows("JPEG 8000x6000 %d%%", "zoomed out from the fit")
local smaller = tonumber(picture():match "8000x6000 (%d+)%%")
t.ok(smaller < fitted, ("%d%% is smaller than the fit's %d%%"):format(smaller, fitted))
