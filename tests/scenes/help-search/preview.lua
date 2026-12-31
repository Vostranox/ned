-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- size: 150x40

-- Help search previews a table-valued option across several lines.

local t = ned.test
t.scheme "ned-adv360"
t.keys "C-c C-h C-h"
t.type "prompt.command_layouts"
t.keys "M-2"
t.keys "M-P"
t.settle()
