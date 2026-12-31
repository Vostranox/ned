-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc
-- size: 100x24

-- Marked files have distinct row tints and fringe bars with the mark column hidden.

local t = ned.test
t.scheme "ned-adv360"
-- Using the render's home keeps the header at ~/look/ on every machine.
local home = t.lua [[ return ned.env.get("HOME") ]]
t.eq(t.proc.run("sh", "-c", [[
  cd "$HOME" && test -z "$(ls -A)" && mkdir look && cd look && mkdir -p crates docs/guide src &&
  printf '[package]\nname = "look"\n' > Cargo.toml && printf '# lock\n' > Cargo.lock &&
  printf '# Look\n\nA listing.\n' > README.md && printf '#!/bin/sh\necho build\n' > build.sh &&
  chmod +x build.sh && printf 'notes\n' > notes.txt && printf 'old\nlog\n' > old.log &&
  printf 'PNG' > photo.png && printf 'fn main() {}\n' > src/main.rs &&
  printf 'pub fn lib() {}\n' > src/lib.rs && printf 'guide\n' > docs/guide/intro.md &&
  ln -s notes.txt latest && touch -h -d '2020-01-02 03:04' src/* docs/guide/* docs/guide * .
]]).code, 0, "the fixture, in an empty home (render the scene with `cargo xtask png`)")
-- The render's home is inside the checkout, whose project name varies.
t.lua(([[
  ned.opt.dir.header_details = true
  ned.opt.dir.free_space = false
  ned.opt.dir.collapse = true
  ned.opt.project.root_markers = {}
  ned.dir.open(%q)
]]):format(home .. "/look"))
t.settle()
local listing = t.lua [[ return ned.buffer.current().name ]]
local function goto_name(name)
  local at = t.buffer(listing):find(" " .. name .. "\n", 1, true)
  t.ok(at, "a line of " .. name)
  t.lua(("ned.view.current():set_selections({ %d })"):format(at))
end
goto_name "src"
t.keys "TAB"
t.settle()
goto_name "photo.png"
t.keys "m"
t.keys "* c * K"
for _, name in ipairs { "Cargo.toml", "README.md" } do
  goto_name(name)
  t.keys "m"
end
goto_name "old.log"
t.keys "d"
goto_name "build.sh"
t.settle()
