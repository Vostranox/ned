-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- The defaults buffer and TOML schema include registered package options.

local t = ned.test
t.area_keys()
t.config [[
  ned.option.define {
    name = "mine.greeting", type = ned.t.enum { "hello", "hi" }, default = "hello",
    doc = "How the package greets.",
  }
  ned.option.define { name = "mytop", type = ned.t.int, default = 3, doc = "A top-level option." }
  ned.option.define { name = "my package.count", type = ned.t.int, default = 5, doc = "Package count." }
]]
t.file("defaults settings.toml", "precious = 1\n")
t.open "defaults settings.toml"
t.settle()

local function defaults(form)
  t.keys "M-x"
  t.type "settings.defaults"
  t.keys "RET"
  t.type(form)
  t.keys "RET"
  t.settle()
  return t.lua "return ned.buffer.current():text()"
end

local toml = defaults "toml"
t.ok(toml:find('\n["my package"]\n', 1, true), "package names with spaces need quotes")
t.ok(toml:find("[ … ] in TOML", 1, true), "TOML lists use square brackets")
t.ok(toml:find("0 keeps all output", 1, true), "the byte limit explains zero")
local name = t.lua "return ned.buffer.current().name"
t.ok(name:find "^defaults settings%.toml." and t.lua "return ned.buffer.current().path" == nil,
  "named after the file, which holds the name: " .. name)
t.eq(toml:match "^[^\n]*", "#:schema ./settings.schema.json", "the schema is named first")
t.ok(toml:find("\n[font]\n", 1, true), "the options are under their tables")
t.ok(toml:find("\n# size = 10.5\n", 1, true), "font.size's default, commented out")
t.ok(toml:find("\n[mine]\n# How the package greets.\n# Values: one of \"hello\", \"hi\"\n# Scopes: global.\n# Example: greeting = \"hi\"\n# greeting = \"hello\"\n", 1, true),
  "a package's option, with its doc, values, scopes, example and default:\n" .. toml)
t.ok(toml:find("\n# Scopes: global, frame. A new frame takes its own from ned -c --set font.size=VALUE.\n", 1, true),
  "a frame option says how a frame sets it")
for line in toml:gmatch "[^\n]+" do
  t.ok(line:find "^#" or line:find "^%[", "nothing is set: " .. line)
end
t.eq(t.lua "return ned.buffer.current().read_only", true, "read-only")
local at = toml:find("\n# mytop = 3\n", 1, true)
t.ok(at and not toml:sub(1, at):find("\n%[[^\n]*%]\n"), "an option with no table comes before every table")
local file = t.lua [[
  for _, b in ipairs(ned.buffer.list()) do
    if b.path and b.path:find("defaults settings.toml", 1, true) then
      return { text = b:text(), modified = b.modified, current = b == ned.buffer.current() }
    end
  end
]]
t.eq(file.text, "precious = 1\n", "the visited file keeps its text")
t.eq(file.modified, false)
t.eq(file.current, false, "the defaults are in a buffer of their own")
t.eq(defaults "toml", toml, "a second run fills its buffer again")
t.eq(t.lua "return ned.buffer.current().name", name, "the same buffer")

local lua = defaults "lua"
t.eq(t.lua "return ned.buffer.current().name", "defaults init.lua")
t.ok(not toml:find("mode_map = ", 1, true), "keys.mode_map has no global value to set")
local scoped = lua:match('Example: (ned%.option%.set%("keys%.mode_map", [^\n]+)')
t.ok(scoped, "the Lua example sets keys.mode_map at an allowed scope")
t.lua(scoped)
local names = t.lua "return ned.option.list()"
for _, name in ipairs(names) do
  local plain = ("\n-- ned.opt.%s = "):format(name)
  local quoted = ("\n-- ned.option.set(%q, "):format(name)
  local unset = lua:find(("\n-- ned.opt.%s"):format(name), 1, true)
  t.ok(lua:find(plain, 1, true) or lua:find(quoted, 1, true) or unset, "every option is listed: " .. name)
end
for line in lua:gmatch "[^\n]+" do
  t.ok(line:find "^%-%- ", "nothing is set: " .. line)
end

local config = t.lua "return ned.dirs.config"
local f = assert(io.open(config .. "/settings.schema.json", "rb"), "the schema is written")
local schema = f:read "a"
f:close()

local function property(text, name)
  local _, after = text:find(('"%s": '):format(name), 1, true)
  return after and text:match("^%b{}", after + 1)
end
local function types_of(value)
  if value == "true" or value == "false" then
    return "boolean"
  elseif value:find '^"' then
    return "string"
  elseif value:find "^%-?%d+$" then
    return "integer"
  end
  return "number"
end
local function check(table_name, key, value)
  local tables = property(schema, "properties")
  local group = property(tables, table_name)
  if not group then
    return "unknown table " .. table_name
  end
  local spec = property(property(group, "properties"), key)
  if not spec then
    return "unknown key " .. key
  end
  local want = spec:match '"type": "(%a+)"'
  local got = types_of(value)
  if want and want ~= got and not (want == "number" and got == "integer") then
    return ("%s: %s, not %s"):format(key, got, want)
  end
  local enum = spec:match '"enum": (%b[])'
  if enum and not enum:find(value, 1, true) then
    return ("%s: %s is not one of %s"):format(key, value, enum)
  end
end
t.eq(check("font", "size", "13.5"), nil, "a valid size")
t.eq(check("mine", "greeting", '"hi"'), nil, "a package's option")
t.eq(check("ui", "line_numbers", '"absolute"'), nil)
local roman = check("ui", "line_numbers", '"roman"')
t.ok(roman and roman:find('^line_numbers: "roman" is not one of'), "a value no enumeration has: " .. tostring(roman))
t.eq(check("font", "sise", "13"), "unknown key sise", "a misspelt key")
t.eq(check("frame", "decorations", '"yes"'), "decorations: string, not boolean")
