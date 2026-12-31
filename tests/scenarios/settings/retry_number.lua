-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "emacs"
t.resize(118, 42)
t.open(t.file("memo.txt", "untouched\n"))
t.keys "M-x settings.menu RET v z 105 RET"
t.settle()
t.ok(t.lua [[ return ned.buffer.current():text():find("105$") ~= nil ]], t.screen())
t.keys "C-a C-k 14 RET"
t.settle()
t.eq(t.lua "return ned.opt.font.size", 14)
t.expect_text("memo.txt", "untouched\n")

t.keys "M-x settings.change RET perf.trace_ms RET"
t.type "-1"
t.keys "RET"
t.eq(t.lua "return ned.opt.perf.trace_ms", 0)
t.expect_echo_match "^perf%.trace_ms = 0"
t.lua [[ ned.opt.perf.warn_ms = -1 ]]
t.eq(t.lua "return ned.opt.perf.warn_ms", 0)

t.keys "M-x settings.change RET prompt.max_rows RET 0 RET"
t.eq(t.lua "return ned.opt.prompt.max_rows", 1)
t.expect_echo_match "^prompt%.max_rows = 1"
t.eq(t.lua "return ned.buffer.current().name", "memo.txt")
