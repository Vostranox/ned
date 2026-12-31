-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc, term

-- Change directory in the chosen terminal. A busy program must receive no input.
local t = ned.test
if t.term.engine() ~= "ghostty" then return end
t.scheme "ned-adv360"
t.resize(132, 30)
t.lua [[ ned.opt.prompt.layout = "list" ]]
local source = t.file("work/notes.txt", "")
local root = source:match("^(.*)/work/notes.txt$")
local db = root .. "/db"
t.mkdir(db)
local dirs = { "maple shell", "cobalt shell", "umber shell" }
for _, name in ipairs(dirs) do
  t.file(name .. "/keep", "")
end
t.lua(string.format([[ ned.env.set("_ZO_DATA_DIR", %q) ]], db))
if t.which("zoxide") and t.proc.run("zoxide", "--version").code == 0 then
  for _, name in ipairs(dirs) do
    local path = root .. "/" .. name
    local added = t.proc.run("zoxide", "add", t.windows and path:gsub("/", "\\") or path)
    t.eq(added.code, 0, added.stderr)
  end
else
  -- A Scoop shim can remain on PATH after its target disappears.
  local rows = {}
  for i, name in ipairs(dirs) do rows[i] = ("1.0 %s/%s\n"):format(root, name) end
  t.file("db/rows", table.concat(rows))
  t.zoxide_fixture(db)
end
t.open(source)

local prompt
if t.windows then
  prompt = t.windows_user_shell()
else
  local home = t.file("home/.bashrc", "PS1='zoxide-\\W> '\n"):match("^(.*)/%.bashrc$")
  t.lua(string.format([[ ned.env.set("HOME", %q); ned.opt.terminal.shell = "bash" ]], home))
  prompt = "zoxide-maple shell>"
end

local function pick(name)
  t.keys "M-o"
  t.ok(t.api.wait_screen("\n" .. name .. " ", 10000), t.screen())
  t.type(name)
  t.keys "M-RET"
  t.settle()
end

local function dir()
  return t.lua [[ return (ned.buffer.current().dir:gsub("\\", "/"):gsub("/$", "")) ]]
end

local function wait_dir(want)
  for _ = 1, 500 do
    t.settle()
    if dir() == want then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  t.eq(dir(), want)
end

t.lua [[
  _G.other = ned.terminal.open { name = "other", placement = "hidden" }
  ned.opt.terminal.default_target = "other"
]]
pick("maple shell")
local name = t.lua [[
  _G.shell = ned.terminal.of(ned.buffer.current())
  return shell:buffer().name
]]
t.eq(t.lua [[ return #ned.terminal.list() ]], 2)
t.eq(dir(), root .. "/maple shell")
t.ok(t.term.wait_screen(name, prompt, 60000), t.term.screen(name))

pick("cobalt shell")
t.ok(t.term.wait_screen(name, t.windows and "cobalt shell>" or "zoxide-cobalt shell>", 20000), t.term.screen(name))
t.settle()
t.eq(t.lua [[ return ned.buffer.current().name ]], name)
wait_dir(root .. "/cobalt shell")
t.eq(t.lua [[ return #ned.terminal.list() ]], 2)

local line = t.windows and "ping -t 127.0.0.1" or "echo reading; cat"
t.lua(string.format([[ shell:send_text(%q) ]], line))
t.lua [[ shell:send_keys("RET") ]]
if t.windows then
  t.ok(t.term.wait_screen(name, "TTL=", 20000), t.term.screen(name))
else
  -- Early input would go to the shell's line editor before cat starts.
  t.ok(t.term.wait_screen(name, "\nreading", 10000), t.term.screen(name))
  t.lua [[ shell:send_text("still-reading") ]]
  t.lua [[ shell:send_keys("RET") ]]
  t.ok(t.term.wait_screen(name, "still-reading\nstill-reading", 10000), t.term.screen(name))
end
pick("umber shell")
t.ok(t.api.wait_screen("Terminal " .. name .. " is busy", 10000), t.screen())
t.eq(dir(), root .. "/cobalt shell")
t.eq(t.lua [[ return ned.buffer.current().name ]], name)
t.eq(t.lua [[ return #ned.terminal.list() ]], 2)
t.ok(not t.term.screen(name):find("umber shell", 1, true), t.term.screen(name))

t.lua [[ shell:send_keys("C-c") ]]
