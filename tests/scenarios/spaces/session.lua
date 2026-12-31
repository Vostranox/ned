-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Session restore preserves each space's layout and buffer membership before all files have loaded.
-- ext: proc

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.space.buffers = "own"; ned.opt.recent_files.exclude = {} ]]

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s"):format(what, t.buffer("Messages") or ""))
end
local function space()
  return t.lua "return ned.space.current().name"
end
local function count(what)
  return t.lua(("return #ned.%s.list()"):format(what))
end

local a = t.file("work/a.txt", "alpha\n")
local b = t.file("work/b.txt", "beta\n")
t.open(a)
t.keys "M-x space.new RET"
t.type "work"
t.keys "RET"
t.settle()
local pending = t.file("deep/pending.txt", "one\ntwo\n")
t.open(pending)
t.open(t.file("deep/plan.txt", "plan\n"))
t.open(b)
t.lua [[ ned.buffer.current().kind = "draft" ]]
t.keys "C-x 3"
t.keys "C-x t 2"
t.keys "M-x space.switch RET"
t.type "main"
t.keys "RET"
t.settle()
t.eq(space(), "main")

local captured = t.lua [[
  local s = ned.session.capture()
  local names = {}
  for _, sp in ipairs(s.spaces) do names[#names + 1] = sp.name .. ":" .. #sp.tabs end
  return { spaces = table.concat(names, " "), shown = s.frames[1].space }
]]
t.eq(captured.spaces, "main:1 work:2", "every space with its tabs")
t.eq(captured.shown, "main", "the frame's space")
t.keys "M-x session.save RET"
t.expect_echo "Session saved"

t.lua [[ ned.space.kill("work") ]]
t.lua [[ for _, n in ipairs { "a.txt", "b.txt", "plan.txt", "pending.txt" } do ned.spawn(function() ned.buffer.get(n):kill() end) end ]]
t.settle()
t.eq(#t.lua "return ned.space.list()", 1)

t.keys "M-x session.restore RET"
wait_for(function() return (t.buffer("Messages") or ""):find("Restored 2 spaces", 1, true) ~= nil end, "the restored spaces")
t.expect_echo_match "^%[ned%] Restored 2 spaces, 3 tabs, 5 buffers$"
t.eq(space(), "main", "the frame shows main again")
t.eq(t.lua "return ned.buffer.current().name", "a.txt")

t.ok(t.buffer("b.txt"):find("comes back from the session", 1, true))
t.keys "C-o"
t.settle()
t.ok(t.lua("return ned.picker.session().current"):match("/a%.txt$"), t.screen())
t.keys "RET"
t.settle()
t.eq(t.lua("return ned.buffer.current().path"), a)

t.lua [[ ned.buffer.get("b.txt").role = "tool" ]]
t.keys "M-x space.switch RET RET"
t.settle()
t.eq(space(), "work")
t.eq(count "tab", 2, "work's two tabs")
t.lua [[ ned.tab.select(1) ]]
t.eq(count "window", 2, "its first tab's two windows")
wait_for(function() return t.buffer("b.txt") == "beta\n" end, "b.txt made when its window showed it")
t.eq(t.lua("return ned.buffer.get('b.txt').kind"), "draft")
t.eq(t.lua("return ned.buffer.get('b.txt').role"), "tool")
t.ok(t.lua [[
  for _, n in ipairs(ned.space.current().buffers) do if n == "a.txt" then return false end end
  return true
]], "work holds its own buffers, not main's a.txt")

t.keys "C-/ M-x buffer.describe RET plan.txt RET"
t.settle()
local help = t.buffer("Help") or ""
t.ok(help:find("/deep/plan.txt", 1, true) and not help:match("size%s+%d"), help)
t.keys "q"
t.lua [[ origin = ned.window.current() ]]
t.keys "C-/ C-x C-b"
t.settle()
local function mark(name, command)
  local at = assert(t.buffer("Buffer List"):find(name, 1, true)) - 1
  t.lua(("ned.window.current():set_selections { %d }"):format(at))
  t.keys("M-x buffer_list." .. command .. " RET")
  t.settle()
end
mark("plan.txt", "mark_save")
mark("pending.txt", "mark_kill")
t.lua [[ listing = ned.window.current(); origin:select() ]]
t.keys "C-x b"
t.type(pending .. ":2")
t.keys "RET"
wait_for(function() return t.lua("return ned.buffer.current().path") == pending end, "the pending file")
t.eq(t.lua("return ned.window.current():selections()[1].head"), 4)
-- Killing the displayed file could visit plan.txt as its replacement.
t.lua [[ ned.window.current():set_buffer(ned.buffer.get("b.txt")); listing:select() ]]
t.keys "M-x buffer_list.execute RET"
t.settle()
t.eq(t.buffer("pending.txt"), nil)
t.ok(t.buffer("plan.txt"):find("comes back from the session", 1, true))
-- Quitting the list could visit plan.txt, and kill_matching skips the current buffer.
t.keys "M-x buffer.kill_matching RET Files RET deep/ RET"
t.settle()
t.eq(t.buffer("plan.txt"), nil)
