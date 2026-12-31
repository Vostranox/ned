-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "emacs"
t.keys "M-x settings.menu RET v C-h C-h"
t.settle()
t.ok((t.buffer("Help") or ""):find("settings.menu", 1, true), t.screen())
