-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git
-- A failed submodule operation reports the original error even after lengthy output.

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-heavy/support/driver.lua")
h.status()
t.lua [[ ned.env.set("GIT_CONFIG_VALUE_0", "never") ]]
t.record_screens()
h.press "' a"
h.answer(h.root .. "/leaf.git")
h.shows("Add submodule at path")
h.answer()
h.shows("protocol.file.allow")
local log = h.log()
t.ok(log:find("submodule add failed", 1, true) and log:find("protocol.file.allow", 1, true), log)
t.eq(h.git("ls-files", "--", "leaf"), "")
t.lua [[ ned.env.set("GIT_CONFIG_VALUE_0", "always") ]]
h.clean()
t.ok(table.concat(t.screens(), "\n"):find("submodule add failed", 1, true))

-- A refusal can scroll out of the live log before Git reports the failed update.
local warnings = h.update_blob(("warning: skipping an entry\n"):rep(4000))
h.git("config", "submodule.parent.update", [=[!update() {
  git -c protocol.file.allow=never ls-remote ../.git
  git cat-file blob ]=] .. warnings .. [=[ >&2
  return 1
}; update]=])
h.press "M-<"
h.press "' - f U"
local status = t.buffer(h.name)
t.ok(#status < 4096 and status:find("GitError! transport 'file' not allowed", 1, true), status:sub(1, 256))
local closing = h.log():match("submodule update failed [^\n]+") or ""
t.ok(closing:find("transport 'file' not allowed", 1, true)
  and closing:find("protocol.file.allow", 1, true), closing)
