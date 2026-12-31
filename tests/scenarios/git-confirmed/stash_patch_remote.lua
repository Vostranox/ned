-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A patch changes after the overwrite check, on a host where ls shows only minutes.
-- ext: git, proc

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/ssh-host.lua")
if not g then return end

local function tool(name, body)
  return t.proc.script(t.file("bin/" .. name, "#!/bin/sh\nPATH=/usr/bin:/bin\n" .. body .. "\n"))
end
tool("find", "exit 1")
tool("stat", "exit 1")
tool("ls", 'unset TIME_STYLE; exec ls "$@"')

t.file("repo/README", "stashed\n")
g.git("stash", "push", "-q", "-m", "work")
local name = "0001-On-main-work.patch"
local path = t.file("repo/" .. name, "first\n")
t.open(g.host .. "/README")
g.wait(function() return t.buffer("README") == "second\n" end, "the remote file")

local function export()
  g.command("git.stash_format_patch")
  g.answer("Format patch from stash", "")
  g.wait(function() return t.screen():find(name .. " exists; replace it?", 1, true) end, "replace the patch")
  t.keys "y"
end

-- Setting the mode on the staged file comes after the upload.
local chmod = tool("chmod", [[
for file do :; done
case $file in ./.save.tmp.ned.*) printf 'later\n' > 0001-On-main-work.patch ;; esac
exec chmod "$@"
]])
export()
g.wait(function() return (t.buffer("Messages") or ""):find("changed on disk", 1, true) end, "conflict")
t.eq(t.proc.run("cat", path).stdout, "later\n")

assert(os.remove(chmod))
export()
g.wait(function() return t.proc.run("cat", path).stdout:find("+stashed", 1, true) end, "the approved patch")
