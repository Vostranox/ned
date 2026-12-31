-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The buffer switcher can narrow to hidden buffers or expand to recent files, pins and projects.

local t = ned.test
t.scheme "ned-adv360"
t.file(".project", "")
t.open(t.file("alpha.txt", "a\n"))
t.open(t.file("beta.txt", "b\n"))
t.lua [[
  ned.opt.prompt.layout = "list"
  ned.opt.buffers.switcher_icons = "none"
]]

local function rows()
  local out = {}
  for line in t.buffer("completions"):gmatch("[^\n]+") do
    out[#out + 1] = (line:gsub("%s+$", ""))
  end
  return table.concat(out, ",")
end

local function narrows(key)
  return t.lua(string.format("return pcall(ned.picker.narrow, %q)", key))
end

t.keys "C-x b"
t.eq(rows(), "alpha.txt,beta.txt", "the other buffer first, the current one last")
t.keys "SPC"
t.ok(rows():find("scratch", 1, true), "SPC: the hidden buffers")
t.keys "<backspace>"
t.eq(rows(), "alpha.txt,beta.txt", "<backspace> widens")
t.ok(not narrows("f"), "no files without C-/")
t.keys "C-g"

t.keys "C-/ C-x b"
t.lua [[ selected = ned.buffer.get("alpha.txt") selected.name = "new alpha" ]]
t.settle()
t.eq(t.lua [[ return ned.buffer.get(ned.picker.session().current) == selected ]], true)
t.eq(rows(), "new alpha,beta.txt")
t.lua [[ selected.name = "alpha.txt" ]]
t.settle()
for _, key in ipairs({ "b", " ", "*", "f", "m", "p" }) do
  t.ok(narrows(key), "C-/ C-x b has the source of " .. key)
end
t.ok(not narrows("z"), "no zoxide source")
t.lua [[ ned.picker.narrow(nil) ]]
t.keys "a l RET"
t.eq(t.lua "return ned.buffer.current().name", "alpha.txt")


t.keys "C-x b"
t.settle()
t.eq(t.lua [[ return ned.picker.session().current ]], "beta.txt")
t.keys "C-."
t.lua [[
  original = ned.buffer.get("beta.txt")
  original.name = "moved"
  selected.name = "beta.txt"
]]
t.keys "r"
t.settle()
t.ok(t.screen():find("Rename moved to", 1, true), t.screen())
t.type "chosen"
t.keys "RET"
t.eq(t.lua [[ return original.name ]], "chosen")
t.eq(t.lua [[ return selected.name ]], "beta.txt")

t.keys "C-x b"
t.type "chosen"
t.keys "C-. k"
t.settle()
t.ok(t.screen():find("Kill buffer chosen?", 1, true), t.screen())
t.lua [[ original.name = "revised" ]]
t.settle()
t.ok(t.screen():find("Kill buffer revised?", 1, true), t.screen())
t.keys "n"
