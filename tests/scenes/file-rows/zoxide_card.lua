-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc
-- size: 100x20

-- Long paths, two branch names and an unversioned directory share the same metadata columns.

local t = ned.test
t.lua [[ ned.opt.modeline.path = "name" ]]
t.scheme "ned-adv360"
t.eq(t.proc.run("sh", "-c", [[
  cd "$HOME" && test -z "$(ls -A)" &&
  deep="$HOME/look/third_party/a-vendored-library-with-a-long-name/include/the-library/internal" &&
  mkdir -p "$deep/src/.git" "$deep/srcgen/.git" "$deep/vendor-src" .zoxide &&
  echo 'ref: refs/heads/main' > "$deep/src/.git/HEAD" &&
  echo 'ref: refs/heads/topic' > "$deep/srcgen/.git/HEAD" &&
  echo notes > look/notes.txt &&
  for dir in src src src srcgen srcgen vendor-src; do
    _ZO_DATA_DIR="$HOME/.zoxide" zoxide add "$deep/$dir"
  done
]]).code, 0, "the fixture, in the render's own empty home (render the scene with `cargo xtask png`)")
local home = t.lua [[ return ned.env.get("HOME") ]]
-- Visit before setting the database so a background zoxide add cannot race the query.
t.open(home .. "/look/notes.txt")
t.lua(string.format([[ ned.env.set("_ZO_DATA_DIR", %q) ]], home .. "/.zoxide"))
t.lua [[ ned.opt.prompt.layout = "float" ]]
t.keys "M-o"
t.settle()
t.proc.wait_idle(5000)
t.settle()
t.type "src"
t.advance(300)
t.settle()
