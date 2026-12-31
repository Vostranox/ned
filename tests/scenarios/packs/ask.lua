-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- Only showing a file can turn a missing grammar into a question.
local t = ned.test
t.area_keys()
t.resize(180, 30)
t.eq(t.lua "return ned.opt.language.auto_install", false)

local root = t.root()
local made = t.proc.run("sh", root .. "/tests/scenarios/packs/fixture.sh",
  root, root .. "/target/pack-scenarios", "clojure", "batch", "commonlisp")
t.eq(made.code, 0, made.stderr)
local urls, sources = {}, {}
for name, url, rev in made.stdout:gmatch("(%S+) (%S+) (%S+)") do
  urls[name] = url
  sources[#sources + 1] = ("[%q] = { git = %q, rev = %q }"):format(name, url, rev)
end
assert(t.config(([[
  ned.keymap.set("global", "M-o", "window.other")
  ned.opt.language.grammar_dir = ned.dirs.data .. "/grammars"
  ned.opt.language.grammar_sources = { %s }
]]):format(table.concat(sources, ", "))))

local function shows(text)
  return t.screen():gsub("%s", ""):find(text:gsub("%s", ""), 1, true) ~= nil
end

local function messages()
  return t.buffer("Messages") or ""
end

local function quiet(language)
  t.settle()
  t.ok(not shows("Install the " .. language .. " grammar"), t.screen())
  t.ok(not messages():find("[Bb]uilding the " .. language .. " grammar"), messages())
end

local function installed(name)
  for _ = 1, 1500 do
    t.settle()
    t.ok(not shows("Install the "), t.screen())
    if t.lua(("return ned.language.get(%q).grammar ~= nil"):format(name)) then return end
    t.proc.run("sleep", "0.02")
  end
  error("missing " .. name .. " grammar\n" .. messages())
end

t.open(t.file("notes.md", "```clojure\n(def x 1)\n```\n"))
quiet("Clojure")
t.lua "ned.opt.language.auto_install = true"
quiet("Clojure")
t.eq(t.lua "return ned.language.get('clojure').grammar", nil)
local a = t.file("preview/a.clj", "(def a 1)\n")
local b = t.file("b.clj", "(def b 2)\n")
t.lua(([[
  ned.spawn(function()
    a = ned.buffer.visit(%q)
    b = ned.buffer.visit(%q)
  end)
]]):format(a, b))
quiet("Clojure")
t.eq(t.lua "return ned.syntax.state(b).blocked", "no grammar")

-- The directory pane borrows the real file buffer, including its file role.
t.lua(("ned.dir.open(%q)"):format(a:match("^(.*)/a%.clj$")))
t.settle()
t.keys "r"
quiet("Clojure")
t.ok(t.lua [[
  for _, v in ipairs(ned.window.list()) do
    if v.buffer.name == a.name then return true end
  end
  return false
]], "the preview shows the visited buffer\n" .. t.screen())
t.keys "r"
t.settle()
t.lua "view = ned.view.current()"
t.lua "ned.opt.language.auto_install = false"
t.keys "M-x"
t.lua "view:set_buffer(a)"
quiet("Clojure")
local question = "Install the Clojure grammar from " .. urls.clojure .. "? (M-y or M-n)"
t.keys "C-g C-s d"
quiet("Clojure")
t.keys "C-g C-x"
quiet("Clojure")
t.keys "C-g"
t.advance(500)
t.ok(shows(question), t.screen())
t.keys "n x"
t.eq(t.buffer("a.clj"), "nx(def a 1)\n", "early edits stay in the file")
t.advance(400)
t.ok(not shows(question), t.screen())
t.keys "DEL DEL"
t.advance(400)
t.ok(not shows(question), t.screen())
t.settle()
t.ok(shows(question), t.screen())
t.advance(800)
t.keys "n M-x"
quiet("Clojure")
t.eq(t.buffer("a.clj"), "n(def a 1)\n", "even after the pause a plain n edits the file")
t.ok(t.lua "return ned.picker.session() ~= nil", t.screen())
t.keys "C-g DEL"
t.lua [[ ned.kill.new("a") ned.kill.new("b") ]]
t.keys "C-y"
t.advance(1300)
quiet("Clojure")
t.eq(t.buffer("a.clj"), "b(def a 1)\n")
t.keys "M-y"
quiet("Clojure")
t.eq(t.buffer("a.clj"), "a(def a 1)\n", "cycling after a pause never approves an install")
t.keys "n"
t.settle()
t.ok(shows(question), t.screen())
t.advance(700)
t.keys "<backspace>"
t.eq(t.buffer("a.clj"), "a(def a 1)\n", "Backspace still edits after the question has rested")
t.settle()
t.ok(shows(question), t.screen())
t.advance(700)
t.keys "n"
t.eq(t.buffer("a.clj"), "an(def a 1)\n", "a late n still types")
t.keys "DEL DEL"
t.advance(500)
t.ok(shows(question), t.screen())
t.keys "M-y"
t.settle()
t.ok(shows(question), "a key typed before the rest cannot accept\n" .. t.screen())
t.keys "M-y"
installed("clojure")
for _, name in ipairs { "a", "b" } do
  t.eq(t.lua(("return ned.syntax.tree_at(%s, 1) ~= nil"):format(name)), true, name .. " reparsed")
end
local _, count = messages():gsub("Fetching and building the Clojure grammar", "")
t.eq(count, 1, "one install for both files")

-- Detach the definition and select the same pin again, with no git available.
t.lua [[
  ned.opt.git.program = "no-git-in-this-test"
  local sources = ned.option.get("language.grammar_sources")
  local rev = sources.clojure.rev
  sources.clojure.rev = "HEAD"
  ned.option.set("language.grammar_sources", sources)
  sources.clojure.rev = rev
  ned.option.set("language.grammar_sources", sources)
]]
t.settle()
t.eq(t.lua "return ned.syntax.tree_at(a, 1) ~= nil", true, "built grammar loads offline")
t.ok(not shows("Install the Clojure grammar"), t.screen())
t.lua "ned.opt.git.program = 'git'"

t.keys "C-x 2"
t.open(t.file("first.bat", "echo one\n"))
t.settle()
t.ok(shows("Install the Batch grammar from " .. urls.batch .. "?"), t.screen())
t.keys "M-n M-o"
quiet("Batch")
t.eq(t.lua "return ned.buffer.current().name", "a.clj")
t.keys "M-o"
quiet("Batch")
t.eq(t.lua "return ned.buffer.current().name", "first.bat")
t.keys "C-x 1"
t.open(t.file("next.bat", "echo two\n"))
quiet("Batch")
t.type "rem "
t.eq(t.buffer("next.bat"), "rem echo two\n")
t.keys "M-x help.describe_syntax RET"
t.settle()
local help = t.buffer("Help") or ""
t.ok(help:find("Grammar: not installed", 1, true) and help:find("language.install", 1, true), help)
t.keys "M-x language.install RET batch RET"
installed("batch")

t.open(t.file("one.lisp", "(defun one () 1)\n"))
t.settle()
local offer = "Install the Common Lisp grammar from " .. urls.commonlisp .. "?"
t.ok(shows(offer), t.screen())
t.lua [[ ned.modal.enter("insert", ned.buffer.get("one.lisp")) ]]
t.advance(700)
t.keys "n"
t.expect_text("one.lisp", "n(defun one () 1)\n")
t.settle()
t.ok(shows(offer), t.screen())
t.keys "ESC"
t.eq(t.lua [[ return ned.modal.current(ned.buffer.get("one.lisp")) ]], "normal")
t.settle()
t.ok(shows(offer), "leaving Insert did not decline the offer")
t.keys "C-g"
quiet("Common Lisp")
t.open(t.file("two.lisp", "(defun two () 2)\n"))
quiet("Common Lisp")
t.lua "ned.opt.language.auto_install = true"
installed("commonlisp")
