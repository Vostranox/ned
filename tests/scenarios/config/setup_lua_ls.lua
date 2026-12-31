-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Lua language server setup points to ned's API stubs and backs up existing settings.

local t = ned.test
t.area_keys()

local config = t.lua "return ned.dirs.config"
local function read(path)
  local f = io.open(path, "rb")
  if f == nil then
    return nil
  end
  local text = f:read("a")
  f:close()
  return text
end

local old = assert(io.open(config .. "/.luarc.json", "wb"))
old:write('{ "runtime.version": "LuaJIT" }\n')
old:close()

t.keys "M-x"
t.type "help.setup_lua_ls"
t.keys "RET"
t.settle()
local luarc = read(config .. "/.luarc.json")
t.ok(luarc ~= nil, "the settings are written")
local runtime = t.lua [[ return jit and "LuaJIT" or _VERSION ]]
t.ok(luarc:find(('"runtime.version": "%s"'):format(runtime), 1, true), "the backend's Lua: " .. luarc)
t.ok(luarc:find('"diagnostics.globals": ["ned"]', 1, true), luarc)
local library = luarc:match('"workspace.library": %["([^"]+)"')
t.ok(library and library:find("runtime/lua/meta$"), "the stubs of the source tree: " .. tostring(library))
t.ok(read(library .. "/ned.lua") ~= nil, "the library holds the stubs")
t.eq(read(config .. "/.luarc.json~"), '{ "runtime.version": "LuaJIT" }\n', "the old settings are kept")
t.expect_echo_match "lua%-language%-server reads ned's API"

local other = assert(io.open(config .. "/.luarc.json", "wb"))
other:write('{ "runtime.version": "Lua 5.3" }\n')
other:close()
t.keys "M-x"
t.type "help.setup_lua_ls"
t.keys "RET"
t.settle()
t.eq(read(config .. "/.luarc.json~"), '{ "runtime.version": "LuaJIT" }\n', "the first backup stays")
t.eq(read(config .. "/.luarc.json.~1~"), '{ "runtime.version": "Lua 5.3" }\n', "the second is numbered")
t.eq(read(config .. "/.luarc.json"), luarc, "the settings are written again")

local path = config .. "/.luarc.json"
assert(os.remove(path .. "~"))
local file = assert(io.open(path, "wb"))
file:write("old settings\n")
file:close()
t.symlink(path, path .. "~")
t.keys "M-x help.setup_lua_ls RET"
t.settle()
t.eq(read(path), luarc)
t.eq(read(path .. ".~2~"), "old settings\n", "the backup survives the save")
