-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- Without a language server, file lookup distinguishes include paths, ordinary paths and URLs.

local t = ned.test
t.scheme "ned-adv360"

local function wait_for(ready, what)
  for _ = 1, 1000 do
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

local function executable(name, script)
  return t.proc.script(t.file("bin/" .. name, script))
end

local fixture = t.file("fixture-inc/stdio.h", "int printf(const char *, ...);\n")
local include = fixture:match("^(.*)/stdio%.h$")
local cxx = t.file("fixture-cxx/vector", "namespace std {}\n"):match("^(.*)/vector$")
local log = t.file("browser.log", "")
local browser = t.file("bin/browser.sh", ("#!/bin/sh\nprintf '%%s\\n' \"$1\" >> %q\n"):format(log))
local opener = t.proc.opener_script(browser)
local listing = "#!/bin/sh\ncat >/dev/null\nprintf '#include <...> search starts here:\\n %s\\nEnd of search list.\\n' >&2\n"
local probe = t.file("probe.log", "")
local alt = t.file("fixture-new/vector", "// new\n"):match("^(.*)/vector$")
executable("c++", ([=[#!/bin/sh
case "$NED_TEST_PROBE" in
  wait) echo waiting > %q; while [ ! -s %q ]; do sleep 0.02; done ;;
  retry) if [ ! -s %q ]; then echo failed > %q; exit 1; fi ;;
esac
cat >/dev/null
default=%q
printf '#include <...> search starts here:\n %%s\nEnd of search list.\n' "${NED_TEST_INCLUDE:-$default}" >&2
]=]):format(probe, probe .. ".release", probe, probe, cxx))
executable("cc", listing:format("/nonexistent-ned-test-cc"))
local bin = browser:match("^(.*)/[^/]+$")
t.file("proj/src/a.rs", "fn a() {}\n")
t.file("proj/src/unique_sibling.rs", "fn u() {}\n")
t.file("proj/relinc/rel_only.h", "int r;\n")
t.file("proj/stdio.h", "/* the project's own */\n")
t.file("proj/src/README", "Build instructions\n")
t.file("proj/src/COPYING", "License terms\n")
t.file("proj/src/NOTICE", "Notices\n")
t.file("proj/src/native-notes", "Implementation notes\n")
t.file("proj/src/native", "int native;\n" .. ("// header\n"):rep(30000))
t.file("proj/src/Makefile", "all:\n")
t.file("proj/src/build", "#!/bin/sh\n")
t.file("proj/src/other", "// -*- C++ -*-\n")
t.file("proj/src/data.unknown", "data\n")
local main = t.file("proj/main.c", [[
#include <stdio.h>
#include <rel_only.h>
#include "src/native" // see "src/NOTICE"
#include "src/Makefile"
#include "src/build"
#include "src/other"
#include "src/data.unknown"
/* docs: https://example.com/ned/docs. */
/* see src/a.rs and src/a there */
/* position: src/a.rs:1:4 */
/* see src/README and src/COPYING */
]])
local cpp = t.file("proj/main.cpp", "#include <vector>\n")
t.lua(([[ ned.opt.file.include_path = { %q, "relinc" }
          ned.opt.git.program = "no-git-for-grammar-fetch"
          ned.opt.env.path_prepend = { %q } ]]):format(include, bin))
t.open(main)

local function at(text, offset)
  local start = t.lua("return ned.buffer.current():text()"):find(text, 1, true)
  t.lua(("ned.view.current():set_selections({ %d })"):format(start - 1 + (offset or #text)))
end

local function prompt()
  return t.buffer("Minibuf-1") or ""
end

local function current()
  return t.lua "return ned.buffer.current().name"
end

at "stdio"
t.keys "M-."
t.ok(prompt():find("fixture-inc/stdio.h", 1, true), "file.include_path's stdio.h, not the project's: " .. prompt())
t.ok(prompt():find("^Find file: "), t.screen())
t.keys "RET"
wait_for(function() return current() == "stdio.h" end, "the visit of stdio.h")
t.eq(t.lua "return ned.buffer.current().path", fixture, "the fixture's file, not the system's")
t.open(main)

at "rel_only"
t.keys "M-."
t.ok(prompt():find("proj/relinc/rel_only.h", 1, true), "a relative include directory: " .. prompt())
t.keys "C-g"

for _, case in ipairs { { "README", "C-x f" }, { "COPYING", "M-." }, { "NOTICE", "C-x f" } } do
  t.open(main)
  at("src/" .. case[1])
  t.keys(case[2] .. " RET")
  wait_for(function() return current() == case[1] end, case[1])
  t.eq(t.lua "return ned.buffer.current().mode", "text", case[1])
end

t.open(main)
at "src/native"
t.keys "C-x f"
t.type "-notes"
t.keys "RET"
wait_for(function() return current() == "native-notes" end, "the replacement file")
t.eq(t.lua "return ned.buffer.current().mode", "text", "editing an include prompt to visit another file")

t.open(cpp)
at "vector"
t.record_screens()
t.keys "M-."
wait_for(function() return prompt():find("fixture-cxx/vector", 1, true) end, "the C++ compiler's directory")
t.keys "C-g"
t.eq(current(), "main.cpp", "cancelling leaves the source buffer in place")
t.keys "M-."
wait_for(function() return prompt():find("fixture-cxx/vector", 1, true) end, "the include on a second visit")
t.keys "RET"
wait_for(function() return current() == "vector" end, "the extensionless include")
t.eq(t.lua "return ned.buffer.current().mode", "cpp")
local shown = false
for _, screen in ipairs(t.screens()) do
  if screen:find("namespace", 1, true) then
    shown = true
    t.ok(screen:find("C++", 1, true), "the header shows in C++ from its first frame\n" .. screen)
  end
end
t.ok(shown, "the include opened")
t.open(t.file("proj/README", "Project notes\n"))
t.eq(t.lua "return ned.buffer.current().mode", "text", "a direct visit from C++")

for _, case in ipairs {
  { "native", "c" }, { "Makefile", "makefile" }, { "build", "bash" }, { "other", "cpp" },
  { "data.unknown", "text" },
} do
  t.open(main)
  at("src/" .. case[1])
  t.keys "C-x f"
  if case[1] == "native" then t.type ":1:5" end
  t.keys "RET"
  wait_for(function() return current() == case[1] end, "the file at point: " .. case[1])
  t.eq(t.lua "return ned.buffer.current().mode", case[2], case[1])
  if case[1] == "native" then t.eq(t.lua "return ned.view.current():selections()[1].head", 4) end
end
t.open(main)

at "example"
t.keys "M-."
wait_for(function() return read(log):find("https://example.com/ned/docs\n", 1, true) end, "the browser")
local opening = "Opening https://example.com/ned/docs with " .. opener .. "\n"
wait_for(function() return (t.buffer("Messages") or ""):find(opening, 1, true) end,
  "the echo area saying what opens the link")

local opened = read(log)
local url = "file://" .. (main:find("^/") and "" or "/") .. main:gsub("main%.c$", "src/a.rs")
t.open(t.file("proj/links.txt", "see " .. url .. " there\n"))
at "a.rs"
for _, keys in ipairs { "M-.", "C-x f" } do
  t.keys(keys)
  t.ok(prompt():find("^Find file: .*proj/src/a%.rs"), "the URL's file: " .. prompt())
  t.keys "C-g"
end
t.eq(read(log), opened, "the opener got no file")
t.open(main)

at "a.rs"
t.keys "M-."
t.ok(prompt():find("proj/src/a.rs", 1, true), "the file: " .. prompt())
t.keys "DEL DEL DEL DEL"
t.type "uni"
t.keys "TAB"
t.ok(prompt():find("proj/src/unique_sibling.rs", 1, true), "TAB completes a file name: " .. prompt())
t.keys "C-g"

at("src/a ", 4)
t.keys "M-."
t.ok(prompt():find("proj/src/a.rs", 1, true), "completed: " .. prompt())
t.keys "RET"
wait_for(function() return current() == "a.rs" end, "the visit of a.rs")
t.keys "M-,"
wait_for(function() return current() == "main.c" end, "M-, back from the visit")

at "src/a.rs"
t.keys "C-x f"
t.ok(prompt():find("proj/src/a.rs", 1, true), "C-x f: " .. prompt())
t.keys "RET"
wait_for(function() return current() == "a.rs" end, "the visit of a.rs")
t.keys "g a M-,"
wait_for(function() return current() == "main.c" end, "back from file.find_at_point")

at "src/a.rs:1:4"
t.keys "C-x f"
t.ok(prompt():find("proj/src/a.rs:1:4", 1, true), prompt())
t.keys "RET"
wait_for(function() return current() == "a.rs" end, "the visit with a location")
t.eq(t.lua("return ned.view.current():selections()[1].head"), 3)
t.open(main)

at "there"
t.keys "C-x f"
t.ok(prompt():find("proj/$"), "C-x f on a plain word prompts in the buffer's directory: " .. prompt())
t.ok(prompt():find("^Find file: "), t.screen())
t.keys "C-g"

t.open(cpp)
at "vector"
t.lua(([[ned.env.set("NED_TEST_INCLUDE", %q)
         ned.env.set("NED_TEST_PROBE", "retry")]]):format(alt))
t.keys "C-x f"
wait_for(function() return prompt():find("^Find file: ") end, "the fallback prompt")
t.ok(read(probe):find("failed", 1, true), "the changed environment was probed")
t.keys "C-g"
t.keys "C-x f"
wait_for(function() return prompt():find("fixture-new/vector", 1, true) end, "the retried include probe")
t.keys "C-g"

t.lua [[ned.env.set("NED_TEST_PROBE", "wait")]]
t.keys "C-x f"
wait_for(function() return read(probe):find("waiting", 1, true) end, "a slow include probe")
t.ok(t.screen():find("Looking for a file at point", 1, true), t.screen())
t.keys "C-g"
t.file("probe.log.release", "done")
t.settle()
t.ok(not t.screen():find("Looking for a file at point", 1, true), "quit ends the wait")
t.ok(not t.screen():find("Find file:", 1, true), "no late prompt")

local ok, err = t.config [[
  ned.mode.define_major("my-cpp", { parent = "cpp" })
  ned.mode.remap("my-cpp", "cpp")
]]
t.ok(ok, err)
t.file("proj/src/detail", "int detail;\n")
t.open(t.file("proj/custom.cpp", '#include "src/detail"\n'))
t.eq(t.lua "return ned.buffer.current().mode", "my-cpp")
at "src/detail"
t.keys "C-x f RET"
wait_for(function() return current() == "detail" end, "the include from a derived mode")
t.eq(t.lua "return ned.buffer.current().mode", "my-cpp", "the header keeps the source's derived mode")
