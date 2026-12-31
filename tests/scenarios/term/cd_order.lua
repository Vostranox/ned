-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Changing a terminal's directory sends the command and Enter together so typing cannot split them.

local t = ned.test
t.area_keys()
if t.term.engine() ~= "ghostty" then
  print("term/cd_order: this build has no terminal engine")
  return
end
local file = t.file("keys", "")
local name = t.lua(([[
  return ned.terminal.open {
    cmd = %s, name = "rec",
  }:buffer().name
]]):format(t.source(t.recorder(file, "\\e]133;A\\a", "\\e]133;B\\a"))))
t.ok(t.term.wait_screen(name, "ready", 10000), "the recorder runs")
local destination = t.windows and "C:/tmp" or "/tmp"
t.lua(([[ ned.spawn(function() ned.terminal.list()[1]:cd(%q) end) ]]):format(destination))
t.term.type("x y")
local sent = (t.windows and [[Set-Location -LiteralPath C:\tmp]] or "cd /tmp") .. "\rxy"
t.eq(t.term.wait_bytes(file, sent, 10000), sent, "the line and its Enter, then the keys")

if not t.windows then
  return
end
local prompt = t.windows_user_shell()
local src = t.file("there/region.txt", "echo (hi)\necho two\n")
local dir = src:gsub("[/\\]region%.txt$", "")
local user = t.lua [[
  _G.user = ned.terminal.open { name = "u", placement = "hidden" }
  return user:buffer().name
]]
t.ok(t.term.wait_screen(user, prompt, 60000), "PowerShell prompts: " .. (t.term.screen(user) or ""))
t.lua(([[ ned.spawn(function() user:cd(%q) end) ]]):format(dir))
t.ok(t.term.wait_screen(user, "there>", 20000), "the user's shell went there: " .. (t.term.screen(user) or ""))
local function run_at(command, cwd)
  for _ = 1, 100 do
    t.lua(([[
      ned_test_ran = nil
      ned.spawn(function()
        local ok, err = pcall(function() return user:run(%q, { cwd = %q, timeout_ms = 20000 }) end)
        ned_test_ran = ok and "ran" or tostring(err)
      end)
    ]]):format(command, cwd))
    local said
    for _ = 1, 1000 do
      t.settle()
      said = t.lua "return ned_test_ran"
      if said then
        break
      end
      t.term.wait_screen(user, "\0never shown", 20)
    end
    if not said then
      error(command .. " never ended: " .. (t.term.screen(user) or ""))
    end
    if not said:find("is busy", 1, true) then
      return said
    end
    t.term.wait_screen(user, "\0never shown", 100)
  end
  error(command .. ": the shell stayed busy: " .. (t.term.screen(user) or ""))
end

t.eq(run_at("Write-Output ('ran' + '-missing')", dir .. "/no-such-dir"), "ran", "the line was typed")
t.ok(not (t.term.screen(user) or ""):find("\nran%-missing"),
  "nothing ran where the directory change failed: " .. (t.term.screen(user) or ""))
t.eq(run_at("Write-Output ('ran' + '-here')", dir), "ran", "the line was typed")
t.ok(t.term.wait_screen(user, "\nran-here", 20000), "it runs there: " .. (t.term.screen(user) or ""))

t.lua [[ ned.opt.terminal.shell = "cmd" ]]
-- Named targets belong to their launch project. Start this one beside the source.
local cmd = t.lua(([[
  _G.cmd = ned.terminal.open { name = "c", cwd = %q, placement = "hidden" }
  return cmd:buffer().name
]]):format(dir))
t.ok(t.term.wait_screen(cmd, ">", 30000), "cmd prompts: " .. (t.term.screen(cmd) or ""))
t.lua [[
  ned.opt.terminal.default_target = "c"
  ned.keymap.set("global", "<f6>", "select.buffer")
  ned.keymap.set("global", "<f7>", "terminal.send_region")
]]
t.lua [[
  for _, w in ipairs(ned.window.list()) do
    if not ned.terminal.of(w.buffer) then w:select() return end
  end
]]
t.open(src)
t.eq(t.lua "return ned.buffer.current().name", "region.txt")
t.ok(t.lua [[ return ned.terminal.target():buffer() == cmd:buffer() ]], "the hidden cmd receives the region")
t.lua [[ source_window = ned.window.current() ]]
t.keys "<f6> <f7>"
t.ok(t.term.wait_screen(cmd, "\n(hi)", 20000), "a `)` stays the line's: " .. (t.term.screen(cmd) or ""))
t.ok(t.term.wait_screen(cmd, "\ntwo", 20000), "and the next line runs: " .. (t.term.screen(cmd) or ""))
t.ok(t.lua [[ return ned.window.current() == source_window ]], "sending the region keeps focus")
t.ok(t.lua [[
  for _, w in ipairs(ned.window.list()) do
    if w.buffer == cmd:buffer() then return true end
  end
  return false
]], "sending the region reveals the receiving terminal")
