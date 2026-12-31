-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Checkout restores from the chosen commit and overwrites only the file versions the question covered.
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("tag", "target")
local head = r.commit("New version", { README = "second\n" })
r.wrap([[
case " $* " in
  *" restore --source "*) if test -f "$0.armed"; then git tag -f target HEAD; fi ;;
esac
]])
r.open()
local function ask()
  r.run "git.file_checkout"
  r.answer("Checkout file", "")
  r.answer("Checkout README from revision", "target")
  r.shows "discarding uncommitted changes"
end
r.write("README", "staged\n")
r.git("add", "README")
r.write("README", "working copy\n")
ask()
r.write("README", "changed again\n")
t.keys "y"
r.echoes "README changed since it was shown: nothing was checked out"
r.idle()
t.eq(r.read "README", "changed again\n")
t.eq(r.git("show", ":README"), "staged")

-- A different staged blob can leave the file on disk and both status letters alone.
ask()
r.write("later", "staged later\n", r.top)
r.git("update-index", "--cacheinfo", "100644," .. r.git("hash-object", "-w", "../later") .. ",README")
t.keys "y"
r.echoes "README changed since it was shown: nothing was checked out"
r.idle()
t.eq(r.git("show", ":README"), "staged later")
t.eq(r.read "README", "changed again\n")

ask()
r.git("tag", "-f", "target", head)
t.keys "y"
r.echoes "target changed meanwhile"
r.idle()
t.eq(r.read "README", "changed again\n")
r.git("tag", "-f", "target", "HEAD^")

ask()
t.file("wrapped-git.armed", "")
t.keys "y"
r.eventually(function() return r.read "README" == "readme\n" end, "checkout uses the object id")
r.idle()
t.eq(r.git("rev-parse", "target"), head)
t.eq(r.git("show", ":README"), "readme")
