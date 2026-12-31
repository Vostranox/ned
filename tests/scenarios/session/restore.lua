-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Restoring a session rebuilds layouts and plugin buffers even if a saved file is missing.
-- ext: proc

local t = ned.test
t.scheme "ned-adv360"

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s\n%s"):format(what, t.buffer("Messages") or "", t.buffer("ned-packages") or ""))
end

t.config [[
  ned.mode.define_major("notes-panel", { parent = "page" })
  local function panel(title, items)
    local b = ned.buffer.create { name = title }
    b:insert(0, ("%d notes\n"):format(items))
    b:set_mode("notes-panel")
    return b
  end
  ned.session.recipe("notes-panel", {
    save = function(buf) return { title = buf.name, items = 3 } end,
    restore = function(data)
      if _G.deny_panel then error("panel unavailable") end
      return ned.buffer.get(data.title) or panel(data.title, data.items)
    end,
  })
  ned.commands_panel = panel
]]
t.eq(t.lua [[ local k = ned.session.recipes() table.sort(k) return table.concat(k, " ") ]],
  "agent compile dir file live notes-panel scratch terminal", "the feature recipes and the plugin's")

local a = t.file("work/a.txt", "alpha\n")
local b = t.file("work/b.txt", "beta\n")
t.open(a)
t.lua [[ ned.window.current():split("right") ]]
t.open(b)
t.lua [[ ned.tab.new { name = "notes", buffer = ned.commands_panel("notes", 3) } ]]
t.lua [[ ned.tab.select(1) ]]

local captured = t.lua [[
  local s = ned.session.capture()
  local kinds = {}
  for _, b in ipairs(s.buffers) do kinds[b.name] = b.kind end
  local panel
  for _, b in ipairs(s.buffers) do if b.kind == "notes-panel" then panel = b.data end end
  return { tabs = #s.frames[1].tabs, a = kinds["a.txt"], b = kinds["b.txt"], items = panel and panel.items,
           second = s.frames[1].tabs[2].name, selected = s.frames[1].selected_tab }
]]
t.eq(captured.tabs, 2)
t.eq(captured.a, "file")
t.eq(captured.b, "file")
t.eq(captured.items, 3, "the Lua recipe's data")
t.eq(captured.second, "notes")
t.eq(captured.selected, 0)

t.keys "M-x session.save RET"
t.expect_echo "Session saved"

t.lua [[ ned.tab.close_others() ]]
t.keys "C-x 1"
t.lua [[ for _, n in ipairs { "a.txt", "b.txt", "notes" } do ned.spawn(function() ned.buffer.get(n):kill() end) end ]]
t.settle()
t.proc.run("rm", b)
t.eq(t.lua [[ return #ned.tab.list() ]], 1)

t.keys "M-x session.restore RET"
wait_for(function() return (t.buffer("Messages") or ""):find("Restored 2 tabs", 1, true) ~= nil end, "the restored tabs")
t.expect_echo_match "^%[ned%] Restored 2 tabs, 4 buffers$"
t.eq(t.lua [[ return ned.tab.current().index ]], 1, "the selected tab")
t.eq(t.lua [[ return #ned.window.list() ]], 2, "its two windows")
t.ok(t.buffer("a.txt") == "alpha\n", "the file came back")
t.eq(t.buffer("b.txt"), "", "a file no longer on disk comes back as a new file's buffer")
t.ok(t.buffer("notes"):find("^This notes%-panel buffer comes back from the session when a window shows it"),
  "the hidden tab's panel waits")

t.lua [[ _G.deny_panel = true; ned.tab.select("notes") ]]
wait_for(function()
  return (t.buffer("notes") or ""):find("M-x session.retry_restore tries again.", 1, true) ~= nil
end, "the failed recipe and its retry action")
t.ok(t.buffer("notes"):find("panel unavailable", 1, true))
t.lua [[ ned.keymap.set("global", "<f6>", "session.retry_restore") ]]
t.keys "M-x session.retry_restore RET"
wait_for(function()
  return (t.buffer("notes") or ""):find("<f6> tries again.", 1, true) ~= nil
end, "the failed retry shows its current binding")
t.lua [[ _G.deny_panel = false ]]
t.keys "<f6>"
wait_for(function() return t.buffer("notes") == "3 notes\n" end, "the panel made by its recipe")
t.eq(t.lua [[ return ned.buffer.current().name ]], "notes", "its window shows it")
t.ok(not (t.buffer("Messages") or ""):find("Restored notes", 1, true))
