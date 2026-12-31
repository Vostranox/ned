-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc
-- size: 90x18

-- The project tree reveals the active file while keeping marked directories visible.

local t = ned.test
t.scheme "ned-adv360"
t.eq(t.proc.run("sh", "-c", [[
  cd "$HOME" && test -z "$(ls -A)" && mkdir -p tree/src/look tree/docs && cd tree &&
  printf '[package]\nname = "tree"\n' > Cargo.toml && printf '# Tree\n' > README.md &&
  printf 'fn main() {}\n' > src/main.rs && printf 'pub mod look;\n' > src/lib.rs &&
  printf '// the look\n' > src/look/mod.rs && printf 'guide\n' > docs/guide.md
]]).code, 0, "the fixture, in an empty home (render the scene with `cargo xtask png`)")
local home = t.lua [[ return ned.env.get("HOME") ]]
t.lua [[ ned.opt.project.root_markers = {} ]]
t.open(home .. "/tree/README.md")
t.lua [[ ned.spawn(function() ned.command.run("dir.side") end) ]]
t.settle()
t.lua(([[
  local v = ned.window.side("left")
  for _, e in ipairs(ned.dir.entries(v.buffer, 1, v.buffer:line_count())) do
    if e.path == %q then v:set_selections({ e.start + e.cols.name[1] }) end
  end
]]):format(home .. "/tree/docs"))
t.keys "m"
t.settle()
t.lua [[ ned.spawn(function() ned.command.run("dir.side_focus") end) ]]
t.settle()
t.lua(([[ ned.spawn(function() ned.command.run("file.find", { %q }) end) ]]):format(home .. "/tree/src/look/mod.rs"))
t.settle()
