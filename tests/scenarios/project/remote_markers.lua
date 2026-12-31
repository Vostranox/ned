-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- The remote walk runs on the host on each revisit, even after a positive answer.
local t = ned.test
t.scheme "ned-adv360"
if not t.ssh_runs("/ssh:testhost:/srv/notes.txt") then return end

local ssh = t.file("bin/ssh", [==[#!/bin/sh
while [ $# -gt 0 ]; do
  case $1 in
    -o|-J|-p|-l) shift 2 ;;
    -O) exit 0 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
shift
if [ -f "$HOME/offline" ]; then echo "host offline" >&2; exit 1; fi
exec /bin/sh -c "$1"
]==])
t.eq(t.proc.run("chmod", "+x", ssh).code, 0)
-- Only the host's login PATH includes this fd.
local fd = t.file("tools/fd", [==[#!/bin/sh
if [ -p "$HOME/hold" ]; then exec cat "$HOME/hold"; fi
case " $* " in
  *" --no-ignore "*) exec find . -type f -print0 ;;
  *) exec find . -type f ! -name ignored.txt -print0 ;;
esac
]==])
t.eq(t.proc.run("chmod", "+x", fd).code, 0)
t.file(".profile", 'export PATH="$HOME/tools:$PATH"\n')
t.lua(([[
  ned.env.set("PATH", %q .. ":/usr/bin:/bin")
  ned.opt.prompt.layout = "list"
  ned.opt.project.root_markers = { ".project" }
]]):format(ssh:match("^(.*)/ssh$")))

local path = t.file("host/sub/file.txt", "notes\n")
local sub = path:match("^(.*)/file%.txt$")
local host = "/ssh:testhost:"
local file = host .. "~/host/sub/file.txt"
local home = sub:match("^(.*)/host/sub$")
t.lua(([[ ned.env.set("HOME", %q)
  ned.opt.modeline.path = "project" ]]):format(home))

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then return end
    t.proc.run("sleep", "0.02")
  end
  error("waiting for " .. what .. "\n" .. t.screen() .. "\n" .. (t.buffer("Messages") or ""))
end

local function expect(root)
  wait_for(function()
    return t.lua "return ned.buffer.current().name == 'file.txt' and ned.project.root()" == host .. root
  end, root)
  t.eq(t.lua(("return ned.project.root(%q)"):format(host .. sub)), host .. root)
  t.eq(t.lua "return ned.opt.files.editorconfig", root == sub)
  local line = t.lua "return ned.modeline.format()"
  t.ok(line:find("sub/file.txt", 1, true), line)
  t.eq(line:find("server-project/sub/file.txt", 1, true) ~= nil, root ~= sub, line)
  t.ok(not line:find("~/", 1, true), line)
end

t.file("host/.project", "")
t.file("host/outer.txt", "outside\n")
t.file("host/sub/inner.txt", "inside\n")
t.file("host/sub/ignored.txt", "ignored\n")
t.file("host/.ned/project.toml", [=[
format = 1
name = "server-project"
[options]
"files.editorconfig" = false
]=])
local outer = sub:match("^(.*)/sub$")
local function pick(wide, sibling, name, text)
  t.keys(wide and "C-/ M-t" or "M-t")
  wait_for(function()
    return (t.buffer("completions") or ""):find("inner.txt", 1, true)
  end, "the host's project files")
  local rows = t.buffer("completions")
  t.eq(rows:find("outer.txt", 1, true) ~= nil, sibling, rows)
  t.eq(rows:find("ignored.txt", 1, true) ~= nil, wide, rows)
  t.type(name)
  t.keys "RET"
  wait_for(function() return t.lua "return ned.buffer.current().name" == name end, name)
  t.eq(t.buffer(name), text)
  t.ok(t.lua("return ned.buffer.current().path"):find(host, 1, true))
end

t.open(file)
wait_for(function() return t.screen():find("Trust .ned/project.toml of host?", 1, true) end, "project trust")
t.eq(t.lua "return ned.opt.files.editorconfig", true)
t.keys "M-y"
wait_for(function() return t.lua "return ned.project.info().name" == "server-project" end, "project settings")
expect(outer)
pick(false, true, "outer.txt", "outside\n")
t.lua [[ ned.window.current():set_buffer(ned.buffer.get("file.txt")) ]]
t.eq(t.proc.run("touch", sub .. "/.project").code, 0)
t.open(file)
expect(sub)
t.file("host/sub/.editorconfig", "root = true\n[*]\ntrim_trailing_whitespace = false\n")
t.keys "M-x editorconfig.apply RET"
wait_for(function() return not t.lua "return ned.opt.whitespace.trim_on_save" end, "the host's trim rule")
t.lua [[ ned.opt.files.editorconfig = false ]]
t.eq(t.lua "return ned.opt.whitespace.trim_on_save", true)
t.file("offline", "")
t.lua [[ ned.opt.files.editorconfig = true ]]
wait_for(function() return not t.lua "return ned.opt.whitespace.trim_on_save" end,
  "a failed refresh keeps the previous rule")
t.lua [[
  ned.spawn(function()
    local ok, result = pcall(ned.project.find_root)
    lookup_error = not ok and tostring(result) or ""
  end)
]]
wait_for(function() return t.lua "return lookup_error ~= nil" end, "the failed host lookup")
local failure = t.lua "return lookup_error"
t.ok(failure:find("host offline", 1, true), failure)
expect(sub)
t.eq(t.proc.run("rm", home .. "/offline").code, 0)
pick(false, false, "inner.txt", "inside\n")
pick(true, false, "ignored.txt", "ignored\n")
t.lua [[ ned.window.current():set_buffer(ned.buffer.get("file.txt")) ]]
expect(sub)
t.eq(t.proc.run("rm", sub .. "/.project").code, 0)
t.lua [[ ned.spawn(function() ned.buffer.current():revert() end) ]]
expect(outer)
t.eq(t.proc.run("mkfifo", home .. "/hold").code, 0)
t.keys "M-t"
wait_for(function() return t.screen():find("Listing files in", 1, true) end, "listing progress")
t.keys "C-g"
t.proc.wait_idle(5000)
t.settle()
t.eq(t.lua "return ned.picker.session() == nil", true)
t.eq(t.proc.run("rm", home .. "/hold").code, 0)
pick(false, true, "outer.txt", "outside\n")
