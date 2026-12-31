-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A lazy package loads in time to handle the event, key or mode that triggered it.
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
  error(("timed out waiting for %s\n%s"):format(what, t.buffer("Messages") or ""))
end

local function state(name)
  return t.lua(("local p = ned.pkg.info(%q) return p and p.state"):format(name))
end

local function package(name)
  return t.file(("pkgs/%s/lua/%s/init.lua"):format(name, name), "return {}\n"):match("^(.*)/lua/[^/]+/init%.lua$")
end

-- Both package loaders run after init.lua returns. Their maps can already have user keys.
local ok, err = t.config(([[
  ned.pkg.add { "file:%s", config = function() ned.mode.define_major("journal", { parent = "text" }) end }
  ned.pkg.add { "localtools", dir = %q, config = function()
    ned.keymap.global("<f6>", ned.keymap.define("localtools.map"))
  end }
  ned.keys.set("journal", "<f9>", function() ned.message("in journal") end)
  ned.keys.set("localtools.map", "s", function() ned.message("in localtools") end)
]]):format(package("journal"), package("localtools")))
t.ok(ok, err)
wait_for(function()
  return state("journal") == "loaded" and t.lua [[ return ned.pkg.get("localtools").state ]] == "loaded"
end, "both packages")
t.lua [[ ned.buffer.current():set_mode("journal") ]]
t.keys "<f9>"
t.expect_echo "in journal"
t.keys "<f6> s"
t.expect_echo "in localtools"
local log = t.buffer "Messages" or ""
t.ok(not log:find("unknown keymap ", 1, true), log)

t.config(([[
  ned.mode.define_major("notes", { parent = "page" })
  ned.modal.initial_state { ["greeter-panel"] = "insert" }
  ned.session.recipe("greeter-panel", {
    save = function() return { greeting = "hello" } end,
    restore = function() return ned.buffer.get("greetings") end,
  })
  ned.pkg.add {
    "file:%s", lazy = { events = { "buffer.pre_save" } },
    config = function()
      formats = 0
      ned.on("buffer.pre_save", function(ev)
        formats = formats + 1
        ev.buffer:insert(0, "-- formatted\n")
      end)
    end,
  }
  ned.pkg.add { "file:%s", lazy = { modes = { "notes" } }, config = function() notes_loaded = true end }
  ned.pkg.add {
    "file:%s", lazy = { keys = {
      { "global", "<f7>", "greeter.hi" },
      { "greeter.map", "h", "greeter.hi" },
      { "term-old", "<f7>", "greeter.hi" },
    } },
    config = function()
      ned.mode.define_major("greeter-panel", { parent = "page" })
      local map = ned.keymap.define("greeter.map")
      ned.keymap.set(map, "g", "greeter.hi")
      ned.keymap.global("<f8>", map)
      ned.command.define("greeter.hi", { doc = "Greets.", run = function() ned.message("hi from greeter") end })
    end,
  }
]]):format(package("fmt"), package("notes"), package("greeter")))
wait_for(function() return state("fmt") == "lazy" and state("greeter") == "lazy" end, "the lazy packages")
t.ok(not (t.buffer("Messages") or ""):find("unknown keymap ", 1, true), t.buffer("Messages"))

local file = t.file("work/a.txt", "alpha\n")
t.open(file)
t.lua [[ ned.buffer.current():insert(0, "x") ]]
t.keys "C-x C-s"
wait_for(function() return t.proc.run("cat", file).stdout == "-- formatted\nxalpha\n" end, "the formatted save")
t.eq(state("fmt"), "loaded")
t.eq(t.lua "return formats", 1, "the save that loaded it, once")
t.lua [[ ned.buffer.current():insert(0, "y") ]]
t.keys "C-x C-s"
wait_for(function() return t.lua "return formats" == 2 end, "the next save")
t.eq(t.proc.run("cat", file).stdout, "-- formatted\ny-- formatted\nxalpha\n", "each save formatted once")

t.eq(state("notes"), "lazy")
t.lua [[ ned.buffer.create { name = "n" }:set_mode("notes") ]]
wait_for(function() return state("notes") == "loaded" end, "the mode's package")
t.ok(t.lua "return notes_loaded", "its config ran")

t.keys "<f7>"
wait_for(function() return state("greeter") == "loaded" end, "the key's package")
t.expect_echo "hi from greeter"
t.eq(t.lua [[ return ned.keymap.lookup("<f8> g").cmd ]], "greeter.hi")
t.keys "<f8> h"
t.expect_echo "hi from greeter"
t.expect_messages "^%[ned%]%[warning%] package greeter %(keys%): unknown keymap term%-old$"
t.ok(not t.buffer("Messages"):find("unknown keymap greeter.map", 1, true), t.buffer("Messages"))
t.eq(t.lua [[
  local panel = ned.buffer.create { name = "greetings" }
  panel:set_mode("greeter-panel")
  assert(ned.modal.current(panel) == "insert")
  for _, b in ipairs(ned.session.capture().buffers) do
    if b.kind == "greeter-panel" then return b.data.greeting end
  end
]], "hello")

t.lua [[
  ned.mode.define_major("memo", { parent = "page" })
  ned.mode.define_major("journalmemo", { parent = "memo" })
  ned.mode.define_major("diary", { parent = "page" })
  ned.buffer.create { name = "m" }:set_mode("memo")
  ned.buffer.create { name = "child" }:set_mode("journalmemo")
  ned.buffer.create { name = "another" }:set_mode("diary")
]]
t.lua [[
  local child = ned.buffer.get("child")
  ned.mode.define_minor("manual", {})
  child:minor("manual", true)
  child.opt.editing.tab_width = 17
  ned.modal.enter("insert", child)
]]
t.lua(([[
  local child = ned.buffer.get("child")
  other_hooks = 0
  ned.on("mode.enabled", function() other_hooks = other_hooks + 1 end, {buffer=child})
  ned.pkg.add { "file:%s", lazy = { modes = { "memo", "diary" } }, config = function()
    memo_loaded = true
    activated = {}
    ned.on("mode.enabled", function(ev) activated[ev.mode] = true end)
  end }
]]):format(package("memo")))
wait_for(function() return state("memo") == "loaded" end, "the package of a mode a buffer is in")
t.ok(t.lua "return memo_loaded", "its config ran")
wait_for(function()
  return t.lua "return activated.memo and activated.journalmemo and activated.diary"
end, "all matching modes were activated")
t.eq(t.lua [[ return ned.mode.current(ned.buffer.get("child")) ]], "journalmemo")
t.eq(t.lua [[ return ned.buffer.get("child").opt.editing.tab_width ]], 17)
t.ok(t.lua [[ return table.concat(ned.buffer.get("child").minors, ","):find("manual") ~= nil ]])
t.eq(t.lua [[ return ned.modal.current(ned.buffer.get("child")) ]], "insert")
t.eq(t.lua [[ return other_hooks ]], 0, "existing mode hooks are not replayed")
