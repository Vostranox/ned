-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A package whose manifest's API range excludes the running ned (`ned = ">=9"`) is refused with its
-- reason before any of its code runs.

local t = ned.test
t.scheme "ned-adv360"

local config = t.lua "return ned.dirs.config"
t.file("far/ned-plugin.toml", 'name = "far"\nned = ">=9"\n')
local main = t.file("far/lua/far/init.lua", 'ned.command.define("far.hello", { doc = "x", run = function() end })\n')
local dir = main:match("^(.*)/lua/far/init%.lua$")

local ok, err = t.config(([[ ned.pkg.add { "far", dir = %q } ]]):format(dir))
t.ok(ok, err)
t.settle()
t.eq(t.lua "return ned.pkg.get('far').state", "failed")
t.eq(t.lua "return ned.pkg.get('far').error", "far needs the ned API >=9, and this ned has API 1.0")
t.eq(t.lua "return ned.command.describe('far.hello')", nil, "none of its code ran")
t.ok(t.buffer("Messages"):find("package far refused: far needs the ned API >=9", 1, true), "the reason is logged")
t.ok(config, "the configuration directory")

t.keys "M-x pkg.status RET"
local status = t.buffer("ned-packages: status")
t.ok(status:find("\nfar%s+failed") and status:find("far needs the ned API >=9", 1, true), status)
