-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
return function(buf, name)
  local s = t.buffer(buf)
  local at = assert(s:find(" " .. name .. "\n", 1, true), "no line of " .. name .. " in:\n" .. s)
  t.lua(("ned.view.current():set_selections({ %d })"):format(at))
end
