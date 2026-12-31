-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- A failed grammar fetch reports once and leaves editing available without another automatic attempt.

local t = ned.test
t.area_keys()
t.config [[
  ned.opt.language.auto_install = true
  ned.keymap.set("global", "<f2>", "move.expression_forward")
  ned.keymap.set("global", "<f11>", "edit.comment_line")
  ned.keymap.set("global", "<f12>", "edit.indent_region")
  ned.option.set("language.grammar_dir", ned.dirs.data .. "/grammars")
  ned.option.set("language.grammar_sources", {
    clojure = { git = "file:///nonexistent/ned-test/tree-sitter-clojure", rev = "HEAD" },
  })
]]

local function messages(pattern)
  local n = 0
  for line in (t.buffer("Messages") or ""):gmatch("[^\n]+") do
    if line:find(pattern) then
      n = n + 1
    end
  end
  return n
end

local function text()
  return t.lua "local b = ned.buffer.current(); return b:text(0, b:len())"
end

-- The fetch runs as a job, which a settle does not wait for.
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

t.file("core.clj", "(defn greet\n[name]\n(str \"Hello, \" name))\n")
t.open "core.clj"
t.settle()
t.eq(t.lua "return ned.mode.current()", "clojure", "the mode, though the grammar is missing")
wait_for(function()
  return messages("^Cannot install the Clojure grammar") > 0
end, "the failed fetch")
t.eq(messages("^Cannot install the Clojure grammar: cannot fetch grammar clojure: .*M%-x language%.install"), 1,
  "one message naming the cause and language.install")
t.eq(t.lua 'return ned.language.get("clojure").grammar', nil, "no grammar")

t.lua "ned.view.current():set_selections({ { head = 0, mark = ned.buffer.current():len() } }, { region = 'active' })"
t.keys "<f12>"
t.settle()
t.eq(text(), "(defn greet\n  [name]\n  (str \"Hello, \" name))\n", "clojure-mode's defn body")
t.lua "ned.view.current():set_selections({ 0 })"
t.keys "<f2>"
t.eq(t.lua "return ned.view.current():selections()[1].head", #text() - 1, "one expression: the defn")
t.lua "ned.view.current():set_selections({ 12 })"
t.keys "<f11>"
t.settle()
t.eq(text(), "(defn greet\n  ;; [name]\n  (str \"Hello, \" name))\n", "`;;` on a line of its own")

t.file("other.clj", "(ns other)\n")
t.open "other.clj"
t.settle()
t.eq(t.lua "return ned.mode.current()", "clojure")
t.eq(messages("Fetching and building the Clojure grammar"), 1, "fetched once")
t.eq(messages("^Cannot install the Clojure grammar"), 1, "reported once")
