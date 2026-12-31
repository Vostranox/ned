-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Makefile recipes keep literal tabs regardless of the configured display width.

local t = ned.test
t.area_keys()
t.file("Makefile", "exe: main.c\n")
t.file("a.c", "int x;\n")
t.file("a.el", "(setq x 1)\n")

local function text()
  return t.lua "return ned.buffer.current():text()"
end

local function at_end()
  t.lua "local b = ned.buffer.current() ned.view.current():set_selections({ #b:text() })"
end

local function scope(name)
  return t.lua(("return ned.option.info(%q).scope"):format(name))
end

t.open "Makefile"
t.settle()
t.eq(t.lua "return ned.buffer.current().mode", "makefile")
t.eq(t.lua "return ned.opt.indent.tabs", true, "a Makefile indents with tabs")
t.eq(scope "indent.tabs", "mode", "its mode's")
t.eq(t.lua "return ned.opt.editing.tab_width", 4, "a tab is 4 columns wide")
t.eq(scope "editing.tab_width", "default", "the default, not the mode's")

at_end()
t.keys "TAB"
t.eq(text(), "exe: main.c\n\t", "TAB inserts a tab")
t.type "gcc main.c -o exe"
t.settle()
t.ok(t.screen():find(" »   gcc·main.c", 1, true), "shown 4 columns wide:\n" .. t.screen())
t.keys "RET"
t.eq(text(), "exe: main.c\n\tgcc main.c -o exe\n\t", "the new line keeps the recipe's tab")
t.keys "C-a"
t.lua "local b = ned.buffer.current() b:delete(#b:text() - 1, #b:text())"
at_end()
t.type "CC"
t.keys "TAB"
t.type "= gcc"
t.eq(text(), "exe: main.c\n\tgcc main.c -o exe\nCC\t= gcc", "TAB inserts a tab at point")
t.keys "C-x h"
t.keys "M-u"
t.eq(text(), "exe: main.c\n\tgcc main.c -o exe\nCC\t= gcc", "indenting the buffer leaves the lines alone")

t.lua "ned.opt.editing.tab_width = 2"
t.settle()
t.eq(t.lua "return ned.opt.editing.tab_width", 2, "the user's width in the Makefile")
t.ok(t.screen():find(" » gcc·main.c", 1, true), "shown 2 columns wide:\n" .. t.screen())
t.open "a.c"
t.settle()
t.eq(t.lua "return ned.opt.editing.tab_width", 2, "and in C")
t.eq(scope "editing.tab_width", "global", "the user's global value")
t.eq(scope "indent.width", "default", "C's steps of 4 are the default's")
t.open "a.el"
t.settle()
t.eq(t.lua "return ned.opt.indent.width", 2, "Emacs Lisp's steps of 2")
t.eq(scope "indent.width", "mode", "its mode's")
