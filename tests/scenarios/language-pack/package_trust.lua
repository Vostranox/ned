-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- Language packs sharing a grammar repository and revision need only one trust approval.

local t = ned.test
t.area_keys()

local root = t.root()
local made = t.ext("proc", "run", "sh", root .. "/tests/scenarios/packs/fixture.sh",
  root, root .. "/target/pack-scenarios", "clojure")
t.eq(made.code, 0, made.stderr)
local clojure
for name, url, rev in made.stdout:gmatch("(%S+) (%S+) (%S+)") do
  if name == "clojure" then
    clojure = { url = url, rev = rev }
  end
end
assert(clojure, "the clojure test grammar's repository")

local function wait_for(ready, what)
  for _ = 1, 1500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s"):format(what, t.buffer("Messages") or ""))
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

local function shows(text)
  return t.screen():gsub("%s", ""):find(text:gsub("%s", ""), 1, true) ~= nil
end

local function asks()
  return shows("Trust it?")
end

local function pack(name, grammar, revision)
  return t.file(("src/ned-langs/languages/%s/language.toml"):format(name), ([==[
display_name = %q
files = ["*.%s"]

[grammar]
git = %q
rev = %q
name = %q
symbol = "tree_sitter_clojure"

[mode]
name = %q
]==]):format(name:upper(), name, clojure.url, revision or clojure.rev, grammar, name))
end
local manifest = pack("x", "clojure_x")
pack("y", "clojure_y")
pack("z", "clojure_z", "another-revision")
t.file("src/ned-langs/lua/langs/init.lua", "return {}\n")
local dir = assert(manifest:match("^(.*)/languages/x/language%.toml$"))
for _, args in ipairs { { "init", "-q", "-b", "main" }, { "add", "." }, { "commit", "-q", "-m", "packs" } } do
  t.eq(t.git.git(dir, (table.unpack or unpack)(args)).code, 0)
end
t.config(([[
  ned.opt.language.auto_install = true
  ned.option.set("language.grammar_dir", ned.dirs.data .. "/grammars")
  ned.pkg.add { %q }
]]):format(dir))
wait_for(function()
  return t.lua "return ned.language.get('x') ~= nil and ned.language.get('y') ~= nil"
end, "the package's packs")

t.open(t.file("a.x", "(a)\n"))
wait_for(asks, "the trust question")
t.ok(shows("Trust it? (M-y or M-n)"), t.screen())
local question = ("Package langs's language pack x builds native code from %s at %s."):format(clojure.url, clojure.rev)
t.ok(shows(question), t.screen())
t.keys "M-n"
wait_for(function() return not asks() end, "the question closes")
t.eq(messages("^Cannot install the X grammar"), 0, "declining a visit is quiet")
t.eq(t.lua "return ned.mode.current()", "x", "the buffer keeps its mode")
t.eq(messages("^Built the X grammar"), 0, "no build without trust")

-- A rebuild can wait for a second picker even after the original file is hidden.
t.open(t.file("notes.txt", "plain\n"))
t.keys "M-x language.install RET x RET M-x"
t.settle()
t.ok(t.lua "return ned.picker.session() ~= nil", t.screen())
t.ok(not asks(), t.screen())
t.keys "C-g"
wait_for(asks, "the requested rebuild's question")
t.ok(shows("Trust it? (M-y or n)"), t.screen())
t.ok(shows(question), t.screen())
t.keys "M-y"
wait_for(function()
  return messages("^Built the X grammar") > 0
end, "the X grammar")

t.lua "ned.opt.language.auto_install = false"
t.open(t.file("c.z", "(c)\n"))
wait_for(asks, "a new revision needs its own approval")
t.ok(shows("another-revision"), t.screen())
t.keys "C-g"
t.settle()
t.open(t.file("b.y", "(b)\n"))
wait_for(function()
  return messages("^Built the Y grammar") > 0 or asks()
end, "the Y grammar")
t.ok(not asks(), "cancelling the other revision left the original approval intact")
t.eq(messages("^Built the Y grammar"), 1)

t.keys "M-x language.install RET z RET"
wait_for(asks, "an explicit retry can still ask about the cancelled revision")
t.ok(shows("another-revision"), t.screen())
t.keys "C-g"
t.settle()
