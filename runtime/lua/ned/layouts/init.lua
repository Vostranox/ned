-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Load, switch and reload key schemes.

local finish_layout, layout_definitions, apply_menus, scheme_option, without_leader, inherited_rows, shared_prefixes,
  slot_name, prefix_name, written_at, export_row, export_states, state_place, announce_scheme, check_switch, pending = ...
local layouts = {}

local SCHEME = "keys.scheme"
local LEADER, LEADER_STATES, LEADER_ALT = "keys.leader", "keys.leader_states", "keys.leader_alt"

-- Reuse this table because bindings compare by identity.
local LEADER_MAP = { keymap = "leader" }

local FIELDS = {
  inherits = true, doc = true, areas = true, replace = true, maps = true, menus = true, repeats = true, keymaps = true,
  initial_states = true, states = true, options = true, layers = true,
}

local active = nil

local watching = false

local restored = nil

local function sorted(t)
  local list = {}
  for key in pairs(t) do
    list[#list + 1] = key
  end
  table.sort(list)
  return list
end

local function declare_repeats(group, chunk)
  local rows = {}
  for keys, binding in pairs(group) do
    if keys ~= "timeout" then
      rows[keys] = binding
    end
  end
  return ned.keys.repeats(rows, { timeout = group.timeout, source = chunk })
end

local function same(a, b)
  if a == b then
    return true
  end
  for key, value in pairs(a) do
    if b[key] ~= value then
      return false
    end
  end
  for key in pairs(b) do
    if a[key] == nil then
      return false
    end
  end
  return true
end

local destination, resolve_maps

local function with_key(maps, origins, map, option)
  local leader = ned.option.get(option)
  local _, keys = ned.keymap.__first_chord(leader)
  map, keys = destination({}, maps, active.scheme.shared, map, keys, option)
  local bindings = without_leader(maps[map] or {}, keys)
  local from = {}
  for k, row in pairs(origins[map] or {}) do
    from[k] = row
  end
  bindings[keys] = LEADER_MAP
  -- A leader set by an option has no source row.
  from[keys] = option
  maps[map], origins[map] = bindings, from
end

local function with_leader(maps, origins)
  if maps.leader == nil then
    return maps, origins
  end
  local out, rows = {}, {}
  for map, bindings in pairs(maps) do
    out[map] = bindings
  end
  for map, from in pairs(origins) do
    rows[map] = from
  end
  for _, state in ipairs(ned.option.get(LEADER_STATES)) do
    with_key(out, rows, state_place(state), LEADER)
  end
  local alt = ned.option.get(LEADER_ALT)
  if alt ~= nil then
    with_key(out, rows, "global", LEADER_ALT)
    with_key(out, rows, "prompt", LEADER_ALT)
  end
  return out, rows
end

local function bind_active()
  local scheme = active.scheme
  if scheme.parts then resolve_maps(scheme) end
  local maps, sources = with_leader(scheme.maps, scheme.sources)
  local changed = not active.handle
  for map, bindings in pairs(maps) do
    changed = changed or not active.maps[map] or not same(active.maps[map], bindings)
  end
  for map in pairs(active.maps) do
    changed = changed or not maps[map]
  end
  if active.terminal then active.terminal:remove() end
  if changed then
    local opts = { source = active.scheme.chunk, sources = sources }
    active.handle = ned.keymap.set_maps(maps, active.handle, opts)
    active.maps = maps
  end
  if scheme.terminal then active.terminal = scheme.terminal(maps) end
end

local function set_options(scheme, set)
  local wanted = {}
  for _, name in ipairs(sorted(scheme.options or {})) do
    local current = ned.option.info(name, "global")
    if current.source.kind ~= "default" or current.value ~= scheme.options[name] then
      wanted[#wanted + 1] = name
    end
  end
  for _, name in ipairs(wanted) do
    set[name] = scheme_option(name, scheme.options[name])
  end
end

-- A user setting must survive a scheme change even if the values match.
local function reset_options(set)
  local failed = {}
  for _, name in ipairs(sorted(set or {})) do
    local ok, err = pcall(set[name])
    if not ok then
      failed[#failed + 1] = ("%s not reset (%s)"):format(name, tostring(err):match "^[^\n]*")
    end
  end
  return failed
end

local function deactivate()
  if active == nil then
    return nil
  end
  local failed = {}
  local function remove(handle)
    local ok, err = pcall(handle.remove, handle)
    if not ok then
      failed[#failed + 1] = tostring(err):match "^[^\n]*"
    end
  end
  for _, field in ipairs { "terminal", "handle", "states", "base", "declarations", "definitions" } do
    if active[field] then
      remove(active[field])
    end
  end
  for _, list in ipairs { active.layers, active.looks, active.menus, active.repeats } do
    for _, handle in ipairs(list) do
      remove(handle)
    end
  end
  for _, failure in ipairs(reset_options(active.options)) do
    failed[#failed + 1] = failure
  end
  active = nil
  return #failed > 0 and table.concat(failed, "; ") or nil
end

local shipped_areas = nil

local function areas()
  if shipped_areas == nil then
    shipped_areas = {}
    for _, area in ipairs(require "ned.keys.areas") do
      shipped_areas[area] = true
    end
  end
  return shipped_areas
end

local function check_areas(name, scheme)
  local function source()
    return scheme.area_source and written_at(scheme.area_source, "", "areas") or name
  end
  if type(scheme.areas) ~= "table" then
    error(('key scheme %s: areas is a list of key files: areas = { "dir", … }'):format(source()), 0)
  end
  for _, area in ipairs(scheme.areas) do
    if not areas()[area] then
      local why = "key scheme %s: areas: ned ships no key file %q (keys/areas.lua lists them)"
      error(why:format(source(), tostring(area)), 0)
    end
  end
end

local function build(scheme, name, names)
  active = {
    scheme = scheme, name = name, names = names or { [name] = true }, maps = {}, looks = {}, repeats = {}, layers = {},
    options = {}, menus = {},
  }
  if scheme.keymaps then
    local define
    active.definitions, define = layout_definitions(scheme.chunk)
    for _, map in ipairs(sorted(scheme.keymaps)) do
      define(map, scheme.keymaps[map])
    end
  end
  for _, state in ipairs(sorted(scheme.states or {})) do
    local look = { name = state }
    for field, value in pairs(scheme.states[state]) do
      look[field] = value
    end
    active.looks[#active.looks + 1] = ned.modal.state(look)
  end
  for _, name in ipairs(sorted(scheme.layers or {})) do
    local spec = scheme.layers[name]
    active.layers[#active.layers + 1] = ned.keymap.layer {
      name = name, map = spec.map, priority = spec.priority, state = spec.state, mode = spec.mode,
    }
  end
  active.base = ned.keymap.base_set {
    base = "core", keys = scheme.areas, replace = scheme.replace, source = scheme.replace_source or scheme.chunk,
  }
  set_options(scheme, active.options)
  bind_active()
  for _, layer in ipairs(scheme.menu_layers or {}) do
    active.menus[#active.menus + 1] = apply_menus(layer.menus, layer.chunk)
  end
  for _, group in ipairs(scheme.repeats or {}) do
    active.repeats[#active.repeats + 1] = declare_repeats(group.rows, group.chunk)
  end
  if scheme.initial_states then
    active.states = ned.modal.initial_state(scheme.initial_states, scheme.chunk)
  end
end

---@param scheme table
---@param name string
---@param names? table<string, boolean>
function layouts.activate(scheme, name, names)
  -- Check names before dropping the current bindings.
  check_areas(name, scheme)
  local previous = active
  local left = deactivate()
  local ok, err = pcall(build, scheme, name, names)
  local declarations = finish_layout(ok)
  if ok then
    active.declarations = declarations
    if left then
      ned.message("keys.scheme: %s left behind: %s", previous.name, left)
    end
    return
  end
  local also = {}
  -- Use false because ipairs stops at the first nil.
  for _, failure in ipairs { left or false, deactivate() or false } do
    if failure then
      also[#also + 1] = failure
    end
  end
  if previous then
    local rebuilt, why = pcall(build, previous.scheme, previous.name, previous.names)
    local again = finish_layout(rebuilt)
    if rebuilt then
      active.declarations = again
    else
      deactivate()
      also[#also + 1] = ("%s did not come back (%s)"):format(previous.name, tostring(why):match "^[^\n]*")
    end
  end
  if #also > 0 then
    err = ("%s; %s"):format(tostring(err):match "^[^\n]*", table.concat(also, "; "))
  end
  error(err, 0)
end

local function run_file(file)
  local chunk, err = file.compiled, nil
  if chunk == nil then
    chunk, err = load(file.source, file.chunk, "t")
  end
  if chunk == nil then
    error(err, 0)
  end
  local value = chunk()
  if type(value) ~= "table" then
    error(("%s: a key scheme's file returns a table, not %s"):format(file.chunk:sub(2), type(value)), 0)
  end
  return value
end

local function check_fields(name, fields)
  for field in pairs(fields) do
    if not FIELDS[field] then
      error(("key scheme %s: unknown field %s"):format(name, tostring(field)), 0)
    end
  end
  if fields.inherits ~= nil and type(fields.inherits) ~= "string" then
    error(("key scheme %s: inherits names a scheme"):format(name), 0)
  end
end

local function location(row, map, keys)
  if type(row) == "string" then return written_at(row, map, keys) end
  return written_at(row.chunk, row.map, row.keys)
end

local function put(own, map, keys, binding, origin)
  local into, files = own.maps[map] or {}, own.sources[map] or {}
  if into[keys] ~= nil then
    local why = "%s: %s %s is also bound in %s"
    error(why:format(location(origin), map, keys, location(files[keys], map, keys)), 0)
  end
  into[keys] = binding
  files[keys] = origin.map == map and origin.keys == keys and origin.chunk or origin
  own.maps[map], own.sources[map] = into, files
end

local function add_maps(own, maps, chunk)
  for map, rows in pairs(maps) do
    own.maps[map] = own.maps[map] or {}
    for keys, binding in pairs(rows) do
      local slot = slot_name(chunk, map, keys)
      local row = { chunk = chunk, map = map, keys = keys }
      put(own, map, slot, binding, row)
      if slot:find(" ", 1, true) and not slot:find("^<remap>") then
        own.paths[#own.paths + 1] = { origin = row, keys = slot, binding = binding }
      end
    end
  end
end

local function add_repeats(own, groups, chunk)
  for _, rows in ipairs(groups or {}) do
    own.repeats[#own.repeats + 1] = { rows = rows, chunk = chunk }
  end
end

local function read_own(name, files)
  local main = run_file(files[1])
  check_fields(name, main)
  local own = {}
  for field, value in pairs(main) do
    own[field] = value
  end
  own.maps, own.sources, own.chunk, own.paths = {}, {}, files[1].chunk, {}
  if main.areas ~= nil then own.area_source = own.chunk end
  if main.replace ~= nil then own.replace_source = own.chunk end
  own.menu_layers = main.menus and { { menus = main.menus, chunk = own.chunk } } or {}
  own.repeats = {}
  add_maps(own, main.maps or {}, files[1].chunk)
  add_repeats(own, main.repeats, files[1].chunk)
  for i = 2, #files do
    local file = files[i]
    if not areas()[file.area] then
      local why = "key scheme %s: %s is named after no area (keys/areas.lua lists them)"
      error(why:format(name, file.chunk:sub(2)), 0)
    end
    local maps = run_file(file)
    add_repeats(own, maps.repeats, file.chunk)
    maps.repeats = nil
    add_maps(own, maps, file.chunk)
  end
  return own
end

local function over(a, b)
  if a == nil or b == nil then
    return b or a
  end
  local out = {}
  for k, v in pairs(a) do
    out[k] = v
  end
  for k, v in pairs(b) do
    out[k] = v
  end
  return out
end

local function over_maps(parent, own)
  local out = over(parent, {})
  for map, rows in pairs(own) do
    out[map] = over(out[map], rows)
  end
  return out
end

-- Follow named prefixes before comparing a child's rows with the parent's.
-- Consume the opener each time, even if two names lead back to the same map.
function destination(parent, own, shared, map, keys, origin)
  for at in keys:gmatch("() ") do
    local prefix = keys:sub(1, at - 1)
    local row = own[map] and own[map][prefix]
    if row == nil and parent[map] then
      row = parent[map][prefix]
    end
    if row == nil then row = shared[map .. " " .. prefix] end
    local target, conditional = prefix_name(row)
    if target then
      if conditional then
        local why = "%s: %s %s opens %s conditionally; bind the key in %s"
        error(why:format(type(origin) == "string" and origin or location(origin), map, prefix, target, target), 0)
      end
      return destination(parent, own, shared, target, keys:sub(at + 1), origin)
    end
  end
  return map, keys
end

local function route(parent, own, shared)
  local moved = false
  for _, row in ipairs(own.paths) do
    row.place, row.rest = destination(parent, own.maps, shared, row.origin.map, row.keys, row.origin)
    moved = moved or row.rest ~= row.keys
  end
  if not moved then return end
  for _, row in ipairs(own.paths) do
    local map, keys = row.origin.map, row.keys
    if row.rest ~= keys then
      own.maps[map][keys], own.sources[map][keys] = nil, nil
      put(own, row.place, row.rest, row.binding, row.origin)
    end
  end
  -- Moving an opener can itself change the destination of another row.
  for _, row in ipairs(own.paths) do
    local place, rest = destination(parent, own.maps, shared, row.origin.map, row.keys, row.origin)
    if place ~= row.place or rest ~= row.rest then
      error(("%s: %s could bind in %s or %s; name the place directly"):format(
        location(row.origin), row.keys, row.place, place), 0)
    end
  end
  return true
end

local function keep_inherited(parent, own)
  for map, rows in pairs(own) do
    if parent[map] then parent[map] = inherited_rows(parent[map], rows) end
  end
end

-- The child's selection of shared files and alternate leader applies to the whole chain.
function resolve_maps(scheme)
  local selected, replaced, shared = {}, {}, {}
  for _, name in ipairs(scheme.areas) do selected[name] = true end
  for _, name in ipairs(scheme.replace or {}) do replaced[name] = true end
  for _, row in ipairs(shared_prefixes()) do
    local area, map, keys, target = row[1], row[2], row[3], row[4]
    if area == "core" or (selected[area] and not replaced[map]) then
      shared[map .. " " .. keys] = { keymap = target }
    end
  end
  if selected.terminal and ned.keymap.__terminal_leader then
    scheme.terminal = ned.keymap.__terminal_leader(shared, replaced)
  end
  scheme.shared = shared
  local maps, sources = {}, {}
  for _, own in ipairs(scheme.parts) do
    -- Removing a shorter inherited command can expose a shared opener.
    keep_inherited(maps, own.maps)
    if route(maps, own, shared) then keep_inherited(maps, own.maps) end
    maps = over_maps(maps, own.maps)
    sources = over_maps(sources, own.sources)
  end
  scheme.maps, scheme.sources, scheme.parts = maps, sources, nil
end

local function merged(parent, own)
  own.inherits = nil
  own.parts = parent and parent.parts or {}
  own.parts[#own.parts + 1] = { maps = own.maps, sources = own.sources, paths = own.paths }
  own.paths = nil
  if parent == nil then
    own.areas = own.areas or {}
    return own
  end
  local out = over(parent, own)
  for _, field in ipairs { "options", "keymaps", "initial_states", "states", "layers" } do
    out[field] = over(parent[field], own[field])
  end

  out.menu_layers = {}
  for _, from in ipairs { parent.menu_layers, own.menu_layers } do
    for _, layer in ipairs(from) do
      out.menu_layers[#out.menu_layers + 1] = layer
    end
  end
  -- Apply the parent first so the child's repeat groups win.
  out.repeats = {}
  for _, from in ipairs { parent.repeats, own.repeats } do
    for _, group in ipairs(from) do
      out.repeats[#out.repeats + 1] = group
    end
  end
  return out
end

-- Only an activation has a requested scheme to retry after a file repair.
local function read(name, shipped, names, reading, requested)
  local at = (shipped and "shipped " or "") .. name
  if reading[at] then
    error(("key scheme %s: inherits go round in a circle"):format(name), 0)
  end
  reading[at] = true
  names[name] = true
  local ok, files = pcall(ned.keys.scheme_files, name, { shipped = shipped })
  if not ok then
    if requested and files.kind == "io" and requested == ned.option.get(SCHEME) then
      pending.name, pending.names = requested, names
    end
    error(files, 0)
  end
  if files == nil then
    error(("no key scheme %s"):format(name), 0)
  end
  local own = read_own(name, files)
  local parent = nil
  if own.inherits ~= nil then
    -- A personal scheme can inherit the built-in scheme of the same name.
    local original = own.inherits == name
    if original and not files.user then
      error(("key scheme %s inherits itself"):format(name), 0)
    end
    parent = read(own.inherits, original, names, reading, requested)
  end
  return merged(parent, own)
end

---@param name string
---@param opts? { shipped?: boolean }
---@return table scheme, table<string, boolean> names
function layouts.load(name, opts)
  local names = {}
  local scheme = read(name, opts ~= nil and opts.shipped == true, names, {})
  resolve_maps(scheme)
  return scheme, names
end

-- The requested layout may need a parent that could not be read. Keep its sources through the
-- shipped fallback, until a successful selection replaces it.
local function apply(name, shipped)
  local names = {}
  local scheme = read(name, shipped, names, {}, name)
  layouts.activate(scheme, name, names)
  if pending.name and not shipped and name == ned.option.get(SCHEME) then
    pending.name, pending.names = nil, nil
  end
  return scheme
end

-- A layout may have been created or repaired outside ned. A later option assignment ends this retry.
local function retry_read(name, failure, kept)
  local rollback = ned.option.info(SCHEME, "global").source
  ned.message("Checking personal layout %s; select another layout to cancel", name)
  ned.spawn(function()
    ned.keys.refresh_schemes()
    -- Don't override a selection made during the refresh.
    if not same(rollback, ned.option.info(SCHEME, "global").source) then
      return
    end
    local ok, files = pcall(ned.keys.scheme_files, name)
    if not ok then
      ned.message("keys.scheme: cannot load %s (%s); keeping %s", name, tostring(files):match "^[^\n]*", kept)
    elseif not files then
      ned.message("%s", failure)
    else
      ned.message("Found personal layout %s", name)
      ned.option.set(SCHEME, name)
    end
  end, { name = "Read personal key schemes" })
end

local function switch(name, previous)
  if active and active.name == name then
    return
  end
  local ok, err = check_switch(name)
  if ok == nil then
    ok, err = pcall(layouts.use, name)
  end
  if ok then
    return
  end
  local kept = active and active.name or "none"
  local failure = ("keys.scheme: cannot load %s (%s); keeping %s"):format(name, tostring(err):match "^[^\n]*", kept)
  -- After a startup fallback, the active scheme can differ from the saved setting.
  local back = active and active.name or previous
  if back ~= nil then
    restored = back
    ned.option.set(SCHEME, back)
    local readable, files = pcall(ned.keys.scheme_files, name)
    if (readable and files == nil) or (not readable and files.kind == "io") then
      retry_read(name, failure, kept)
      return
    end
  end
  ned.message("%s", failure)
end

local function reapply(ev)
  local saved = ev.args and ev.args[1]
  if active == nil then
    return
  end
  local wanted = ned.option.get(SCHEME)
  local retry = (saved == wanted and wanted ~= active.name)
    or (pending.name == wanted and pending.names[saved])
  if not retry and not active.names[saved] then
    return
  end
  local name = retry and wanted or active.name
  local ok, err = pcall(apply, name, false)
  if ok then
    if retry then
      announce_scheme(name)
    end
    ned.message("keys.scheme: %s applied again", name)
  else
    local why = tostring(err):match "^[^\n]*"
    ned.message("keys.scheme: %s did not load (%s); keeping the keys in force", name, why)
  end
end

local function refresh()
  if active then
    bind_active()
  end
end

local function watch()
  if watching then
    return
  end
  watching = true
  for _, name in ipairs { LEADER, LEADER_STATES, LEADER_ALT } do
    ned.on("option.changed:" .. name, refresh)
  end
  ned.on("option.changed:" .. SCHEME, function(ev)
    local name = ned.option.get(SCHEME)
    -- Restoring the option after a failed switch also fires this event.
    if name == restored then
      restored = nil
      return
    end
    switch(name, ev.args and ev.args[2])
  end)
  ned.on("keys.saved", reapply)
end

---@param name string
---@param opts? { shipped?: boolean }
---@return table scheme
function layouts.use(name, opts)
  local scheme = apply(name, opts ~= nil and opts.shipped == true)
  watch()
  return scheme
end

---@return string|nil
function layouts.active()
  return active and active.name
end

---@param export? boolean
---@return table|nil
function layouts.active_fields(export)
  local scheme = active and active.scheme
  if not scheme then return nil end
  local fields = {
    initial_states = scheme.initial_states, states = scheme.states, options = scheme.options, layers = scheme.layers,
    areas = scheme.areas, replace = scheme.replace,
  }
  if not export then return fields end
  local initial, states = over(scheme.initial_states, {}), over(scheme.states, {})
  export_states(initial, states)
  if next(initial) then fields.initial_states = initial end
  if next(states) then fields.states = states end
  fields.options, fields.displaced = over(scheme.options, {}), {}
  for _, option in ipairs { LEADER, LEADER_STATES, LEADER_ALT, "keys.interrupt_keys" } do
    fields.options[option] = ned.option.get(option)
  end
  for map, rows in pairs(scheme.maps) do
    if rows ~= active.maps[map] then
      local under = {}
      for keys, binding in pairs(rows) do
        if active.maps[map][keys] ~= binding then under[keys] = export_row(binding) end
      end
      fields.displaced[map] = under
    end
  end
  return fields
end

return layouts
