-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc, pointer

-- Manual pages preserve emphasis and let users navigate sections and follow references.

local t = ned.test
t.scheme "ned-adv360"

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    local got = ready()
    if got then
      return got
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s"):format(what, t.buffer("Messages") or ""))
end

local function read(path)
  local f = io.open(path)
  if not f then
    return ""
  end
  local text = f:read("a")
  f:close()
  return text
end

local log = t.file("man.log", "")
local page = [[
case "$*" in
"1 ls")
  printf 'LS(1)            User Commands            LS(1)\n\n'
  printf 'N\bNA\bAM\bME\bE\n       ls - list directory contents\n\n'
  printf 'S\bSY\bYN\bNO\bOP\bPS\bSI\bIS\bS\n       l\bls\bs [_\bO_\bP_\bT_\bI_\bO_\bN]...\n\n'
  printf 'S\bSE\bEE\bE A\bAL\bLS\bSO\bO\n       dir(1), printf(3)\n\n'
  printf 'GNU coreutils 9.11         July 2026         LS(1)\n' ;;
"1 dir"|"3 printf")
  printf 'PAGE %s\n\nN\bNA\bAM\bME\bE\n       a page\n' "$*" ;;
*)
  echo "No manual entry for $*" >&2
  exit 16 ;;
esac
]]
local script = ([[#!/bin/sh
printf '%%s|%%s|%%s\n' "$*" "$MANWIDTH" "$MAN_KEEP_FORMATTING" >> %q
if [ "$1" = "-k" ]; then
  printf 'ls (1)               - list directory contents\n'
  printf 'printf (1)           - format and print data\n'
  printf 'printf (3)           - formatted output conversion\n'
  printf 'dir (1)              - list directory contents\n'
  exit 0
fi
]]):format(log) .. page
local man = t.file("bin/man", script)
t.proc.script(man)
t.lua(("ned.opt.env.path_prepend = { %q }"):format(man:match("^(.*)/man$")))
t.open(t.file("notes.txt", "see ls(1) and printf(3)\n"))

local function shown(text)
  return t.screen():find(text, 1, true)
end

local function count(text)
  local n, from = 0, 1
  local screen = t.screen()
  while true do
    local at = screen:find(text, from, true)
    if not at then
      return n
    end
    n, from = n + 1, at + 1
  end
end

local function named(name)
  return t.lua(("for _, b in ipairs(ned.buffer.list()) do if b.name == %q then return true end end return false")
    :format(name))
end

local function select(name)
  t.lua(([[for _, v in ipairs(ned.view.list()) do
             if v.buffer.name == %q then v:select() return end
           end]]):format(name))
end

local function point()
  return t.lua "return ned.view.current():selections()[1].head"
end

local function at(text)
  return t.lua("return ned.buffer.current():text()"):find(text, 1, true) - 1
end

local function go(text)
  t.lua(("ned.view.current():set_selections({ %d })"):format(at(text)))
end

local function face(pos)
  return t.lua(("local s = ned.buffer.current():span_at(%d) return s and s.face"):format(pos))
end

t.lua 'ned.opt.prompt.layout = "list"'
go "ls(1)"
t.keys "M-x"
t.type "man.open"
t.keys "RET"
wait_for(function() return shown "Manual entry (default ls(1))" end, "M-x man's prompt")
t.type "printf"
local function rows()
  return t.buffer "completions" or ""
end
wait_for(function() return rows():find("formatted output conversion", 1, true) end, "the descriptions")
t.ok(rows():find("printf(3)", 1, true), rows())
t.keys "C-g"
t.lua 'ned.opt.prompt.layout = "inline"'
t.keys "M-x"
t.type "man.open"
t.keys "RET"
wait_for(function() return shown "Manual entry (default ls(1))" end, "the man prompt")
t.keys "RET"

wait_for(function() return named "Man 1 ls" end, "Man 1 ls")
wait_for(function() return (t.buffer "Man 1 ls" or ""):find("SEE ALSO", 1, true) end, "the page's text")
local text = t.buffer "Man 1 ls"
t.ok(not text:find("\b", 1, true), "no overstrike left: " .. text)
t.ok(text:find("NAME\n       ls - list directory contents\n", 1, true), text)
t.ok(text:find("ls [OPTION]...\n", 1, true), text)
local call = read(log):match("1 ls|[^\n]*")
local width = tonumber(call:match("^1 ls|(%d+)|1$"))
t.ok(width and width >= 20 and width <= 80, "MANWIDTH from the window, at most 80: " .. call)
select "Man 1 ls"
t.eq(t.lua "return ned.buffer.current().mode", "manual-page")
t.eq(face(at "NAME"), "man-bold", "bold")
t.eq(face(at "OPTION"), "man-underline", "underlined")
t.eq(face(at "list directory"), nil, "plain")

t.lua "ned.view.current():set_selections({ 0 })"
t.keys "n"
t.eq(point(), at "NAME", "n: the next section")
t.keys "n"
t.eq(point(), at "SYNOPSIS", "n again")
t.keys "p"
t.eq(point(), at "NAME", "p: the previous section")
t.keys "s"
t.eq(point(), at "SEE ALSO", "s: SEE ALSO")
t.keys "g"
wait_for(function() return shown "Go to section (default NAME)" end, "the section prompt")
t.type "SYNOPSIS"
t.keys "RET"
t.eq(point(), at "SYNOPSIS", "g: the section asked for")

local before = count "SEE ALSO"
t.keys "M-x symbol.pick_project RET"
t.type "SEE ALSO"
wait_for(function() return count "SEE ALSO" > before end, "imenu's sections")
t.keys "RET"
t.settle()
t.eq(point(), at "SEE ALSO", "imenu goes to the section")

local lc = t.lua(("local p = ned.buffer.current():line_col(%d) return p.line .. ' ' .. p.col"):format(at "dir(1)"))
local row, col = lc:match("^(%d+) (%d+)$")
row, col = tonumber(row), tonumber(col)
t.lua "ned.view.current():set_selections({ 0 })"
t.eq(t.pointer { buffer = "Man 1 ls", row = row - 1, col = col + 1 }, "hand", "a reference takes the mouse")
local footer = t.lua(("local p = ned.buffer.current():line_col(%d) return p.line .. ' ' .. p.col")
  :format(at "GNU coreutils" + #"GNU coreutils 9.11         July 2026         "))
local frow, fcol = footer:match("^(%d+) (%d+)$")
t.ok(t.pointer { buffer = "Man 1 ls", row = tonumber(frow) - 1, col = tonumber(fcol) + 1 } ~= "hand",
  "the footer takes no mouse")
t.keys "r"
wait_for(function() return shown "Refer to (default dir(1))" end, "r on the header: SEE ALSO's first")
t.keys "C-g"

t.click { buffer = "Man 1 ls", row = row - 1, col = col + 1 }
wait_for(function() return named "Man 1 dir" end, "a click opens dir(1)")
select "Man 1 ls"
go "printf(3)"
t.keys "RET"
wait_for(function() return named "Man 3 printf" end, "RET opens printf(3)")
select "Man 3 printf"
t.keys "k"
t.settle()
t.ok(not named "Man 3 printf", "k kills the page")
select "Man 1 ls"
go "printf(3)"
t.keys "r"
wait_for(function() return shown "Refer to (default printf(3))" end, "the reference prompt")
t.keys "RET"
wait_for(function() return named "Man 3 printf" end, "r opens printf(3)")

select "Man 1 ls"
t.keys "m"
wait_for(function() return shown "Manual entry (default printf(3))" end, "m: the man prompt")
t.type "nosuch"
t.keys "C-RET"
wait_for(function() return (t.buffer "Messages" or ""):find("Can't find the nosuch manpage", 1, true) end,
  "the failure")
t.ok(not named "Man nosuch", "no buffer for a page man cannot find")
select "Man 1 ls"
t.keys "m"
wait_for(function() return shown "Manual entry (default" end, "m again")
t.keys "M-p"
wait_for(function() return shown "\nnosuch" end, "M-p: the page asked for before")
t.keys "C-g"
