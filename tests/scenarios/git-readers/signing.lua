-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc
-- Signing accepts a custom key without GPG and skips GPG lookup for SSH and X.509.

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
local gpg = t.file("tools/gpg", [[#!/bin/sh
: > "$0.called"
printf '%s\n' 'sec:u:4096:1:FACE1234:1::::::scESC:'
]])
t.proc.script(gpg)
local bin = gpg:match("^(.*)/gpg$")
t.lua(("ned.opt.env.path_prepend = { %q }"):format(bin))
local function key(format)
  g.git("config", "gpg.format", format)
  if format == "openpgp" then
    local git = t.proc.run("sh", "-c", "command -v git").stdout:gsub("%s+$", "")
    t.lua(("ned.opt.git.program = %q; ned.env.set('PATH', %q)"):format(git, bin))
  end
  g.command("git.tag")
  t.keys "- u"
  t.ok(t.git.wait(20000))
  t.settle()
  t.eq(t.lua "return ned.picker.session().picker", "git-signing-keys")
  t.eq(t.lua "return ned.picker.session().current", nil, format .. " has no OpenPGP choices")
  t.type "custom-key"
  t.keys "RET"
  t.settle()
  t.ok(t.lua [[return table.concat(ned.menu.args()):find("--local-user=custom-key", 1, true) ~= nil]])
  t.keys "C-g"
  t.settle()
end
key("ssh")
key("x509")
t.ok(not io.open(gpg .. ".called"), "no GPG invocation")
assert(os.remove(gpg))
key("openpgp")
