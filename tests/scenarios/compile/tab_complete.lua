-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: proc

-- Complete programs, variables and file names in a compile command.
-- The shell must read the selected name literally, even with spaces or brackets.

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.prompt.completion_ui = "popup" ]]
t.file(".project", "")
for _, name in ipairs { "q/r/s/file.txt", "my notes.txt", "my nodes.txt", "item1.txt" } do
  t.file("w/" .. name, "\n")
end
t.file("w/item[1].txt", "literal\n")
t.file("w/o'brien.txt", "quoted\n")
local env_dir = t.file("w/env/one.txt", "1\n"):match("^(.*)/[^/]*$")
t.open(t.file("subdir/inner.txt", "x\n"))

-- FileCheck also contains "ech". The program starting with it should win.
local windows = t.lua [[ return ned.os ]] == "windows"
local ext = windows and ".cmd" or ""
local programs = {}
for _, name in ipairs { "echo", "FileCheck" } do
  programs[#programs + 1] = t.file("bin/" .. name .. ext, "#!/bin/sh\n")
end
local not_yet = t.file("bin/echoes.txt", "not a program\n")
t.eq(t.proc.run("chmod", "+x", (table.unpack or unpack)(programs)).code, 0)
local bin = programs[1]:match("^(.*)/[^/]*$")
t.lua(string.format(
  [[ ned.env.set("PATH", %q)
     ned.env.set("NEDTAB_DIR", %q)
     ned.env.set("NEDTAB_ALPHA", "1")
     ned.env.set("NEDTAB_ALPINE", "2") ]],
  bin,
  env_dir
))

local function input()
  return t.lua [[ return ned.buffer.current():text():match("^Compile %b(): (.*)$") ]]
end

local function ask(text)
  t.keys "M-x compile.project RET"
  t.settle()
  t.type(text)
end

local function complete(text)
  ask(text)
  t.keys "TAB"
  t.settle()
end

local function quit()
  for _ = 1, 3 do
    if not t.lua [[ return ned.buffer.current().name:find("^Minibuf") ~= nil ]] then
      return
    end
    t.keys "C-g"
    t.settle()
  end
end

for _, case in ipairs {
  { "ech", "echo" .. ext .. " " },
  { "cat subd", "cat subdir/" },
  { "echo $NEDTAB_AL", "echo $NEDTAB_ALP" },
  { "cat $NEDTAB_DIR/on", "cat $NEDTAB_DIR/one.txt " },
} do
  complete(case[1])
  t.eq(input(), case[2], case[1])
  quit()
end

-- Changing the mode of a file leaves its directory timestamp alone.
if not windows then
  t.eq(t.proc.run("/usr/bin/env", "PATH=/usr/bin:/bin", "chmod", "+x", not_yet).code, 0)
  complete "echoe"
  t.eq(input(), "echoes.txt ", "a file runnable since the last listing")
  quit()
end

t.lua [[ ned.opt.shell.program = "cmd.exe" ]]
complete "type w/my"
t.eq(input(), 'type "w/my no')
t.keys "TAB"
t.settle()
t.eq(input(), 'type "w/my nodes.txt" ')
quit()
t.lua [[ ned.opt.shell.program = "" ]]

t.proc.posix_shell()
complete "cat w/my"
t.eq(input(), "cat w/my\\ no", "the start the names share, escaped")
quit()
complete "cat w/my\\ not"
t.eq(input(), "cat w/my\\ notes.txt ", "the escaped blank stays in the word")
quit()
complete "cat \"w/my not"
t.eq(input(), "cat \"w/my notes.txt\" ", "inside quotes, which close")
quit()

-- Each part ends at a cursor. The prompt includes the project directory.
local function ask_with_primary(primary, ...)
  local parts = { ... }
  local text = table.concat(parts)
  ask(text)
  local start = t.lua [[ return ned.buffer.current():len() ]] - #text
  local heads, at = {}, start
  for i, part in ipairs(parts) do
    at = at + #part
    heads[i] = at
  end
  primary = primary or #heads
  t.lua(("ned.view.current():set_selections({%s}, {primary=%d})"):format(table.concat(heads, ","), primary))
  return function(key, ...)
    local leader = t.lua [[
      for i, sel in ipairs(ned.view.current():selections()) do
        if sel.primary then return i end
      end
    ]]
    t.keys(key)
    t.settle()
    local expected = { ... }
    t.eq(input(), table.concat(expected), key)
    local sels = t.lua [[ return ned.view.current():selections() ]]
    t.eq(#sels, #expected, "all cursors remain")
    local pos = start
    for i, part in ipairs(expected) do
      pos = pos + #part
      t.eq(sels[i].head, pos, key .. " at cursor " .. i)
    end
    t.ok(sels[leader].primary, "the same cursor still leads")
  end
end

local function ask_at(...)
  return ask_with_primary(nil, ...)
end

-- Reuse the space already after the first file. Leave the unrelated word alone.
local check = ask_at("cat w/env/on", " other", " w/env/on")
check("TAB", "cat w/env/one.txt ", "other", " w/env/one.txt ")
check("C-_", "cat w/env/on", " other", " w/env/on")
quit()

-- Keep the separator under point. The next completion can use the
-- existing filename, even inside a pair of quotes.
check = ask_with_primary(2, 'cat "w/en', '/one.txt" w/en', '/one.txt tail')
check("TAB", 'cat "w/env/', 'one.txt" w/env/', 'one.txt tail')
check("TAB", 'cat "w/env/one.txt" ', 'w/env/one.txt ', 'tail')
quit()
check = ask_with_primary(1, "cat w/en", "\\/one.txt w/en", "\\/one.txt")
check("TAB", "cat w/env\\/", "one.txt w/env\\/", "one.txt")
quit()

-- A quote that starts in the directory name still protects the next
-- component. Dropping its opener would make the closer swallow the tail.
check = ask_with_primary(2, "cat w/e'n", "/one.txt' w/en", "/one.txt tail")
check("TAB", "cat w/env/'", "one.txt' w/env/", "one.txt tail")
check("C-_", "cat w/e'n", "/one.txt' w/en", "/one.txt tail")
quit()
check = ask_with_primary(1, 'cat w/e"n', '/one.txt" w/e', 'n/one.txt tail')
check("TAB", 'cat w/env/"', 'one.txt" w/env/', 'one.txt tail')
quit()
check = ask_with_primary(2, "cat w/e'n", "'v w/en", " tail")
check("TAB", "cat w/env/", " w/env/", " tail")
quit()

-- Only reuse a matching remainder. Keep the other filename and its cursor.
check = ask_with_primary(2, 'cat w/env/on', '.txt "w/env/on', 'e.txt" w/env/on', '-other.txt tail')
check("TAB", 'cat w/env/one.txt ', '"w/env/one.txt" ', 'w/env/on', '-other.txt tail')
check("C-_", 'cat w/env/on', '.txt "w/env/on', 'e.txt" w/env/on', '-other.txt tail')
quit()
check = ask_with_primary(2, 'cat "w/env/o', 'n.txt" w/env/on', '.txt w/env/o', 'n.bak tail')
check("TAB", 'cat "w/env/one.txt" ', 'w/env/one.txt ', 'w/env/o', 'n.bak tail')
quit()
check = ask_with_primary(2, "cat w/env/o", "'ne.txt' 'w/env/o", "'ne.txt w/env/o", "'ther.txt' tail")
check("TAB", "cat w/env/one.txt ", "'w/env/one.txt' ", "w/env/o", "'ther.txt' tail")
quit()

-- Quotes inside a program name belong to the same command word.
check = ask_at("'File'C", " && F'ile'C")
check("TAB", "'FileCheck" .. ext .. "' ", "&& FileCheck" .. ext .. " ")
check("C-_", "'File'C", " && F'ile'C")
quit()

check = ask_with_primary(2, "FileC", 'heck' .. ext .. ' && "FileC', 'heck' .. ext .. '" tail')
check("TAB", "FileCheck" .. ext .. " ", '&& "FileCheck' .. ext .. '" ', "tail")
quit()

-- A cursor at the start of the same component must not repeat its completion.
ask "cat w/env/on"
t.lua [[
  local at = ned.buffer.current():len()
  ned.view.current():set_selections({at - 2, at}, {primary = 1})
]]
t.keys "TAB"
t.settle()
t.eq(input(), "cat w/env/one.txt on", "only the primary insertion owns this field")
quit()

check = ask_at("cat w/my", " w/my")
check("TAB", "cat w/my\\ no", " w/my\\ no")
check("TAB", "cat w/my\\ nodes.txt ", "w/my\\ nodes.txt ")
quit()

check = ask_with_primary(2, 'cat "w/my', ' nodes.txt" w/my', '\\ nodes.txt tail')
check("TAB", 'cat "w/my no', 'des.txt" w/my\\ no', 'des.txt tail')
check("TAB", 'cat "w/my nodes.txt" ', 'w/my\\ nodes.txt ', 'tail')
quit()

-- A shared prefix cannot decide whether the rest of the name matches.
-- Show the choices even though the first key made no edit.
check = ask_with_primary(2, 'cat "w/my', '.txt" w/my', '.txt tail')
check("TAB", 'cat "w/my', '.txt" w/my', '.txt tail')
t.ok((t.buffer("completion-popup") or ""):find("my nodes.txt", 1, true), "the choices are visible")
check("TAB", 'cat "w/my nodes.txt" ', 'w/my\\ nodes.txt ', 'tail')
quit()

-- Compatible paths may need different escaping. Other directories and
-- literal dollar signs must not borrow this lookup.
check = ask_at('cat "w/my not', '" elsewhere/my', ' w/my\\ not')
check("TAB", 'cat "w/my notes.txt" ', 'elsewhere/my', ' w/my\\ notes.txt ')
quit()

-- A basename can span several quoted and bare fragments. Replace all of it
-- and only reuse a closing quote if it still matches the directory prefix.
check = ask_at("cat 'w/env/o'n", " 'w/env/o'n")
check("TAB", "cat 'w/env/one.txt' ", "'w/env/one.txt' ")
check("C-_", "cat 'w/env/o'n", " 'w/env/o'n")
quit()
check = ask_at("cat w/env/o'n", "' w/env/on")
check("TAB", "cat w/env/one.txt ", "w/env/one.txt ")
quit()
check = ask_at("cat 'w/my 'not", ' w/my" "not')
check("TAB", "cat 'w/my notes.txt' ", "w/my\\ notes.txt ")
quit()
check = ask_at("cat 'w/m'y", " w/my")
check("TAB", "cat 'w/my no", "' w/my\\ no")
check("TAB", "cat 'w/my nodes.txt' ", "w/my\\ nodes.txt ")
quit()
check = ask_at("cat 'w/'en'v/'o'n", "' 'w/'en'v/'on")
check("TAB", "cat 'w/'en'v/'one.txt ", "'w/'en'v/'one.txt ")
quit()

check = ask_at("cat '$NEDTAB_DIR/on", "' $NEDTAB_DIR/on")
check("TAB", "cat '$NEDTAB_DIR/on", "' $NEDTAB_DIR/one.txt ")
quit()
check = ask_at("echo ${NEDTAB_ALPH", "} $NEDTAB_ALPH")
check("TAB", "echo ${NEDTAB_ALPHA}", " $NEDTAB_ALPHA")
quit()
check = ask_with_primary(2, 'echo $NEDTAB_ALPH', 'OTHER "${NEDTAB_ALPH', 'A}" tail')
check("TAB", 'echo $NEDTAB_ALPH', 'OTHER "${NEDTAB_ALPHA}', '" tail')
quit()
check = ask_with_primary(2, "cat $NEDTAB_DI", "R\\/one.txt ${NEDTAB_DI", "R}/one.txt")
check("TAB", "cat $NEDTAB_DIR\\/", "one.txt ${NEDTAB_DIR}/", "one.txt")
quit()
check = ask_with_primary(2, 'cat "$NEDTAB_DI', 'R"/one.txt "${NEDTAB_DI', 'R}"/one.txt')
check("TAB", 'cat "$NEDTAB_DIR"/', 'one.txt "${NEDTAB_DIR}"/', 'one.txt')
quit()

-- A partial quote cannot extend across the next argument.
t.lua [[ ned.opt.shell.program = "cmd.exe" ]]
t.file("mixed/has space/file.txt", "cmd\n")
check = ask_with_primary(1, 'type mixed/h"a', '/file.txt" tail')
check("TAB", 'type "mixed/has space/', 'file.txt" tail')
quit()
check = ask_at("type w/my", " w/my")
check("TAB", 'type "w/my no', '" "w/my no')
check("TAB", 'type "w/my nodes.txt" ', '"w/my nodes.txt" ')
quit()
t.file("nu-test/o'brien/file.txt", "nu\n")
t.lua [[ ned.opt.shell.program = "nu" ]]
check = ask_with_primary(2, "cat 'nu-test/o", "/file.txt' 'nu-test/o", "/file.txt' tail")
check("TAB", "cat \"nu-test/o'brien/", "file.txt\" \"nu-test/o'brien/", 'file.txt" tail')
quit()
check = ask_with_primary(1, "cat 'nu-test/o", "/file.txt")
check("TAB", "cat 'nu-test/o", "/file.txt")
quit()
t.lua [[ ned.opt.shell.program = "" ]]
t.proc.posix_shell()

-- A second filter belongs to the field, not to a new argument.
check = ask_at("cat w/item", " other", " w/item")
t.keys "TAB"
t.settle()
t.keys "M-SPC"
t.type ".txt"
t.settle()
check("TAB", "cat w/item1.txt ", "other", " w/item1.txt ")
quit()

-- Adding a cursor before the others shifts their indexes. Only the two
-- cursors that inserted a filter should complete.
check = ask_at("cat w/item .txt w/item", " w/item")
t.keys "TAB"
t.settle()
t.keys "M-SPC"
t.type ".txt"
t.settle()
t.lua [[
  local v = ned.view.current()
  local s = v:selections()
  v:set_selections({s[1].head - #" w/item .txt", s[1].head, s[2].head}, {primary = 3})
]]
check("TAB", "cat w/item .txt", " w/item1.txt ", "w/item1.txt ")
quit()

-- A quoted tilde names the project's literal ~ directory. The bare path
-- points into the home directory and must not receive this completion.
t.file("~/nedtab-local.txt", "local\n")
check = ask_at("cat ~/nedtab", " '~/nedtab")
check("TAB", "cat ~/nedtab", " '~/nedtab-local.txt' ")
quit()

-- Moving past the newly inserted separator must not turn the next
-- argument into a filter, even when it matches a candidate.
ask "cat w/item .txt"
t.lua [[ ned.view.current():set_selections({ned.buffer.current():len() - #" .txt"}) ]]
t.keys "TAB"
t.settle()
t.keys "M-SPC"
t.settle()
t.lua [[ ned.view.current():set_selections({ned.buffer.current():len()}) ]]
t.keys "TAB"
t.settle()
t.eq(input(), "cat w/item  .txt", "the next argument belongs to the user")
quit()

t.lua [[ ned.opt.prompt.completion_ui = "list" ]]
check = ask_at("cat subd", " subd")
check("TAB", "cat subdir/", " subdir/")
quit()
check = ask_at("cat w/my", " w/my")
check("TAB RET", "cat w/my\\ nodes.txt ", "w/my\\ nodes.txt ")
quit()
-- The primary can stay put while the set of destinations changes.
ask "cat w/my w/my"
t.lua [[ _G.compile_caller = ned.view.current() ]]
t.keys "TAB"
t.settle()
t.lua [[
  local at = compile_caller.buffer:len()
  compile_caller:set_selections({at - #" w/my", at}, {primary=2})
  _G.compile_caller = nil
]]
t.keys "RET"
t.settle()
t.eq(input(), "cat w/my w/my", "a pending choice cannot edit a newly added cursor")
quit()
t.lua [[ ned.opt.prompt.completion_ui = "popup" ]]

ask "cat w/q"
t.keys "TAB TAB TAB TAB"
t.settle()
t.eq(input(), "cat w/q/r/s/file.txt ", "each TAB completes the text the one before it left")
quit()

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what)
end

if not windows then
  t.lua(string.format([[ ned.env.set("PATH", %q) ]], bin .. ":/usr/bin:/bin"))
end
check = ask_at("cat 'w/o", "' w/o")
check("TAB", "cat 'w/o'\\''brien.txt' ", "w/o\\'brien.txt ")
t.eq(t.proc.run("sh", "-c", input()).stdout, "quoted\nquoted\n", "both paths name the same file")
quit()
check = ask_at("cat 'w/o'\\''bri", "' w/o\\'bri")
check("TAB", "cat 'w/o'\\''brien.txt' ", "w/o\\'brien.txt ")
t.eq(t.proc.run("sh", "-c", input()).stdout, "quoted\nquoted\n", "the completed apostrophe stays literal")
quit()

complete "cat w/item["
t.eq(input(), "cat w/item\\[1\\].txt ")
t.eq(t.proc.run("sh", "-c", input()).stdout, "literal\n", "the shell reads the selected file")
quit()

ask "echo ./sub"
t.keys "TAB RET"
local ran
wait_for(function()
  ran = t.buffer("compile: project") or t.buffer("compile") or ""
  return ran:find("\nCompilation finished at ", 1, true) ~= nil
end, "the compilation")
t.ok(ran:find("^'echo %./subdir/' in [^\n]*\n\n%./subdir/\n"), "the completed command ran: " .. ran)
