-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc
-- size: 180x30

-- A wide file listing aligns modes, sizes and ages after the longest name.

local t = ned.test
t.scheme "ned-adv360"
local home = t.lua [[ return ned.env.get("HOME") ]]
t.eq(t.proc.run("sh", "-c", [[
  cd "$HOME" && test -z "$(ls -A)" && mkdir look && cd look && mkdir crates docs examples tests &&
  printf '[package]\nname = "look"\n' > Cargo.toml && printf '# lock\n' > Cargo.lock &&
  printf '# Look\n\nA listing of a project.\n' > README.md && printf '[toolchain]\n' > rust-toolchain.toml &&
  printf '#!/bin/sh\necho build\n' > build.sh && chmod +x build.sh &&
  touch -h -d '2020-01-02 03:04' * .
]]).code, 0, "the fixture, in an empty home (render the scene with `cargo xtask png`)")
t.lua(([[
  ned.opt.dir.header_details = true
  ned.opt.dir.free_space = false
  ned.opt.project.root_markers = {}
  ned.opt.prompt.layout = "list"
  ned.dir.open(%q)
]]):format(home .. "/look"))
t.settle()
t.keys "C-x C-f"
t.advance(300)
t.settle()
