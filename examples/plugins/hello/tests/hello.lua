-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- From the package directory in a shell that exports `PWD`, run `ned-editor --test tests/hello.lua`.

local t = ned.test
t.scheme "ned-adv360"

local here = assert(os.getenv("PWD"), "run it from the package's directory")
local ok, err = t.config(([[ ned.pkg.add { "ned-hello", dir = %q, opts = { greeting = "Hi" } } ]]):format(here))
t.ok(ok, err)
t.settle()

t.file("notes.md", "# notes\nmore\n")
t.open "notes.md"
t.keys "C-S-h"
t.eq(t.echo(), "Hi, notes.md!", "the command, its key and the option")
t.lua [[ ned.option.set("hello.greeting", "Moin", { mode = "markdown" }) ]]
t.keys "M-x hello.greet RET"
t.eq(t.echo(), "Moin, notes.md!", "a mode's value beats the global one")

t.keys "M-x hello.mode RET"
t.ok(t.lua [[ for _, m in ipairs(ned.mode.minors()) do if m == "hello-mode" then return true end end ]],
  "the minor mode is on")
t.keys "S-<f8>"
t.eq(t.echo(), "Moin, notes.md!", "and its key works")
