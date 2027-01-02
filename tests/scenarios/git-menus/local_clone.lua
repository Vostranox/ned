-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: git

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
local source = h.dir .. "/../origin.git"
local copy = h.dir .. "/../copy"
local function clone_to(from, dest, kind, name)
  h.press(kind or "p")
  for _, path in ipairs { from, dest } do
    h.press "<home> C-k"
    h.answer(path)
  end
  h.eventually(function() return t.screen():find("remote.pushDefault", 1, true) end, "the push remote prompt")
  h.press "n"
  h.eventually(function()
    return t.lua("return ned.buffer.current().name") == (name or dest:match("[^/]+$"))
  end, "the clone opens")
end
h.status()
h.press "C"
h.press "s"
clone_to(source, copy)
t.eq(h.git("-C", copy, "rev-list", "--count", "HEAD"), "1")
t.eq(h.git("-C", copy, "symbolic-ref", "refs/remotes/origin/HEAD"), "refs/remotes/origin/main")

t.lua [[
  require("ned.git.menus")["git.clone"].detail = 7
  ned.env.set("GIT_ALLOW_PROTOCOL", "file")
]]
h.git("-c", "protocol.file.allow=always", "submodule", "add", "-q", source, "lib")
h.git("commit", "-qm", "Add library")
local sparse = h.dir .. "/../sparse"
h.press "C - S - o"
h.answer("-hidden")
h.press ">"
clone_to(h.dir, sparse)
t.eq(h.git("-C", sparse, "remote"), "-hidden")
t.eq(h.git("-C", sparse, "config", "core.sparseCheckout"), "true")
t.eq(h.git("-C", sparse .. "/lib", "rev-parse", "HEAD"), h.git("rev-parse", "HEAD:lib"))

-- A literal %20 and a space name different repositories. The clone inherits
-- the original directory name when the chosen destination is nonempty.
local parent = h.dir .. "/.."
local literal = parent .. "/repo%20copy.git"
h.git("clone", "--bare", "-q", source, literal)
h.git("clone", "--bare", "-q", source, parent .. "/repo copy.git")
h.git("-C", literal, "tag", "intended")
h.press "M-x git.clone_regular RET"
clone_to(literal, copy, "l", "repo%20copy")
t.eq(h.git("-C", copy .. "/repo%20copy", "tag", "-l", "intended"), "intended")
