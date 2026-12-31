-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- Installing a language builds its grammar from the configured source and supports cancellation.

local t = ned.test
t.area_keys()

-- Share the source repositories but build in a fresh data directory so every run compiles.
local root = t.root()
local made = t.ext("proc", "run", "sh", root .. "/tests/scenarios/packs/fixture.sh",
  root, root .. "/target/pack-scenarios", "clojure", "json")
t.eq(made.code, 0, made.stderr)
local sources = {}
for name, url, rev in made.stdout:gmatch("(%S+) (%S+) (%S+)") do
  sources[#sources + 1] = ("[%q] = { git = %q, rev = %q }"):format(name, url, rev)
end
t.config(([[
  ned.opt.language.auto_install = true
  ned.option.set("language.grammar_dir", ned.dirs.data .. "/grammars")
  ned.option.set("language.grammar_sources", { %s })
]]):format(table.concat(sources, ", ")))

-- Settling does not wait for build jobs.
local function wait_for(ready, what)
  for _ = 1, 1500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what)
end

local function messages(pattern)
  local n = 0
  for line in (t.buffer("Messages") or ""):gmatch("[^\n]+") do
    if line:find(pattern) then
      n = n + 1
    end
  end
  return n
end

local started = "^Fetching and building the Clojure grammar from .*language%.install_cancel.* stops it$"
local built = "^Built the Clojure grammar"
t.file("core.clj", "(defn greet [name]\n  (str \"Hello, \" name))\n")
t.open "core.clj"
t.settle()
t.eq(t.lua "return ned.mode.current()", "clojure")
wait_for(function()
  return messages(built) == 1
end, "the first visit's build")
t.eq(messages(started), 1, "the first visit fetched and built")
t.ok(t.lua 'return ned.language.get("clojure").grammar' ~= nil, "the grammar landed")
local restart = "^Built the Clojure grammar%. Restart ned to use the new build%.$"
t.eq(messages(restart), 0, "the first build is ready now")

t.record_screens()
t.keys "M-x language.install RET clojure RET"
t.settle()
t.eq(messages(started), 2, "the rebuild started")
wait_for(function()
  return messages(built) == 2
end, "the rebuild")
t.eq(messages(restart), t.windows and 1 or 0, "a locked library needs a restart")
t.ok(t.lua 'return ned.language.get("clojure").grammar' ~= nil, "the language keeps its grammar")
local progress, finished
for _, screen in ipairs(t.screens()) do
  if screen:find("Fetching and building the Clojure grammar", 1, true) then
    progress = true
  elseif progress and screen:find("Built the Clojure grammar", 1, true) then
    finished = screen
  end
end
t.ok(finished ~= nil, "the rebuild shows progress before its result")
t.eq(finished:find("Restart ned to use the new build.", 1, true) ~= nil, t.windows,
  "the restart advice appears with the result")

t.keys "M-x language.install RET json RET"
wait_for(function()
  return messages("^Built the JSON grammar") + messages("^Cannot install the JSON grammar") > 0
end, "the JSON source override")
t.eq(messages("^Built the JSON grammar"), 1, "the command built the configured JSON source")

t.keys "M-x language.install RET clojure RET"
t.settle()
t.eq(messages(started), 3, "the second rebuild started")
t.keys "M-x language.install_cancel RET"
t.settle()
t.eq(messages("^Stopped building the Clojure grammar$"), 1, "the cancel names what it stopped")
t.ok(t.lua 'return ned.language.get("clojure").grammar' ~= nil, "the old grammar stays")
t.keys "M-x language.install_cancel RET"
t.settle()
t.eq(messages("^No grammar is being built$"), 1, "nothing left to stop")

t.lua [[ ned.spawn(function() ned.buffer.get("core.clj"):kill() end) ]]
t.settle()
t.keys "M-x language.install RET clojure RET"
t.settle()
t.ok((t.echo() or ""):find("Fetching and building the Clojure grammar", 1, true), "the build's notice shows: " .. (t.echo() or ""))
t.lua [[
  local sources = ned.option.get("language.grammar_sources")
  sources.clojure = nil
  ned.option.set("language.grammar_sources", sources)
]]
wait_for(function() return #t.proc.jobs() == 0 end, "the build's end")
t.eq(t.echo() or "", "", "the build that ended takes its notice down")

t.config [[
  ned.command.define("test.install_rust", {
    doc = "Install the shipped Rust grammar.",
    run = function()
      local _, e = pcall(ned.command.run, "language.install", { "rust" })
      rust_error = e and e.message
    end,
  })
  ned.keymap.set("global", "<f6>", "test.install_rust")
]]
t.keys "<f6>"
t.settle()
t.eq(t.lua "return rust_error",
  "The Rust grammar ships with ned; set language.grammar_sources to build another")

t.config [[
  ned.command.define("test.install_cobol", {
    doc = "Install a pack that does not exist.",
    run = function()
      local _, e = pcall(ned.command.run, "language.install", { "cobol" })
      install_error = e and e.message
    end,
  })
  ned.keymap.set("global", "<f5>", "test.install_cobol")
]]
t.keys "<f5>"
t.settle()
t.eq(t.lua "return install_error", "No language pack cobol with a grammar to build")
