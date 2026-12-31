-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc, term

-- Opening a compilation hyperlink passes the URL and ned's environment to the configured opener.
local t = ned.test
t.proc.posix_shell()
local dir = t.file("project/tools/setup.sh", "echo ran > ran\n"):match("^(.*)/tools/")
local observed = t.file("project/observed", "")
-- A Windows command line would strip a backslash from the escapes.
t.file("project/link.sh", [[printf '\033]8;;https://example.org/my document\033\\open document\033]8;;\033\\\n'
printf '\033]8;;tools/setup.sh\033\\https://example.org/setup\033]8;;\033\\\n'
]])
local system = t.lua [[ return ned.os ]]
local opener = t.lua [[ return ned.opt.terminal.url_opener ]]
local recorder = [[printf '%s\n' "$1" >> observed
printf '%s[%s%s]' "$NED_EXTERNAL_TEST" "$INSIDE_NED" "$GIT_TERMINAL_PROMPT" >> observed
]]
if system == "windows" then
  t.file("project/open file.sh", recorder)
  opener = "sh 'open file.sh'"
else
  if system == "macos" then
    -- Simulate a fresh LaunchServices app. Only --env can supply this variable to it.
    recorder = [[unset NED_EXTERNAL_TEST
while [ "$1" = --env ]; do
  export "$2" || exit 1
  shift 2
done
]] .. recorder
  end
  local script = t.file("project/" .. opener, "#!/bin/sh\n" .. recorder)
  t.eq(t.proc.run("chmod", "+x", script).code, 0)
  t.lua(([[ ned.opt.env.path_prepend = { %q } ]]):format(dir))
end
t.lua(([==[
  ned.opt.terminal.url_opener = %q
  local run = ned.compile.run {
    command = "sh link.sh",
    cwd = %q,
    buffer = "compile: file link",
  }
  ned.spawn(function()
    assert(run:wait().ok)
    local view = ned.view.current()
    view:set_buffer(ned.buffer.get("compile: file link"))
    local text = view.buffer:text()
    local start = assert(text:find("\nopen document\n", 1, true))
    view:set_selections({start})
    ned.env.set("NED_EXTERNAL_TEST", "value with spaces = yes")
    ned.command.run("compile.open_link")
  end)
]==]):format(opener, dir))
local expected = "https://example.org/my document\nvalue with spaces = yes[]"
t.eq(t.term.wait_bytes(observed, expected, 30000), expected, "the opener got the address and the user's environment")

t.lua [[
  ned.spawn(function()
    local view = ned.view.current()
    local text = view.buffer:text()
    view:set_selections({ assert(text:find("\nhttps://example.org/setup\n", 1, true)) })
    ned.command.run("compile.open_link")
  end)
]]
for _ = 1, 1000 do
  t.settle()
  if t.lua "return ned.buffer.current().name" == "setup.sh" then break end
  t.proc.run("sleep", "0.02")
end
t.eq(t.lua "return ned.buffer.current().name", "setup.sh", "the program's file opens in ned")
t.eq(t.buffer("setup.sh"), "echo ran > ran\n")
t.eq(t.term.wait_bytes(observed, expected, 10), expected, "the opener got nothing more")
t.eq(io.open(dir .. "/ran"), nil, "nothing ran it")
