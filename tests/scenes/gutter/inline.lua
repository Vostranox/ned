-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 64x18
-- scale: 2
-- ext: git

-- Expanded gutter hunks show removed Rust lines above their replacements.

local t = ned.test
t.area_keys()
local dir = t.git.fixture("demo")

local function write(text)
  local file = assert(io.open(dir .. "/src/greet.rs", "w"))
  file:write(text)
  file:close()
end

write(table.concat({
  "/// Greets someone by name.",
  "fn greet(name: &str) -> String {",
  '    let greeting = "Hello";',
  '    format!("{greeting}, {name}!")',
  "}",
  "",
  "fn main() {",
  '    let names = ["Ada", "Grace"];',
  "    for name in names {",
  '        println!("{}", greet(name));',
  "    }",
  "}",
  "",
}, "\n"))
assert(t.git.git(dir, "add", "src/greet.rs").code == 0)
assert(t.git.git(dir, "commit", "-q", "-m", "Greet").code == 0)
write(table.concat({
  "fn greet(name: &str) -> String {",
  '    let greeting = "Good morning";',
  '    format!("{greeting}, {name}!")',
  "}",
  "",
  "fn main() {",
  '    let names = ["Ada", "Grace", "Linus"];',
  "    for name in names {",
  '        println!("{}", greet(name));',
  "    }",
  "    // Everyone is greeted.",
  "}",
  "",
}, "\n"))

t.open(dir .. "/src/greet.rs")
local function count(namespace)
  return t.lua(([[ return #ned.decor.namespace(%q):get(ned.buffer.current(), { view = ned.view.current() }) ]]):format(namespace))
end
for _ = 1, 200 do
  if count("git-gutter") > 0 then break end
  t.git.wait(25)
end
local function wait_for(n)
  for _ = 1, 200 do
    if count("git-gutter-inline") >= n then break end
    t.git.wait(25)
  end
end
t.keys "C-x v *"
wait_for(1)
t.keys "a"
wait_for(7)
t.lua "local b = ned.buffer.current(); ned.view.current():set_selections({ b:pos({ line = 1 }) })"
t.settle()
