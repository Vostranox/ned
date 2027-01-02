-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Replace the tutorial module with the package, then reload the edited package.

local t = ned.test
t.scheme "ned-adv360"

local config = t.lua "return ned.dirs.config"
local original = t.file(config .. "/lua/hello/init.lua", "return { setup = function() end }")
local ok, err = t.config [[ require("hello").setup { greeting = "Hi" } ]]
t.ok(ok, err)

local dir = config .. "/pkgs/ned-hello"
t.copy_dir("examples/plugins/hello", dir)
assert(os.remove(original))
local init = [[ ned.pkg.add { "ned-hello", dir = %q, opts = { greeting = "Hi" } } ]]
t.file(config .. "/init.lua", init:format(dir))
t.keys "M-x settings.reload RET"
t.settle()
t.eq(t.lua "return ned.pkg.get('ned-hello').state", "loaded")
t.eq(t.lua "return ned.pkg.get('ned-hello').version", "0.1.0", "its manifest was read")

t.file("notes.md", "# notes\n")
t.open "notes.md"
t.keys "C-S-h"
t.eq(t.echo(), "Hi, notes.md!", "the package's command and key")
t.keys "M-x hello.mode RET"
t.ok(t.lua [[ for _, m in ipairs(ned.mode.minors()) do if m == "hello-mode" then return true end end ]],
  "its minor mode")

local file = dir .. "/lua/hello/init.lua"
local f = assert(io.open(file, "rb"))
local source = f:read("a")
f:close()
source = source:gsub('ned%.message%("%%s, %%s!"', 'ned.message("%%s, %%s, again!"')
source = source:gsub('"C%-S%-h", "hello%.greet"', '"<f9>", "hello.greet"')
f = assert(io.open(file, "wb"))
f:write(source)
f:close()

t.keys "M-x pkg.reload RET ned-hello RET"
t.settle()
t.eq(t.echo(), "Reloaded ned-hello")
t.keys "<f9>"
t.eq(t.echo(), "Hi, notes.md, again!", "the new command on its new key")
t.eq(t.lua [[ return ned.keymap.get("global", "C-S-h") ]], nil, "the old key went with the old unit")
t.eq(t.lua "return #ned.pkg.list()", 1)

t.keys "M-x settings.change RET hello.greeting RET <home> C-k Weekly RET"
t.settle()
for _, reload in ipairs { "pkg.reload RET ned-hello", "settings.reload" } do
  t.keys("M-x " .. reload .. " RET")
  t.settle()
  t.eq(t.lua "return ned.opt.hello.greeting", "Weekly", reload)
end
t.keys "M-x settings.save RET y"
t.settle()
t.expect_echo_match "^Saved 1 setting"

t.keys "M-x pkg.status RET"
local status = t.buffer("ned-packages: status")
t.ok(status:find("\nned%-hello%s+loaded%s+0%.1%.0%s+"), status)
t.ok(not status:find("No packages", 1, true), status)
