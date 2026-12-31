-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A focused question takes precedence over an active search or replacement keymap.

local t = ned.test
t.scheme "ned-adv360"
t.file("a.txt", "alpha beta gamma\nalpha again\nfoo one\nfoo two\n")
t.open "a.txt"

local function point()
  return t.lua "return ned.view.current():selections()[1].head"
end

local function ask(question)
  t.lua(([[ answer = nil; ned.spawn(function() answer = ned.prompt.yes_no(%q) end) ]]):format(question))
  t.settle()
  t.ok(t.screen():find(question, 1, true), "the question shows: " .. question)
end

t.keys "C-s a l"
t.settle()
t.eq(point(), 2, "isearching for al")
ask "Proceed?"
t.keys "y"
t.settle()
t.eq(t.lua "return answer", true, "y answered the question")
t.eq(t.lua "return ned.view.current().role", "window", "the question closed")
t.keys "p"
t.settle()
t.eq(point(), 3, "the search goes on: alp")
t.keys "RET"
t.settle()

t.lua "ned.view.current():set_selections({0})"
t.keys "C-s a l"
t.settle()
ask "Again?"
t.keys "C-g"
t.settle()
t.eq(t.lua "return answer", nil, "C-g dismissed the question")
t.keys "C-s"
t.settle()
t.eq(point(), 19, "the search goes on to the next al")
t.keys "RET"
t.settle()

t.lua "ned.view.current():set_selections({0})"
t.keys "M-%"
t.type "foo"
t.keys "RET"
t.type "bar"
t.keys "RET"
t.settle()
ask "Delete the whole project?"
t.keys "n"
t.settle()
t.eq(t.lua "return answer", false, "n answered the question")
t.ok(not t.buffer("a.txt"):find("bar", 1, true), "and replaced nothing")
t.keys "y"
t.settle()
t.ok(t.buffer("a.txt"):find("bar one", 1, true), "query-replace takes y again once the question closed")
t.keys "q"
t.settle()
