-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

-- Commit the last staged change, then edit and cancel a new message.
local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("staging")
t.scheme "emacs"
t.resize(150, 36)
local name = "COMMIT_EDITMSG"

local function press(keys)
  t.keys(keys)
  t.ok(t.git.wait(20000), t.screen())
end

local function message(key)
  t.keys(key)
  g.wait(function() return t.lua("return ned.buffer.current().name") == name end, "the message opens")
end

press "C-x g"
press "l l"
press "M-w"
press "q"
press "d s"
t.ok(t.screen():find("+1 −1", 1, true), t.screen())
press "D"
for _, key in ipairs { "r", "f" } do
  press(key)
  t.ok((t.echo() or ""):find("not available here", 1, true), t.screen())
end
press "C-g"
press "c"
t.ok(t.buffer("menu"):find("Skip pre-commit and commit-msg hooks", 1, true))
message "c"
local empty = t.buffer(name)
t.keys "M-n"
t.eq(t.buffer(name), empty)
t.keys "C-c C-s"
g.wait(function() return t.buffer(name):find("Signed-off-by:", 1, true) end, "the sign-off")
t.type "Subject"
press "C-c C-c"
t.eq(g.git("log", "-1", "--format=%s"), "Subject")
t.ok(g.git("log", "-1", "--format=%(trailers:key=Signed-off-by)"):find("Signed-off-by:", 1, true))
press "g"
t.eq(g.git("diff", "--cached"), "")
t.ok(t.buffer("diff: staging"):match("^Staged changes%s*$"))
t.ok(not t.screen():find("+1 −1", 1, true), t.screen())

press "c"
t.record_screens()
message "a"
for _, frame in ipairs(t.screens()) do
  if frame:find(name, 1, true) and not frame:find("Opening", 1, true) then
    t.ok(("\n" .. frame):match("\n *1 +Subject"), frame)
  end
end
press "C-c C-k"
press "$"
local log = t.buffer("process: staging")
t.ok(log:find("Canceled by user", 1, true) and not log:find("ned_commit", 1, true), log)
press "q"

press "c - e"
message "c"
local who = assert(g.git("var", "GIT_COMMITTER_IDENT"):match("(.-) %d+ [%+%-]%d+$"))
t.type("Reference to Signed-off-by: " .. who .. " in prose")
t.lua [[
  local v = ned.view.current()
  local at = v:selections()[1].head
  v.buffer:insert(at, "\n\nChange-Id: I123456\nFixes: #123")
  v:set_selections({ at })
]]
t.keys "C-c C-w"
g.wait(function() return t.buffer(name):find("[1: ", 1, true) end, "the revision")
t.type "describes this change."
t.keys "C-c C-s"
g.wait(function() return t.buffer(name):find("\nSigned-off-by: " .. who, 1, true) end, "the actual trailer")
press "C-c C-c"
local body = g.git("log", "-1", "--format=%B")
local target = "1: " .. g.git("rev-parse", "HEAD~2")
t.ok(body:find("describes this change.\n\n" .. target, 1, true), body)
t.eq(g.git("log", "-1", "--format=%(trailers:key=Change-Id,valueonly)"), "I123456")
t.eq(g.git("log", "-1", "--format=%(trailers:key=Fixes,valueonly)"), "#123")
t.eq(g.git("log", "-1", "--format=%(trailers:key=Signed-off-by,valueonly)"), who)
