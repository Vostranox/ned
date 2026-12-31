-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
local config = t.file("user-config", "")
g.git("config", "--file", config, "core.excludesFile", g.dir .. "/../user-ignore")
t.lua(("ned.env.set('GIT_CONFIG_GLOBAL', %q)"):format(config))
g.git("config", "core.excludesFile", g.dir .. "/README.md")
t.file(g.dir .. "/foo.log", "old\n")
g.git("add", "foo.log")
g.git("commit", "-qm", "log")
t.file(g.dir .. "/foo.log", "changed\n")
t.file(g.dir .. "/other.log", "new\n")
t.file(g.dir .. "/.git/info/exclude", ".gitignore\n")
g.command("git.status_dwim")
g.point("linear", "Unstaged changes")
t.keys "M-4"
g.point("linear", "modified   foo.log")
t.keys "i t"
g.wait(function() return t.screen():find("File or pattern to ignore", 1, true) end, "Ignore")
t.keys "RET"
t.ok(t.git.wait(20000))
t.eq(g.git("show", ":.gitignore"), "/foo.log")
g.point("linear", "other.log")
t.keys "i g"
g.wait(function() return t.screen():find("File or pattern to ignore", 1, true) end, "Global ignore")
t.keys "RET"
t.ok(t.git.wait(20000))
t.eq(g.git("diff", "--", "README.md"), "")
local file = assert(io.open(g.dir .. "/../user-ignore", "rb"))
t.eq(file:read("a"), "/other.log\n")
file:close()
