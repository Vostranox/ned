-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Every line of the ordinary init.lua does what its comment says.

local t = ned.test
local file = assert(io.open(t.root() .. "/examples/settings/init.lua"))
local text = file:read("a")
file:close()
local ok, err = t.config(text)
t.ok(ok, err)
t.settle()
t.eq(t.lua [[ return ned.opt.server.persistent ]], true)

t.open(t.file("a.lua", "local a\n"))
t.eq(t.lua [[ return ned.buffer.current().opt.editing.tab_width ]], 2, "one language's value")

t.open(t.file("b.cpp", ""))
t.keys "s c TAB"
t.settle()
t.ok(t.lua [[ return ned.buffer.current():text() ]]:find("static_cast<>()", 1, true), "the snippet")

t.open(t.file("c.py", "x = 1   \n"))
t.keys "# C-x C-s"
t.settle()
t.expect_text("c.py", "#x = 1\n")
t.expect_echo_match "c.py is saved"

t.open(t.file("date.txt", ""))
local today = os.date("%Y-%m-%d")
t.keys "C-c i"
t.settle()
local inserted = t.buffer("date.txt")
t.ok(inserted == today or inserted == os.date("%Y-%m-%d"), "the key inserts today's date")

t.ok(t.lua [[ return ned.command.describe("user.show_in_explorer") ~= nil ]])
t.eq(t.lua [[ return #ned.command.list { prefix = "user.show_in_explorer" } ]], t.windows and 1 or 0)
if not t.windows then
  t.keys "M-x user.show_in_explorer RET"
  t.settle()
  t.expect_echo "user.show_in_explorer works on Windows only"
end
