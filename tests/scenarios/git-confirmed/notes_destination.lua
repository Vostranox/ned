-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
t.scheme "emacs"
local script = r.wrap [[
case " $* " in
  *" branch --show-current "*)
    test -f "$0.armed" || exit 0
    mv "$0.armed" "$0.held"
    while test -f "$0.held"; do sleep .02; done ;;
esac
]]
for _, name in ipairs { "origin", "backup" } do
  local path = "../" .. name .. ".git"
  r.git("init", "--bare", "-q", path)
  r.git("remote", "add", name, path)
end
r.git("config", "branch.main.remote", "origin")
r.git("notes", "add", "-m", "Example")
r.open()
local function held()
  r.eventually(function() return r.read("../wrapped-git.held", r.top) end, "reading remote names")
  t.advance(500)
end

-- The second answer can arrive before Git returns the destination list.
r.run "git.push_notes"
r.shows "Push notes"
t.file(script .. ".armed", "")
t.keys "RET"
held()
t.type "backup"
assert(os.remove(script .. ".held"))
r.shows "Push refs/notes/commits to remote"
t.keys "RET"
r.idle()
local note = "refs/notes/commits"
t.eq(r.git("-C", "../origin.git", "for-each-ref", note), "")
t.eq(r.git("-C", "../backup.git", "rev-parse", note), r.git("rev-parse", note))
t.eq(t.buffer("README"), "readme\n")

-- Quit must restore input without waiting for the stalled helper to reply.
t.file(script .. ".armed", "")
r.run "git.fetch_elsewhere"
held()
t.keys "C-g"
t.type "free"
t.settle()
t.eq(t.buffer("README"), "freereadme\n")
t.ok(t.git.wait(5000), "quit stops the Git read")
assert(os.remove(script .. ".held"))
r.idle()
t.eq(t.lua "return ned.picker.session()", nil)
