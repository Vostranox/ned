-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- An fd listing accepts multiple roots and patterns and can rerun a refined query.

local t = ned.test
t.area_keys()

local first = t.file("tree/src/main.rs", "fn main() {}\n")
local dir = first:match("^(.*)/src/main%.rs$")
t.file("tree/src/lib.rs", "")
t.file("tree/docs/main.md", "")
t.file("tree/target/debug/main.rs", "")
t.file("tree/.gitignore", "target/\n")
t.file("tree/.git/HEAD", "ref: refs/heads/main\n")

t.lua(([[ ned.dir.open(%q) ]]):format(dir))
t.settle()

t.keys "."
t.keys "RET"
-- Anchor patterns so no parent of the fixture can match.
t.type "main[^/]*$,rs$"
t.keys "RET"
t.settle()

t.eq(t.echo() or "", "", "the finished search takes its notice down")
local name = t.lua "return ned.view.current().buffer.name"
t.eq(name, "Fd: main[^/]*$,rs$", "the listing is named after the query")
local text = t.lua [[ local b = ned.view.current().buffer return b:text(0, b:len()) ]]
t.ok(text:find(" src/main%.rs\n"), "the match under src: " .. text)
t.ok(text:find(" target/debug/main%.rs\n"), "and the ignored one")
t.ok(not text:find("lib%.rs"), "lib.rs does not match main")
t.ok(not text:find("main%.md"), "main.md does not match rs")
t.ok(not text:find("HEAD"), ".git is left out")

t.keys "g"
t.keys "RET"
t.keys(string.rep("DEL ", #"main[^/]*$,rs$"))
t.type "debug(/[^/]*)?$ -t f"
t.keys "RET"
t.settle()
text = t.lua [[ local b = ned.view.current().buffer return b:text(0, b:len()) ]]
t.ok(text:find(" target/debug/main%.rs\n"), "the new query's file: " .. text)
t.ok(not text:find(" src/main%.rs\n"), "src/main.rs does not match debug")
t.ok(not text:find(" target/debug\n"), "-t f lists files only")

t.eq(t.lua "return ned.buffer.current().name", "Fd: debug(/[^/]*)?$ -t f")

t.keys "g RET"
t.keys(string.rep("DEL ", #"debug(/[^/]*)?$ -t f"))
t.type "-e rs -t f"
t.keys "RET"
t.settle()
text = t.lua "return ned.buffer.current():text()"
t.ok(text:find("src/lib.rs", 1, true) and not text:find("main.md", 1, true), text)

t.file("tree/other/src/lib.rs", "")
t.keys "g"
t.keys(string.rep("DEL ", #dir))
t.type(dir .. "/other/absent," .. dir .. "/other/src")
t.keys "RET"
t.keys(string.rep("DEL ", #"-e rs -t f"))
t.type "lib[.]rs$"
t.keys "RET"
t.settle()
local results = t.lua "return ned.buffer.current():text()"
t.ok(results:find("src/lib.rs", 1, true), results)
t.expect_messages("Search incomplete")
t.expect_messages("absent")

t.lua [[ ned.opt.dir.reuse_buffer = true ]]
local old = t.lua "return ned.buffer.current().id"
t.keys "^"
t.settle()
t.eq(t.lua "return ned.buffer.current().id", old)
t.eq(t.lua "return ned.buffer.current().kind", "dir")
