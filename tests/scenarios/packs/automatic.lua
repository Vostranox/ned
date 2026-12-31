-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- A visible pack can bring its declared dependencies with it in automatic mode.
local t = ned.test
t.area_keys()
t.resize(180, 30)
local root = t.root()
local made = t.proc.run("sh", root .. "/tests/scenarios/packs/fixture.sh",
  root, root .. "/target/pack-scenarios", "clojure", "batch", "commonlisp")
t.eq(made.code, 0, made.stderr)
local sources = {}
for name, url, rev in made.stdout:gmatch("(%S+) (%S+) (%S+)") do
  sources[name] = { url = url, rev = rev }
end

local manifest = t.file("packs/hostlang/language.toml", ([[
display_name = "Host"
files = ["*.hostlang"]
[grammar]
git = %q
rev = %q
symbol = "tree_sitter_batch"
injects = ["embedded"]
]]):format(sources.batch.url, sources.batch.rev))
t.file("packs/embedded/language.toml", ([[
display_name = "Embedded"
files = []
[grammar]
git = %q
rev = %q
symbol = "tree_sitter_commonlisp"
injects = ["hostlang"]
]]):format(sources.commonlisp.url, sources.commonlisp.rev))

local gate = t.file("git-gate", [[
case " $* " in
  *" fetch "*)
    echo "$*" >> "$0.fetches"
    while test -f "$0.hold"; do sleep .02; done ;;
esac
]])
local program = t.proc.script(gate, "before_git")
assert(t.config(([[
  ned.opt.language.grammar_dir = ned.dirs.data .. "/grammars"
  ned.opt.language.grammar_sources = { clojure = { git = %q, rev = %q } }
  ned.opt.language.packs_dir = %q
  ned.opt.git.program = %q
  ned.opt.language.auto_install = true
]]):format(sources.clojure.url, sources.clojure.rev, manifest:match("^(.*)/hostlang/"), program)))

local function wait_for(ready, what)
  for _ = 1, 1500 do
    t.settle()
    if ready() then return end
    t.proc.run("sleep", "0.02")
  end
  error("waiting for " .. what .. "\n" .. (t.buffer("Messages") or "") .. "\n" .. t.screen())
end

local function built(name)
  return t.lua(("return ned.language.get(%q).grammar ~= nil"):format(name))
end

-- Hold an explicit rebuild until the visit has completed its tool check.
t.file(gate .. ".hold", "")
t.keys "M-x language.install RET clojure RET"
wait_for(function()
  return t.proc.run("test", "-f", gate .. ".fetches").code == 0
end, "the first fetch")
local host = t.file("one.hostlang", "echo one\n")
t.open(host)
t.settle()
t.eq(t.lua "return ned.mode.current()", "hostlang")
t.lua "ned.opt.language.auto_install = false"
assert(os.remove(gate .. ".hold"))
wait_for(function() return t.screen():find("Install the Host grammar", 1, true) end, "the delayed offer")
t.ok(not t.proc.run("cat", gate .. ".fetches").stdout:find(sources.batch.rev, 1, true),
  "the queued automatic fetch lost permission")
t.keys "M-y"
wait_for(function() return built("hostlang") end, "the approved host")
t.ok(not built("embedded"), "approving one repository does not approve another")

t.open(t.file("notes.txt", "plain\n"))
t.lua "ned.opt.language.auto_install = true"
t.settle()
t.ok(not (t.buffer("Messages") or ""):find("building the Embedded grammar", 1, true), "hidden host")
t.open(host)
wait_for(function() return built("embedded") end, "the dependency without a major mode")
t.ok(not t.screen():find("Install the ", 1, true), t.screen())
local _, fetches = t.proc.run("cat", gate .. ".fetches").stdout:gsub(" fetch ", "")
t.eq(fetches, 3, "one fetch per grammar even with cyclic dependencies")
