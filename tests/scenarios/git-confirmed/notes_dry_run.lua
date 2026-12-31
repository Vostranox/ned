-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("notes", "add", "-m", "Default")
r.git("notes", "--ref=other", "add", "-m", "Other")
local script = r.wrap [[
case " $* " in
  *" rev-parse --verify --quiet --end-of-options HEAD ")
    test -f "$0.armed" || exit 0
    mv "$0.armed" "$0.held"
    while test -f "$0.held"; do sleep .02; done ;;
esac
]]
r.open()
r.run "git.status_dwim"
r.idle()
t.keys "T - r"
r.idle()
t.type "refs/notes/other"
t.keys "RET - n C-x s C-q"
r.idle()
r.run "git.notes_remove"
r.shows "Remove notes"
t.file("wrapped-git.armed", "")
r.answer("Remove notes", "HEAD")
r.eventually(function() return r.read("../wrapped-git.held", r.top) end, "revision lookup started")
t.advance(250)
t.keys "l l"
r.eventually(function() return t.buffer("log: repo") end, "a second menu opened the log")
assert(os.remove(script .. ".held"))
r.idle()
t.eq(r.git("notes", "show"), "Default")
t.eq(r.git("notes", "--ref=other", "show"), "Other")
t.keys "$"
r.idle()
t.ok(t.buffer("process: repo"):find("notes --ref=refs/notes/other remove --dry-run", 1, true))
