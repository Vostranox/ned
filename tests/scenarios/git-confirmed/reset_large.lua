-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("config", "core.autocrlf", "true")
local asset = assert(io.open(r.dir .. "/asset.bin", "wb"))
local block = ("\0"):rep(1024 * 1024)
for _ = 1, 65 do
  assert(asset:write(block))
end
asset:close()
r.commit("Asset")
r.write("asset.bin", "\0edited")
r.open()
r.run "git.reset_hard"
r.answer("Hard reset main to", "HEAD")
r.shows '"asset.bin"'
t.keys "n"
r.idle()
t.eq(r.read("asset.bin"), "\0edited")
