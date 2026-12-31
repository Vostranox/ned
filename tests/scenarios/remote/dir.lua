-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Remote directory operations, searches and file completion use the host's filesystem and tools.
-- ext: proc

local t = ned.test
t.area_keys()
if not t.ssh_runs("/ssh:testhost:/srv/notes.txt") then
  return
end

local first = t.file("host/srv/alpha.txt", "alpha\n")
local dir = first:match("^(.*)/alpha%.txt$")
t.file("host/srv/beta.txt", "beta\n")
t.file("host/srv/tree/sub/data", "abc")
t.eq(t.proc.run("ln", "-s", "..", dir .. "/tree/sub/back").code, 0)
local state = t.file("ssh/state/.keep", ""):match("^(.*)/%.keep$")
t.eq(t.proc.run("mkfifo", state .. "/rg-start", state .. "/rg-next", state .. "/fd-next").code, 0)
local function next_batch(gate)
  t.eq(t.proc.run("sh", "-c", 'echo next > "$1"', "sh", state .. "/" .. gate).code, 0)
end
local data = t.file("hostdata/.keep", ""):match("^(.*)/%.keep$")
local log = state .. "/../runs.log"
local checker = t.file("hosttools/host-only-check", [[#!/bin/sh
test -f "$1" || exit 2
printf '%s:1:1: error: host only\n' "$1"
]])
local rg = t.file("hosttools/rg", [[#!/bin/sh
for arg do last=$arg; done
if test "$last" = .; then
  test -f other.rs || exit 2
  cat <<'JSON'
{"type":"match","data":{"path":{"text":"./main.rs"},"line_number":1,"lines":{"text":"fn target() {}\n"}}}
{"type":"match","data":{"path":{"text":"./other.rs"},"line_number":1,"lines":{"text":"fn target_extra() {}\n"}}}
{"type":"match","data":{"path":{"text":"./other.rs"},"line_number":2,"lines":{"text":"fn caller() { target(); }\n"}}}
JSON
  exit 0
fi
test "$last" = tree && test -f tree/sub/data || exit 2
: > "$FAKE_SSH_STATE/rg-running"
read -r next < "$FAKE_SSH_STATE/rg-start" || exit 2
printf 'tree/sub/data\0001:abc\n'
read -r next < "$FAKE_SSH_STATE/rg-next" || exit 2
printf 'tree/alpha.txt\0001:abc earlier\n'
echo 'unreadable.txt: Permission denied' >&2
exit 2
]])
local fd = t.file("hosttools/fd", [[#!/bin/sh
printf './alpha.txt\000./tree/sub/data\000'
read -r next < "$FAKE_SSH_STATE/fd-next" || exit 2
printf './gamma.txt\000'
echo 'fd: unreadable directory' >&2
exit 2
]])
local bsdtar = t.file("hosttools/bsdtar", [[#!/bin/sh
case $1 in
  -tvf) printf -- '-rw-r--r--  0 me me 3 Nov 18 10:00 report\n' ;;
  -xf) test "$3" = -C && printf new > "$4/report" ;;
  *) exit 2 ;;
esac
]])
local tar = t.file("hosttools/tar", [[#!/bin/sh
test "$1" = -xkf && test -f "$2" && printf extracted > unpacked.txt
]])
t.eq(t.proc.run("chmod", "+x", rg, fd, checker, bsdtar, tar).code, 0)
local tools = checker:match("^(.*)/host%-only%-check$")
local profile = t.file("hosthome/.profile", 'PATH="' .. tools .. ':$PATH"; export PATH\n')
local hosthome = profile:match("^(.*)/%.profile$")
local ssh = t.file("bin/ssh", [==[#!/bin/sh
ctl=
while [ $# -gt 0 ]; do
  case $1 in
    -o|-J|-p|-l) shift 2 ;;
    -O) ctl=$2; shift 2 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
host=$1; shift
master=${FAKE_SSH_STATE:?}/${host:?}
if [ -n "$ctl" ]; then echo "$ctl $host" >> "$FAKE_SSH_LOG"; rm -f -- "$master"; exit 0; fi
if [ -e "$master" ]; then echo "mux $host" >> "$FAKE_SSH_LOG"; else echo "open $host" >> "$FAKE_SSH_LOG"; : > "$master"; fi
HOME=$FAKE_SSH_HOME; export HOME
exec /bin/sh -c "$1"
]==])
t.eq(t.proc.run("chmod", "+x", ssh).code, 0)
local bin = ssh:match("^(.*)/ssh$")
t.lua(([[
  ned.env.set("PATH", %q .. ":/usr/bin:/bin")
  ned.env.set("FAKE_SSH_LOG", %q)
  ned.env.set("FAKE_SSH_STATE", %q)
  ned.env.set("XDG_DATA_HOME", %q)
  ned.env.set("FAKE_SSH_HOME", %q)
]]):format(bin, log, state, data, hosthome))

local host = "/ssh:testhost:" .. dir

local function shown()
  return t.lua [[ local b = ned.view.current().buffer return b:text(0, b:len()) ]]
end

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what .. "\n" .. shown() .. "\n" .. t.screen())
end

local function exists(name)
  return t.proc.run("test", "-e", dir .. "/" .. name).code == 0
end

local function goto_name(name)
  local s = shown()
  local at = s:find(" " .. name .. "\n", 1, true) or s:find(" " .. name .. "$")
  assert(at, "no line of " .. name .. "\n" .. s)
  t.lua(("ned.view.current():set_selections({ %d })"):format(at))
end

local function listed(name)
  local s = shown()
  return s:find(" " .. name .. "\n", 1, true) ~= nil or s:find(" " .. name .. "$") ~= nil
end

t.keys "C-x C-f"
t.type(host .. "/al")
wait_for(function()
  return t.screen():find("alpha.txt", 1, true) ~= nil
end, "the host's names as candidates")
t.keys "C-g"

local function file_row()
  return shown():match("[^\n]*alpha%.txt\n")
end

t.lua(([[ ned.dir.open(%q) ]]):format(dir))
wait_for(function() return listed "alpha.txt" and listed "beta.txt" end, "the local directory")
local local_row = assert(file_row())
t.lua(([[ ned.dir.open(%q) ]]):format(host))
wait_for(function()
  return shown():find(host, 1, true) and listed "beta.txt"
end, "the host's listing")
t.eq(file_row(), local_row, "the same file has the same row locally and over SSH")

-- The three bytes of data and the two bytes of the link to its ancestor.
goto_name "tree"
t.lua [[ ned.spawn(function() ned.command.run("dir.size") end) ]]
wait_for(function()
  return (t.echo() or ""):find("tree: 5 bytes (5 B), 2 files, 2 directories", 1, true)
end, "the size of the host's tree")

t.keys "+"
t.type "made"
t.keys "RET"
wait_for(function()
  return exists "made" and listed "made"
end, "the new directory")

goto_name "beta.txt"
t.keys "R"
t.type "gamma.txt"
t.keys "RET"
wait_for(function()
  return exists "gamma.txt" and not exists "beta.txt" and listed "gamma.txt"
end, "the rename")

goto_name "alpha.txt"
t.keys "C-,"
wait_for(function()
  return t.proc.run("cat", dir .. "/alpha_copy.txt").stdout == "alpha\n" and listed "alpha_copy.txt"
end, "the duplicate with its text")

t.lua [[ ned.opt.dir.delete_by_moving_to_trash = true ]]
goto_name "alpha_copy.txt"
t.keys "d"
t.keys "x"
wait_for(function()
  return t.screen():find("Trash alpha_copy.txt?", 1, true)
end, "the question")
t.keys "y"
wait_for(function()
  return not exists "alpha_copy.txt" and not listed "alpha_copy.txt"
end, "the deletion")
t.eq(t.proc.run("cat", data .. "/Trash/files/alpha_copy.txt").stdout, "alpha\n", "in the host's trash")
local info = t.proc.run("cat", data .. "/Trash/info/alpha_copy.txt.trashinfo").stdout
t.ok(info:find("^%[Trash Info%]\nPath=/") and info:find("/alpha_copy.txt\n", 1, true), info)

-- Only the host's tar understands this fixture.
t.file("host/srv/host.tar.gz", "host archive")
t.keys "g"
wait_for(function() return listed "host.tar.gz" end, "the archive")
goto_name "host.tar.gz"
t.keys "Z"
wait_for(function() return listed "unpacked.txt" end, "the host's extracted file")
goto_name "unpacked.txt"
t.lua [[ ned.spawn(function() ned.command.run("act.delete_file") end) ]]
wait_for(function() return t.screen():gsub("%s", ""):find("Trash%S*unpacked%.txt%?") end, "trash question")
t.keys "y"
wait_for(function()
  return t.proc.run("cat", data .. "/Trash/files/unpacked.txt").stdout == "extracted"
end, "the file action used the host's trash")
t.lua [[ ned.opt.dir.delete_by_moving_to_trash = false ]]

t.proc.run("touch", dir .. "/later.txt")
t.keys "g"
wait_for(function()
  return listed "later.txt"
end, "the new listing")

t.file("host/srv/tree/alpha.txt", "abc earlier\n")
goto_name "tree"
t.keys "m A"
t.type "abc"
t.keys "RET"
wait_for(function() return t.proc.run("test", "-f", state .. "/rg-running").code == 0 end, "rg startup")
local waiting = t.buffer("results: abc") or ""
next_batch("rg-start")
wait_for(function() return shown():find("tree/sub/data:1:abc", 1, true) end, "the host's match")
t.ok(shown():find("so far", 1, true), shown())
next_batch("rg-next")
wait_for(function() return shown():find("2 matches", 1, true) and not shown():find("so far", 1, true) end,
  "both matches survive the failed host search")
t.expect_messages("unreadable.txt")
t.ok(waiting:find("Searching", 1, true) and not waiting:find("0 matches", 1, true), waiting)
t.ok(shown():find("tree/alpha.txt:1:abc earlier", 1, true) < shown():find("tree/sub/data:1:abc", 1, true), shown())
t.keys "RET"
wait_for(function()
  return t.lua [[
    for _, v in ipairs(ned.view.list()) do
      if v.buffer.path and v.buffer.path:find("/ssh:testhost:", 1, true) and v.buffer.path:match("/tree/sub/data$") then return true end
    end
  ]]
end, "the match opens on the same host")

t.lua(([[ned.dir.open(%q)]]):format(host))
wait_for(function() return listed "tree" end, "the search directory")
local source = t.lua [[ return ned.window.current().buffer.name ]]
t.eq(t.proc.run("rm", state .. "/rg-running").code, 0)
t.keys "U"
goto_name "tree"
t.keys "A"
t.type "ab"
t.keys "RET"
wait_for(function() return t.proc.run("test", "-f", state .. "/rg-running").code == 0 end, "second rg startup")
next_batch("rg-start")
wait_for(function()
  return (t.buffer("results: ab") or ""):find("tree/sub/data:1:abc", 1, true)
end, "partial matches")
t.advance(1000)
t.lua(([[for _, w in ipairs(ned.window.list()) do
  if w.buffer.name == %q then w:select() return end
end
error("missing source window")]]):format(source))
t.keys "C-g"
wait_for(function()
  return (t.buffer("results: ab") or ""):find("Stopped", 1, true)
end, "stopped partial matches")
t.ok(t.buffer("results: ab"):find("tree/sub/data:1:abc", 1, true))

t.lua(([[ned.dir.open(%q)]]):format(host))
wait_for(function() return listed "alpha.txt" end, "the source directory")
t.keys "U . RET"
t.file("host/srv/gamma.txt", "")
t.type "-e txt"
t.keys "RET"
wait_for(function() return listed "alpha.txt" and shown():find("so far", 1, true) end, "first filename")
t.ok(not listed("tree/sub/data"), shown())
next_batch("fd-next")
wait_for(function() return listed "gamma.txt" and not shown():find("so far", 1, true) end, "last filename")
t.ok(listed "alpha.txt", shown())
t.expect_messages("fd: unreadable directory")

t.keys "g RET RET"
wait_for(function() return listed "alpha.txt" and shown():find("so far", 1, true) end, "the running search")
t.keys "C-g"
wait_for(function() return shown():find("Search stopped", 1, true) end, "the stopped search")
t.ok(listed "alpha.txt", shown())

-- The destination belongs under the host's home even though bsdtar runs beside the archive.
t.file("host/srv/out/report", "unrelated")
t.file("host/srv/reports.7z", "7z")
t.open(host .. "/reports.7z")
wait_for(function() return listed "report" end, "the remote archive")
goto_name "report"
t.keys "M-x archive.extract RET C-a C-k"
t.type "/ssh:testhost:out"
t.keys "M-RET"
wait_for(function() return t.proc.run("test", "-f", hosthome .. "/out/report").code == 0 end, "extraction under home")
t.eq(t.proc.run("cat", hosthome .. "/out/report").stdout, "new")
t.eq(t.proc.run("cat", dir .. "/out/report").stdout, "unrelated")

-- The fallback checker is installed only in the host's login environment.
t.file("host/srv/check.c", "int first;\n")
t.lua [[
  ned.opt.lsp.diagnostics = true
  ned.lsp.diagnostics.checker {
    name = "host-only", languages = {"c"}, command = {"host-only-check", "{file}"}, input = "file"
  }
]]
local function open_file(path)
  t.open(path)
  wait_for(function()
    return t.lua("local b = ned.buffer.current() return not b.read_only and b.path") == path
  end, path)
end
open_file(host .. "/check.c")
t.lua [[ ned.spawn(function() ned.command.run("lsp.diagnostics_check") end) ]]
wait_for(function()
  return t.lua [[ for _, d in ipairs(ned.lsp.diagnostics.get(ned.buffer.current())) do
    if d.message == "host only" then return true end
  end ]]
end, "the host-only diagnostic")

local opened = select(2, t.proc.run("cat", log).stdout:gsub("open testhost\n", ""))
t.eq(opened, 1, "one connection for all of it")

t.keys "M-x"
t.type "help.describe_mode"
t.keys "RET"
wait_for(function()
  return (t.buffer("Help") or ""):find("/ssh:testhost: file attributes: ", 1, true)
end, "the directory's connection and attribute source in Help")

t.file("host/srv/lookup/.project", "")
t.file("host/srv/lookup/main.rs", "fn target() {}\n")
t.file("host/srv/lookup/other.rs", "fn target_extra() {}\nfn caller() { target(); }\n")
open_file(host .. "/lookup/main.rs")
t.lua [[
  ned.opt.prompt.layout = "list"
  ned.opt.symbol.show = "picker"
  ned.buffer.current():insert(0, "// moved\n")
  ned.view.current():set_selections({ 12 })
]]
t.keys "M-x symbol.references RET"
wait_for(function() return (t.buffer("completions") or ""):find("fn caller", 1, true) end, "the host's call")
local refs = t.buffer("completions")
t.ok(refs:find("2: fn target()", 1, true) and not refs:find("1: fn target()", 1, true), refs)
t.ok(not refs:find("target_extra", 1, true), refs)
t.type "caller"
t.keys "RET"
wait_for(function() return t.lua("return ned.buffer.current().path") == host .. "/lookup/other.rs" end,
  "the reference opens on the same host")
