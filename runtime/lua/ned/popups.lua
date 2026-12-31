-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The first match wins. ned.popup.match rules in init.lua take priority.
-- Match one field per rule. Use buffer.describe to find the buffer's kind.
return {
  { kind = "output" },
  { kind = "errors" },
  { mode = "help-page" },
  { mode = "apropos" },
  { mode = "message-log" },
  { mode = "backtrace" },
  { mode = "compile-output" },
  { mode = "shell" },
  { mode = "diagnostic-list" },
  { kind = "export" },
}
