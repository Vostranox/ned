-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Rewriting command names as handles preserves the bindings and the commands each key resolves to.

local t = ned.test
t.scheme "ned-adv360"

local dir = t.root() .. "/tests/scenarios/lua-cmd/keys/"

local function read(name)
  local file = assert(io.open(dir .. name, "rb"))
  local text = file:read("a")
  file:close()
  return text
end

-- Normalize map names so the two files can load side by side.
local function bindings(prefix, global)
  local shown = t.lua(([[
    local prefix, global = %q, %q
    local function show(binding)
      if type(binding) ~= "table" then
        return tostring(binding)
      end
      local parts = {}
      for key, value in pairs(binding) do
        local shown = tostring(value)
        if type(value) == "table" then
          local items = {}
          for i, item in ipairs(value) do
            items[i] = tostring(item)
          end
          shown = table.concat(items, ",")
        end
        parts[#parts + 1] = key .. "=" .. shown
      end
      table.sort(parts)
      return "{" .. table.concat(parts, " ") .. "}"
    end
    local seen = {}
    for _, map in ipairs { prefix .. "test", prefix .. "prefix" } do
      for _, row in ipairs(ned.keymap.describe(map)) do
        seen[#seen + 1] = map .. " " .. row.keys .. " " .. show(row.binding) .. " " .. row.class
      end
    end
    seen[#seen + 1] = "global " .. show(ned.keymap.get("global", global))
    table.sort(seen)
    return table.concat(seen, "\n")
  ]]):format(prefix, global))
  return (shown:gsub(prefix:gsub("%p", "%%%0"), "lua-cmd:"))
end

local ok, err = t.config(read("strings.lua"), "init.lua")
t.ok(ok, err)
local by_name = bindings("lua-cmd:", "C-c C-M-x")
t.ok(by_name:find("lua-cmd:test b {cmd=edit.kill_word prefix=-1} user", 1, true), by_name)
t.ok(by_name:find("lua-cmd:test g keymap lua-cmd:prefix user", 1, true), by_name)
t.ok(by_name:find("lua-cmd:prefix x undo.undo user", 1, true), by_name)
t.ok(by_name:find("global {cmd=edit.kill_word prefix=C-u}", 1, true), by_name)

local handles = read("handles.lua"):gsub("lua%-cmd:", "lua-cmd-handles:"):gsub("C%-c C%-M%-x", "C-c C-M-y")
ok, err = t.config(handles, "handles.lua")
t.ok(ok, err)
t.eq(bindings("lua-cmd-handles:", "C-c C-M-y"), by_name, "the handles bind every key as the names did")
