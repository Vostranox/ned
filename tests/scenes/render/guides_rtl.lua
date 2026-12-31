-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 60x16

-- Indent guides follow paragraph direction and emphasize the block containing point.

local t = ned.test
t.area_keys()
t.lua [[ ned.opt.modeline.path = "name" ]]
t.lua [[ ned.opt.ui.indent_guides = true ]]
t.file(
  "guides.c",
  table.concat({
    "int main(void) {",
    "    if (ready) {",
    "        start();",
    "",
    "        while (running) {",
    "            step();",
    "        }",
    "    }",
    "    return 0;",
    "}",
    "",
  }, "\n")
)
t.file("bidi.txt", "שלום עולם\n123 שלום\nhello, world\n")
t.open "guides.c"
t.keys "C-n C-n C-n C-n C-n C-e"
t.lua [[ ned.window.current():split("below") ]]
t.open "bidi.txt"
t.settle()
