-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: clip
-- Read-only visits require an existing file. A refused rectangle kill still copies the selection.

local t = ned.test
t.scheme "emacs"
local source = t.file("source.txt", "old")
t.open(source)

-- A file can disappear between completion and the visit.
local parent = source:gsub("source%.txt$", "missing-parent")
local absent = parent .. "/absent.txt"
for keys, command in pairs {
  ["C-x C-r"] = "file.find_read_only",
  ["C-x 4 r"] = "file.find_read_only_other_window",
} do
  t.keys(keys)
  t.type("missing-parent/absent.txt")
  t.keys "RET"
  t.settle()
  t.eq(t.lua [[ return ned.view.current().role ]], "prompt", keys)
  t.keys "C-g"
  t.lua(([[
    ned.spawn(function()
      visit_ok = pcall(ned.command.run, %q, { %q })
      parent_exists = ned.fs.stat(%q) ~= nil
    end)
  ]]):format(command, absent, parent))
  t.settle()
  t.eq(t.lua [[ return visit_ok ]], false, command)
  t.eq(t.lua [[ return parent_exists ]], false, command)
  t.eq(t.lua [[ return #ned.window.list() ]], 1, command)
  t.eq(t.lua [[ return ned.buffer.current().name ]], "source.txt", command)
  t.eq(t.buffer "absent.txt", nil, command)
end

for i, guard in ipairs {
  "ned.buffer.current().read_only = true",
  "ned.buffer.current():set_span(5, 6, { read_only = true })",
} do
  t.open(source)
  t.keys "M-< C-SPC M-> M-w"
  t.eq(t.ext("clip", "state").ring[1], "old")
  local name = "protected" .. i .. ".txt"
  t.open(t.file(name, "abc\ndef"))
  t.lua(guard)
  t.keys "C-f C-SPC C-n C-f C-x r k"
  t.settle()
  t.expect_text(name, "abc\ndef")
  t.ok(t.screen():find("read%-only"), t.screen())
  t.eq(t.ext("clip", "state").ring[1], "b\ne")
  t.ok(t.ext("clip", "state").active, "the refused kill keeps the region active")
  local target = "target" .. i .. ".txt"
  t.open(t.file(target, ""))
  t.keys "C-x r y"
  t.expect_text(target, "b\ne")
end
