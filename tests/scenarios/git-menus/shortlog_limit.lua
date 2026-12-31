-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
local commit = "commit refs/heads/main\ncommitter Author <author@example.org> 1700000000 +0000\ndata 4\nwork\n"
t.file("commits", commit .. "from refs/heads/main^0\n\n" .. (commit .. "\n"):rep(1024))
local imported = t.proc.run("sh", "-c", 'git -C "$1" fast-import --quiet < commits', "sh", h.dir)
t.eq(imported.code, 0, imported.stderr)
h.status()
local function report(keys, rev, expected)
  h.press(keys)
  h.answer(rev)
  t.eq(t.buffer("*git-shortlog*"):gsub("\n$", ""), expected)
  h.press "M-x window.quit RET"
  t.eq(t.lua("return ned.buffer.current().name"), "demo")
end
local all = h.git("shortlog", "--numbered", "--summary", "v1.0..", "--")
local page = h.git("shortlog", "--numbered", "--summary", "--max-count=1024", "v1.0..", "--")
t.ok(all ~= page, all)
report("l s s", "v1.0", all)
report("l s r", "v1.0..", all)
report("l -F w o r k RET s r", "v1.0..", h.git("shortlog", "--numbered", "--summary", "--grep=work", "v1.0..", "--"))
report("l -n -n 1 0 2 4 RET s r", "v1.0..", page)
h.press "l C-x C-s C-q"
report("l s s", "v1.0", page)
report("l C-x C-k s r", "v1.0..", all)
