-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- The opening delimiter is outside the hunk. Only the stored file on the host
-- tells ned that the removed line was part of a comment.
local t = ned.test
if not t.ssh_runs("/ssh:testhost:/repo") then return end
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
local file = g.dir .. "/src/lib.rs"
local comment = "/*\nfn a() {}\nfn b() {}\nfn c() {}\nfn old() {}\nfn e() {}\nfn f() {}\nfn g() {}\n*/\n"
t.file(file, comment)
g.git("add", "src/lib.rs")
t.file(file, (comment:gsub("old", "new")))
local ssh = t.file("bin/ssh", [[#!/bin/sh
while [ "$#" -gt 0 ]; do
  case $1 in
    -O) exit 0 ;;
    --) shift 2; exec /bin/sh -c "$1" ;;
    *) shift ;;
  esac
done
exit 1
]])
t.proc.script(ssh)
t.lua(("ned.env.set('PATH', %q .. ':/usr/bin:/bin')"):format(ssh:match("^(.*)/ssh$")))
t.open("/ssh:testhost:" .. file)
g.wait(function() return (t.buffer("lib.rs") or ""):find("fn new", 1, true) end, "remote file")
t.keys "M-x git.status_dwim RET"
g.wait(function() return t.lua("return ned.buffer.current().mode") == "git-status" end, "remote status")
t.ok(t.git.wait(20000))
t.file(g.dir .. "/from-host.txt", "from another shell\n")
g.command "git.status_dwim"
g.wait(function() return (t.buffer("demo") or ""):find("from-host.txt", 1, true) end, "visible status reads the host again")
t.keys "d"
t.ok(t.git.wait(20000))
t.keys "- w"
t.keys "u"
g.point("diff: demo", "-fn old() {}")
t.ok(not t.buffer("diff: demo"):find("/*", 1, true))
g.wait(function()
  return t.lua [[
    local b = ned.buffer.current()
    local at = b:text(0, b:len()):find("-fn old", 1, true)
    for _, d in ipairs(ned.decor.namespace("git-diff-look"):get(b, { within = { at, at + 1 } })) do
      if d.face and d.face:find("comment", 1, true) then return true end
    end
    return false
  ]]
end, "old side drawn as a comment")
t.keys "RET"
g.wait(function()
  return t.lua [[
    local b = ned.buffer.current()
    return b.name == "src/lib.rs @ index" and b:text(0, b:len())
  ]] == comment
end, "visit the index version on the host")
