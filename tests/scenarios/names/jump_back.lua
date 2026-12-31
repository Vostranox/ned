-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc, watch

-- Follow indexed definitions through four files. The lookup keys skip other navigations.
-- Running the commands by name still walks every jump.

local t = ned.test
t.scheme "ned-adv360"

local function bound(keys)
  return t.lua(("return tostring(ned.keymap.lookup(%q).cmd)"):format(keys))
end
t.eq(bound "M-,", "jump.back")
t.eq(bound "C-M-,", "jump.forward")

local listed = t.lua [[
  local names = {}
  for _, name in ipairs(ned.opt.jump.commands) do names[name] = true end
  return names
]]
for _, name in ipairs { "symbol.definition", "symbol.definition_other_window", "symbol.declaration",
                        "symbol.implementation", "symbol.type_definition", "symbol.references",
                        "symbol.search", "symbol.pick_project", "file.find_at_point" } do
  t.ok(listed[name], name .. " is a navigation")
end

local function wait_for(ready, what)
  for _ = 1, 1000 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s"):format(what, t.buffer("Messages") or ""))
end
local main = t.file("proj/main.c", "int main(void) {\n    scale_items(2);\n\n    return 0;\n}\n")
t.file("proj/util.c", "void scale_items(int n) {\n" .. ("    /* more */\n"):rep(80) .. "    sort_items(n);\n}\n")
t.file("proj/sort.c", "void sort_items(int n) {\n    read_items(n);\n}\n")
local read = t.file("proj/read.c", "void read_items(int n) {\n    (void)n;\n}\n")
t.proc.run("git", "-C", main:match("^(.*)/main%.c$"), "init", "-q")
t.open(main)
t.lua [[ ned.spawn(function() ned.command.run("index.git_files") end) ]]
wait_for(function()
  return (t.buffer("Messages") or ""):find("Indexed 4 files", 1, true)
end, "the index")
local call = t.lua [[ return ned.buffer.current():text():find("scale_items", 1, true) + 2 ]]
t.lua(("ned.view.current():set_selections({ %d })"):format(call))
local function place()
  return t.lua "return ned.buffer.current().name .. ':' .. ned.view.current():selections()[1].head"
end
t.keys "M-."
wait_for(function()
  return t.lua "return ned.buffer.current().name" == "util.c"
end, "the jump to util.c")
t.keys "g a"
local left = place()
t.keys "M-,"
t.settle()
t.eq(place(), "main.c:" .. call, "M-, returns to the call")
-- In Git repositories Adv360 binds C-M-, to the next gutter hunk.
t.keys "M-x"
t.type "jump.forward"
t.keys "RET"
t.settle()
t.eq(place(), left, "jump.forward goes back to the place M-, left")

t.scheme "emacs"
t.open(main)
t.keys "C-h w jump.back RET"
t.expect_echo "jump.back is on M-,"
t.keys "C-h w jump.forward RET"
t.expect_echo "jump.forward is on C-M-,"

t.keys "M-< C-f M-x jump.clear RET"
local paragraph = place()
t.keys "M-}"
t.ok(place() ~= paragraph, "moved a paragraph")
t.keys "M-,"
t.expect_echo "No earlier jump"
t.keys "M-x jump.back RET"
t.eq(place(), paragraph, "the paragraph jump is still in the full history")
t.keys "C-M-,"
t.expect_echo "No later jump"

local function on_call(name)
  t.keys "C-s"
  t.type(name)
  t.keys "RET C-b"
  local pos = assert(t.lua("return ned.buffer.current():text()"):find(name, 1, true)) + #name - 2
  t.eq(t.lua("return ned.view.current():selections()[1].head"), pos, name)
  return pos
end

local function follow(keys, file)
  t.keys(keys)
  wait_for(function() return t.lua("return ned.buffer.current().name") == file end, file)
end

local first = on_call("scale_items")
t.lua [[ caller = ned.view.current() ]]
follow("C-x 4 .", "util.c")
t.lua [[ callee = ned.view.current() ]]
t.ok(t.lua "return caller ~= callee", "the definition opened in another window")
t.keys "M-> M-,"
t.ok(t.lua "return ned.view.current() == caller", "back selects the original window")
t.eq(place(), "main.c:" .. first)
t.keys "C-M-,"
t.ok(t.lua "return ned.view.current() == callee", "forward selects the definition window")
t.keys "C-x 1 M-,"
t.eq(place(), "main.c:" .. first, "a closed caller leaves the call reachable")

t.keys "M-x jump.clear RET"
follow("M-.", "util.c")
local before = place()
t.keys "C-v"
t.ok(place() ~= before, "page down moved point")
local second = on_call("sort_items")
follow("M-.", "sort.c")
t.keys "C-e"
local third = on_call("read_items")
follow("M-.", "read.c")

t.open(main)
t.keys "M-<"
t.type " "
t.keys "C-x C-s"
first = first + 1
t.open(read)
t.keys "M->"
local last = place()

local function step(keys, expected)
  t.keys(keys)
  wait_for(function() return place() == expected end, keys .. " to " .. expected)
end
step("M-,", "sort.c:" .. third)

t.keys "M-x session.save RET"
t.expect_echo "Session saved"
t.keys "C-x 2 C-x o C-x 1"
t.lua [[
  ned.spawn(function()
    for _, name in ipairs { "main.c", "util.c", "sort.c", "read.c" } do
      ned.buffer.get(name):kill()
    end
  end)
]]
t.settle()
t.keys "M-x session.restore RET"
wait_for(function() return place() == "sort.c:" .. third end, "the restored call")
step("M-,", "util.c:" .. second)
step("M-,", "main.c:" .. first)
t.keys "M-,"
t.expect_echo "No earlier jump"
step("C-M-,", "util.c:" .. second)
step("C-M-,", "sort.c:" .. third)
step("C-M-,", last)
step("C-u 2 M-,", "util.c:" .. second)
step("M-- M-,", "sort.c:" .. third)
