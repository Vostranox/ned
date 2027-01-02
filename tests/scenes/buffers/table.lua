-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: proc
-- size: 120x40

-- The buffer table groups rows under headers and distinguishes marks, modified files and tool buffers.

local t = ned.test
t.scheme "ned-adv360"
-- Using the render's home keeps the displayed directory at ~/look/ on every machine.
local home = t.lua [[ return ned.env.get("HOME") ]]
t.eq(t.proc.run("sh", "-c", [[
  cd "$HOME" && test -z "$(ls -A)" && mkdir -p look/src && cd look &&
  printf 'fn main() {\n    println!("look");\n}\n' > src/main.rs &&
  printf 'pub fn lib() {}\n' > src/lib.rs && printf 'notes\n' > notes.txt &&
  printf '# Look\n\nA list of buffers.\n' > README.md
]]).code, 0, "the fixture, in an empty home (render the scene with `cargo xtask png`)")
t.lua [[ ned.opt.project.root_markers = {} ]]
for _, file in ipairs { "README.md", "notes.txt", "src/lib.rs", "src/main.rs" } do
  t.open(home .. "/look/" .. file)
end
t.lua [[
  for _, buf in ipairs(ned.buffer.list { role = "file" }) do
    if buf.name == "notes.txt" then buf:insert(0, "more ") end
  end
]]
t.lua [[
  ned.buffer.create { name = "look/shell", kind = "terminal" }
  ned.buffer.create { name = "magit: look", kind = "git" }
  ned.buffer.create { name = "grep: lib", kind = "results" }
  -- Messages' size changes from render to render (it logs load times), and the list shows every buffer
  -- but ned's own: it goes.
  ned.spawn(function() ned.buffer.list({ kind = "messages" })[1]:kill() end)
]]
t.settle()
t.open(home .. "/look/src/main.rs")
t.lua [[ ned.spawn(function() ned.command.run("buffer.list") end) ]]
t.settle()
local function goto_row(name)
  local start = 0
  for line in t.buffer("Buffer List"):gmatch("[^\n]*\n") do
    if line:sub(5, 4 + #name) == name then
      t.lua(("ned.view.current():set_selections({ %d })"):format(start))
      return
    end
    start = start + #line
  end
  t.ok(false, "a row of " .. name)
end
goto_row "grep: lib"
t.keys "d"
goto_row "notes.txt"
t.keys "s"
goto_row "README.md"
t.settle()

-- The list includes itself. Its text contains the full file paths, so its own
-- byte count varies with the checkout path. Check file sizes before hiding the column.
local screen = t.screen()
for file, size in pairs { ["README.md"] = 27, ["notes.txt"] = 11, ["lib.rs"] = 16, ["main.rs"] = 36 } do
  local row = screen:match(file:gsub("%.", "%%.") .. "[^\n]*")
  t.ok(row and row:match("%s" .. size .. "%s"), screen)
end
t.lua [[ ned.opt.list.table_size = false ]]
t.settle()
