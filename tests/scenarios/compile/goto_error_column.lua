-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- rustc counts characters, so a tab and a multibyte character each occupy one error column.

local t = ned.test
t.area_keys()
t.lua [[ ned.env.set("SHELL", "/bin/sh") ]]

local function wait_for(ready, what)
  for _ = 1, 1000 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what)
end

local function footer()
  return t.buffer("compile"):match("\nCompilation [^\n]* at [^\n]*\n$") ~= nil
end

t.file("src/main.rs", "fn main() {\n\tlet é = 1; let x = y;\n}\n")
local script = t.file("fake-cargo.sh", table.concat({
  "printf 'error[E0425]: cannot find value `y` in this scope\\n'",
  "printf ' --> src/main.rs:2:21\\n  |\\n'",
  "exit 101",
}, "\n") .. "\n")
local root = script:match("^(.*)/fake%-cargo%.sh$")
t.open "src/main.rs"
t.lua(([[ ned.compile.run { command = "sh fake-cargo.sh build", cwd = %q } ]]):format(root))
wait_for(footer, "the compilation's end")
local text = t.buffer("compile")
t.ok(text:find("\nCompilation exited abnormally with code 101 at ", 1, true), "the footer")

local function point_at_end()
  return t.lua [[
    local v = ned.view.current()
    return v:selections()[1].head == v.buffer:len()
  ]]
end
t.eq(point_at_end(), true, "the popup's point followed the output")

local function comma()
  t.keys ","
  t.settle()
  return t.lua [[
    for _, v in ipairs(ned.view.list()) do
      if v.buffer.name == "main.rs" then
        local head = v:selections()[1].head
        v:set_selections({ 0 })
        return { char = v.buffer:text(head, head + 1) }
      end
    end
  ]]
end
t.eq(comma().char, "y", "the character rustc's column 21 names")
t.eq(t.lua [[ return ned.view.current().buffer.name ]], "compile", "the focus stays in the list")

-- The old error moves to line 3. The same coordinates in the next build name the new line 2.
t.lua [[ ned.spawn(function()
  local b = ned.buffer.get("main.rs")
  b:insert(b:pos { line = 2 }, "\tlet é = 1; let x = z;\n")
  b:save()
  _G.saved = true
end) ]]
wait_for(function() return t.lua "return _G.saved" end, "saving the new line")
t.keys "g"
wait_for(footer, "the second compilation's end")
t.eq(point_at_end(), true, "the point follows the new output")
t.eq(comma().char, "z", "the new build's first error")
