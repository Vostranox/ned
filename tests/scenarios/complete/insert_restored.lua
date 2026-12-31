-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The originating window can finish restoring its file while the picker is open.
local t = ned.test
t.scheme "ned-adv360"
local path = t.file("offline/draft.txt", "keep\n")
local dir = path:match("^(.*)/draft%.txt$")
t.open(path)
t.keys "M-x session.save RET"
t.expect_echo "Session saved"
t.lua [[ ned.spawn(function() ned.buffer.get("draft.txt"):kill() end) ]]
t.settle()
assert(os.rename(dir, dir .. "-away"))
t.keys "M-x session.restore RET"
t.settle()
t.ok((t.buffer("draft.txt") or ""):find("Could not restore", 1, true), t.screen())
t.keys "M-x"
t.type "clipboard.paste"
t.settle()
t.eq(t.lua [[ return ned.picker.session().current ]], "clipboard.paste")
assert(os.rename(dir .. "-away", dir))
t.lua(([[ ned.spawn(function() ned.buffer.visit(%q) end) ]]):format(path))
t.settle()
t.expect_text("draft.txt", "keep\n")
t.keys "C-. i"
t.settle()
t.expect_text("draft.txt", "clipboard.pastekeep\n")
