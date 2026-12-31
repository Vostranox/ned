-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The examples of a major and a minor mode do what their comments say, in both schemes.

local t = ned.test
local function example(name)
  local file = assert(io.open(t.root() .. "/examples/modes/" .. name .. ".lua"))
  local text = file:read("a")
  file:close()
  return text
end

local function minors()
  return t.lua [[ return table.concat(ned.mode.minors(), " ") ]]
end

local function numbers()
  return t.lua [[ return ned.buffer.current().opt.ui.line_numbers ]]
end

for _, scheme in ipairs { "emacs", "ned-adv360" } do
  t.lua(([[
    ned.spawn(function()
      ned.fs.write(ned.dirs.config .. "/init.lua", %q, { create_parents = true })
    end)
  ]]):format(("ned.opt.keys.scheme = %q\n"):format(scheme) .. example "major" .. example "minor"))
  t.settle()
  t.keys "M-x settings.reload RET"
  t.settle()
  t.expect_echo "[ned] Configuration reloaded"

  local todo = scheme .. ".todo"
  t.open(t.file(todo, "[ ] water the plants\n[x] call the bank\nnot a task\n"))
  t.eq(t.lua [[ return ned.mode.current() ]], "todo")
  t.keys "C-c C-c"
  t.keys "<down> C-c C-c"
  t.settle()
  t.expect_text(todo, "[x] water the plants\n[ ] call the bank\nnot a task\n")
  t.keys "<down> C-c C-c"
  t.expect_echo_match "No %[ %] at the start of this line"

  local usual = numbers()
  t.ok(usual ~= "off", "the numbers show before the mode is on")
  t.keys "M-x writing.toggle RET"
  t.settle()
  t.ok(minors():find("writing", 1, true), minors())
  t.eq(numbers(), "off")
  t.keys "C-c C-w"
  t.expect_echo "12 words"
  t.keys "M-x writing.toggle RET"
  t.settle()
  t.ok(not minors():find("writing", 1, true), minors())
  t.eq(numbers(), usual, "switching it off brings the numbers back")

  t.open(t.file(scheme .. ".md", "# Title\n"))
  t.settle()
  t.ok(minors():find("writing", 1, true), "on by itself in Markdown")
end
