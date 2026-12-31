-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- On macOS, privileged reads and writes through osascript quote file paths for AppleScript.
-- ext: api, proc

local t = ned.test
t.scheme "ned-adv360"
if t.windows then
  t.expect_root_helper_refused "osascript"
  return
end

local conf = t.file("sudo4/it's \"root\".conf", "port = 1\n")
local dir = conf:match("^(.*)/[^/]*$")
local log, cancel = dir .. "/osascript.log", dir .. "/cancel"
local osascript = t.file("bin/osascript", table.concat({
  "#!/bin/sh",
  ('log=%q; cancel=%q'):format(log, cancel),
  [=[[ "$1" = -e ] && [ $# -eq 2 ] || { echo "osascript: unexpected arguments" >&2; exit 1; }]=],
  [=[[ -e "$cancel" ] && { echo cancelled >> "$log"; echo "0:94: execution error: User canceled. (-128)" >&2; exit 1; }]=],
  [=[script=$2]=],
  [=[case $script in 'do shell script "'*'" with administrator privileges') ;;]=],
  [=[  *) echo "osascript: unexpected script" >&2; exit 1 ;; esac]=],
  [=[line=${script#do shell script \"}]=],
  [=[line=${line%\" with administrator privileges}]=],
  -- AppleScript decodes \n, \r and \t and drops the backslash in other escapes.
  [=[line=$(printf '%s' "$line" | awk '{ n = length($0); for (i = 1; i <= n; i++) { c = substr($0, i, 1); if (c == "\\" && i < n) { i++; c = substr($0, i, 1); if (c == "n") c = "\n"; else if (c == "r") c = "\r"; else if (c == "t") c = "\t" } printf "%s", c } }')]=],
  [=[eval "set -- $line"]=],
  [=[eval "from=\${$(($# - 1))} to=\${$#}"]=],
  [=[printf '%s|%s\n' "$from" "$to" >> "$log"]=],
  [=[case $from in */ned-root-*/staged) target=$to ;; *) target=$from ;; esac]=],
  [=[chmod u+rw -- "$target"]=],
  [=["$@"; s=$?]=],
  [=[chmod 000 -- "$target"]=],
  [=[exit $s]=],
}, "\n") .. "\n")
t.eq(t.proc.run("chmod", "+x", osascript).code, 0)
t.eq(t.proc.run("chmod", "000", conf).code, 0)
local bin = osascript:match("^(.*)/osascript$")
t.lua(([[ ned.env.set("PATH", %q .. ":/usr/bin:/bin") ]]):format(bin))
t.lua [[ ned.opt.files.root_helper = "osascript" ]]
t.api.start()

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what .. "\n" .. t.screen() .. (t.buffer "Messages" or ""))
end

local function as_root()
  t.proc.run("chmod", "600", conf)
  local out = t.proc.run("cat", conf).stdout
  t.proc.run("chmod", "000", conf)
  return out
end

local function runs()
  local out = t.proc.run("cat", log)
  local lines = {}
  for line in (out.code == 0 and out.stdout or ""):gmatch("[^\n]+") do
    lines[#lines + 1] = line
  end
  return lines
end

local function staged_gone(line)
  local staged = line:match("^(.-/ned%-root%-[^/]*/staged)|") or line:match("|(.-/ned%-root%-[^/]*/staged)$")
  t.ok(staged, "a staged file: " .. line)
  wait_for(function()
    return t.proc.run("test", "-e", staged).code ~= 0
  end, "the staged file's removal")
end

t.keys "M-x"
t.type "file.sudo_edit"
t.keys "RET"
t.ok((t.buffer("Minibuf-1") or ""):find("^Find file: "), t.screen())
t.keys "C-a C-a"
t.type(conf)
t.keys "RET"
local name = "it's \"root\".conf"
wait_for(function()
  return t.buffer(name) == "port = 1\n"
end, "the file read as root")
t.ok(not t.screen():find("password", 1, true), "ned asks for no password: the dialog does")
local read = runs()
t.eq(#read, 1, "one run for the read")
t.eq(read[1]:match("^(.-)|"), conf, "the read copies the file, its name quoted twice, into the staged one")
staged_gone(read[1])

t.lua [[ local b = ned.buffer.current(); b:insert(b:len(), "host = local\n") ]]
t.proc.run("touch", cancel)
t.keys "C-x C-s"
wait_for(function()
  return #runs() == 2
end, "the cancelled save")
t.eq(runs()[2], "cancelled")
t.ok(t.lua(("return ned.buffer.get(%q).modified"):format(name)), "the buffer stays modified")
t.eq(as_root(), "port = 1\n", "the dialog's Cancel leaves the file")
t.ok(not (t.buffer "Messages" or ""):find("(-128)", 1, true), "a Cancel is no error\n" .. (t.buffer "Messages" or ""))

t.proc.run("rm", cancel)
t.keys "C-x C-s"
wait_for(function()
  return t.lua(("return ned.buffer.get(%q).modified"):format(name)) == false
end, "the save as root")
t.eq(as_root(), "port = 1\nhost = local\n", "the file holds the saved text")
local write = runs()
t.eq(#write, 3, "one run for the save")
t.eq(write[3]:match("|(.*)$"), conf, "the save copies the staged file over the file")
staged_gone(write[3])
t.eq(t.stat(conf).mode, "0", "the file keeps its mode")
