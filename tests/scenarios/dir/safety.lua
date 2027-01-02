-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Dired protects existing files, hidden marks and distinct names that display alike.

local t = ned.test
t.area_keys()

local function on_screen(s)
  return t.screen():gsub("\n", ""):find(s, 1, true) ~= nil
end

local function text()
  return t.lua [[ local b = ned.view.current().buffer return b:text(0, b:len()) ]]
end

local function goto_name(name)
  local s = text()
  local from = 1
  while true do
    local at = s:find(" " .. name .. "\n", from, true)
    assert(at, "no line of " .. name .. " in " .. s)
    if s:sub(at - 1, at - 1):match("%d") then
      t.lua(("ned.view.current():set_selections({ %d })"):format(at))
      return
    end
    from = at + 1
  end
end

local function read(path)
  local r = t.proc.run("cat", path)
  return r.code == 0 and r.stdout or nil
end

local function marked()
  return table.concat(t.lua "return ned.dir.marked()", " ")
end

local dir = t.file("safe/keep/data.txt", "precious\n"):match("^(.*)/keep/data%.txt$")
t.file("safe/x", "x\n")
t.file("safe/dest/x/important.txt", "important\n")
t.file("safe/a", "a\n")
t.file("safe/dest/a", "old a\n")

t.lua(([[ ned.dir.open(%q) ]]):format(dir))
t.settle()

goto_name "keep"
t.keys "R"
t.keys "RET"
t.settle()
t.ok(not on_screen("Overwrite"), "nothing is asked: " .. t.screen())
t.eq(read(dir .. "/keep/data.txt"), "precious\n", "keep and its file stay")
t.expect_echo("Moved 0 files, 1 skipped")
t.lua [[ ned.spawn(function() ned.command.run("dir.ops_log") end) ]]
t.settle()
t.ok(t.buffer("Directory operations"):find("Cannot move to same file: " .. dir .. "/keep", 1, true),
  "the log says why: " .. t.buffer("Directory operations"))
t.lua(([[ ned.dir.open(%q) ]]):format(dir))
t.settle()

goto_name "x"
t.keys "R"
t.keys(string.rep("DEL ", #(dir .. "/")))
t.type(dir .. "/dest/")
t.keys "RET"
t.ok(on_screen("Overwrite 'x'?"), "asked: " .. t.screen())
t.keys "y"
t.settle()
t.eq(read(dir .. "/dest/x/important.txt"), "important\n", "the directory in the way keeps its file")
t.eq(read(dir .. "/x"), "x\n", "and x stays where it was")
t.expect_echo_match("^Move: 1 of 1 failed")
t.ok(t.buffer("Directory operations"):find("\n      " .. dir .. "/x: ", 1, true),
  "the log names the failed file and its error: " .. t.buffer("Directory operations"))

goto_name "x"
t.keys "R"
t.keys(string.rep("DEL ", #(dir .. "/")))
t.type(dir .. "/newdir/")
t.keys "RET"
t.settle()
t.expect_echo("Move: Target directory does not exist: " .. dir .. "/newdir/")
t.eq(read(dir .. "/x"), "x\n", "x stays")
t.eq(t.proc.run("test", "-e", dir .. "/newdir").code, 1, "and no file is named newdir")

goto_name "a"
t.keys "m"
t.keys "R"
t.keys(string.rep("DEL ", #(dir .. "/")))
t.type(dir .. "/dest/")
t.keys "RET"
t.ok(on_screen("Overwrite 'a'?"), "asked about a")
t.keys "n"
t.settle()
t.eq(read(dir .. "/a"), "a\n", "a was not moved")
t.eq(marked(), dir .. "/a", "and is still marked")
t.keys "U"

goto_name "x"
t.keys "m"
t.lua(([[ ned.dir.open(%q) ]]):format(dir .. "/dest"))
t.settle()
t.keys "y s"
t.ok(on_screen("Overwrite 'x'?"), "the yank asks: " .. t.screen())
t.keys "y"
t.settle()
t.eq(read(dir .. "/dest/x/important.txt"), "important\n", "the directory in the way keeps its file")
t.expect_echo_match("^Symlink: 1 of 1 failed")

local windows = t.lua "return ned.os" == "windows"
local function powershell(script)
  return t.proc.run("powershell.exe", "-NoProfile", "-NonInteractive", "-Command", script)
end
local native_dir = windows and dir:gsub("/", "\\") or dir
local made
if windows then
  made = powershell(("foreach ($c in 0xD800, 0xD801) { [IO.File]::WriteAllText('%s\\caf' + [char]$c, '') }")
    :format(native_dir))
else
  made = t.proc.run("sh", "-c", "cd '" .. dir .. "' && touch \"$(printf 'caf\\351')\" \"$(printf 'caf\\350')\"")
end
if made.code ~= 0 and made.stderr:find("Illegal byte sequence", 1, true) then
  print("dir/safety: the file system refuses names that are no UTF-8: " .. made.stderr)
else
  t.eq(made.code, 0, "two names that are no Unicode: " .. made.stderr)
  t.lua(([[ ned.dir.open(%q) ]]):format(dir))
  t.keys "g"
  t.settle()
  goto_name "caf\u{FFFD}"
  t.keys "d"
  t.settle()
  local flagged = 0
  for _ in text():gmatch("\nD [^\n]* caf\u{FFFD}\n") do
    flagged = flagged + 1
  end
  t.eq(flagged, 1, "one line is flagged: " .. text())
  t.keys "x"
  t.ok(on_screen("Delete caf\u{FFFD}?"), "x deletes one file: " .. t.screen())
  t.keys "y"
  t.settle()
  local left
  if windows then
    left = powershell(("@(Get-ChildItem -LiteralPath '%s' -Filter 'caf*').Count"):format(native_dir)).stdout
      :gsub("\r", "")
  else
    left = t.proc.run("sh", "-c", "ls '" .. dir .. "' | grep -c '^caf'").stdout
  end
  t.eq(left, "1\n", "the other one stays")
end

t.file("safe/n/a.txt", "a\n")
t.file("safe/n/b.txt", "b\n")
t.file("safe/n/c.log", "c\n")
t.lua [[ ned.opt.dir.header_details = true ]]
t.lua(([[ ned.dir.open(%q) ]]):format(dir .. "/n"))
t.settle()
local a = text():find(" a.txt\n", 1, true)
local b = text():find(" b.txt\n", 1, true)
t.lua(([[ ned.view.current():set_selections({{mark=%d,head=%d}}, {region="active"}) ]]):format(a, b + 1))
t.keys "m"
t.settle()
local head = t.lua [[ return ned.view.current():selections()[1].head ]]
t.ok(text():sub(head + 1):match("^[^\n]*c%.log"), "point advanced past both marked rows")
local before = text()
t.keys "* c * C-j"
t.settle()
t.eq(text(), before, "a control key cannot become a mark")
t.keys "U"
goto_name "a.txt"
t.keys "m"
goto_name "b.txt"
t.keys "d"
t.keys "/"
t.type "log"
t.keys "RET"
t.settle()
local header = t.screen():match("1 file[^\n]*")
t.ok(header and not header:find("marked") and not header:find("flagged"), "counts follow the visible list")
t.lua [[ ned.opt.dir.header_details = false ]]
goto_name "c.log"
t.keys "D"
t.ok(on_screen("Delete c.log?"), "D asks about the file shown: " .. t.screen())
t.keys "y"
t.settle()
t.eq(read(dir .. "/n/a.txt"), "a\n", "the hidden marked file stays")
t.eq(read(dir .. "/n/c.log"), nil, "c.log is deleted")

t.file("safe/m/target", "t\n")
t.proc.run("chmod", "644", dir .. "/m/target")
-- Windows has no 644: a file there is 666 or, read-only, 444.
local mode = t.stat(dir .. "/m/target").mode
t.symlink("target", dir .. "/m/link")
t.lua(([[ ned.dir.open(%q) ]]):format(dir .. "/m"))
t.settle()
t.keys "M-a"
local edited = t.lua [[
  local b = ned.view.current().buffer
  local text = b:text(0, b:len())
  local stop = text:find(" link %-> target\n")
  local start = stop
  while start > 0 and text:sub(start, start) ~= "\n" do start = start - 1 end
  -- The line is the mark, a space, then the type letter: the permissions follow it.
  return pcall(function() b:replace(start + 3, start + 12, "rwx------") end)
]]
t.keys "C-c C-c"
t.settle()
t.eq(t.stat(dir .. "/m/target").mode, mode,
  "the target's mode is unchanged (the edit was " .. (edited and "taken" or "refused") .. ")")

t.file("safe/r/alpha.txt", "alpha\n")
t.lua(([[ ned.dir.open(%q) ]]):format(dir .. "/r"))
t.settle()
t.keys "M-a"
t.lua [[
  local b = ned.view.current().buffer
  local at = b:text(0, b:len()):find(" alpha.txt\n", 1, true)
  for _, split in ipairs { "\n", "\r", "\r\n" } do
    local ok, why = pcall(function() b:replace(at, at + 5, "a" .. split .. "b") end)
    assert(not ok and tostring(why):find("Text is read-only", 1, true), tostring(why))
    assert(b:text(at, at + 5) == "alpha")
  end
  b:with_writable(function() b:replace(at + 5, at + 5, "\n") end)
]]
t.keys "C-c C-c"
t.settle()
t.expect_echo "Applied 0 edits, 1 refused"
t.eq(read(dir .. "/r/alpha.txt"), "alpha\n", "alpha.txt keeps its name")
-- BSD's wc pads its count.
t.eq(t.proc.run("sh", "-c", "ls '" .. dir .. "/r' | wc -l").stdout:match("%d+"), "1", "and no other file appears")

t.file("safe/w/sub/inner.txt", "inner\n")
t.file("safe/c.txt", "c\n")
t.lua(([[ ned.dir.open(%q) ]]):format(dir))
t.keys "g"
t.settle()
t.keys "C-x 1 C-x 3 C-x o"
t.lua(([[ ned.dir.open(%q) ]]):format(dir .. "/w"))
t.settle()
t.keys "C-x o U"
goto_name "c.txt"
t.keys "C"
t.settle()
t.keys "RET"
t.settle()
t.eq(read(dir .. "/w/c.txt"), "c\n", "copied into the dwim target")
t.eq(read(dir .. "/w/sub/c.txt"), nil, "not into its subdirectory")
t.keys "C-x 1"

-- After flagging the nested entry, point is on its namesake in the parent directory.
local name = windows and "notes.txt" or "notes\n2027.txt"
local shown = name:gsub("\n", "?")
local inside = t.file("safe/reports/pkg/" .. name, "inside")
local outside = t.file("safe/reports/" .. name, "outside")
t.lua(([[ ned.dir.open(%q) ]]):format(dir .. "/reports"))
t.settle()
t.keys "TAB n"
t.settle()

local function question(label)
  local prompt = t.buffer("Minibuf-1") or ""
  t.ok(prompt:find(label, 1, true) == 1, prompt)
end

t.keys "R RET"
t.settle()
local log = t.buffer("Directory operations") or ""
t.ok(log:find("Cannot move to same file: " .. dir .. "/reports/pkg/" .. shown, 1, true), log)

t.keys "C"
question("Copy " .. shown .. " to: ")
t.type "../"
t.keys "RET"
t.settle()
question("Overwrite '" .. shown .. "'?")
t.keys "n"
t.settle()
t.keys "D"
question("Delete pkg/" .. shown .. "?")
t.keys "n"
t.lua [[ ned.opt.dir.delete_by_moving_to_trash = true ]]
t.keys "d x"
question("Trash pkg/" .. shown .. "?")
t.keys "n"
t.lua [[ ned.opt.dir.delete_by_moving_to_trash = false ]]
t.eq(read(inside), "inside")
t.eq(read(outside), "outside")
