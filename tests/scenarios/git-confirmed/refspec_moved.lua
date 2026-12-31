-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- If a tracking branch moves during confirmation, pruning keeps both the branch and its refspec.
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("clone", "-q", "--bare", ".", "../origin.git")
r.git("remote", "add", "origin", "../origin.git")
r.git("config", "--add", "remote.origin.fetch", "+refs/heads/gone:refs/remotes/origin/gone")
local base = r.git("rev-parse", "HEAD")
local later = r.commit("Later", { ["a.txt"] = "later\n" })
local gone = "refs/remotes/origin/gone"
r.git("update-ref", gone, base)
local extra = "+refs/heads/main:refs/remotes/origin/extra"
r.wrap(([[
case " $* " in
  *" config --local "*"--unset-all "*)
    if test -f "$0.refuse"; then echo 'error: refused the config write' >&2; exit 1; fi
    if test -f "$0.add"; then git config --add remote.origin.fetch '%s'; fi ;;
esac
]]):format(extra))
r.open()

local function refspecs() return r.git("config", "--get-all", "remote.origin.fetch") end
local before = refspecs()
local function prune()
  r.run "git.remote_prune_refspecs"
  r.answer("Prune refspecs of remote", "origin")
  r.shows "Prune stale refspec +refs/heads/gone:refs/remotes/origin/gone and branch refs/remotes/origin/gone?"
end
prune()
r.git("update-ref", gone, later)
t.keys "y"
r.echoes "changed meanwhile"
r.idle()
t.eq(r.git("rev-parse", gone), later, "the ref keeps the commit it got meanwhile")
t.eq(refspecs(), before, "and the remote its refspec")

prune()
r.git("config", "--add", "remote.origin.fetch", extra)
t.keys "y"
r.echoes "remote.origin.fetch changed meanwhile"
r.idle()
t.eq(refspecs(), before .. "\n" .. extra, "all mappings stay")
t.eq(r.git("rev-parse", gone), later)
r.git("config", "--fixed-value", "--unset-all", "remote.origin.fetch", extra)

local function marker(name) return t.file("wrapped-git." .. name, "") end
local refuse = marker "refuse"
prune()
t.keys "y"
r.echoes "refused the config write"
r.idle()
t.eq(refspecs(), before, "no mappings were lost")
t.eq(r.git("rev-parse", gone), later, "a failed config write keeps the branch")
assert(os.remove(refuse))

prune()
t.keys "y"
r.eventually(function() return not r.has(gone) and refspecs() == "+refs/heads/*:refs/remotes/origin/*" end,
  "both go otherwise")
r.idle()
t.ok(not r.has(gone))

r.git("config", "--add", "remote.origin.fetch", "+refs/heads/gone:refs/remotes/origin/gone")
r.git("update-ref", gone, later)
local add = marker "add"
prune()
t.keys "y"
r.echoes "remote.origin.fetch changed meanwhile"
r.idle()
assert(os.remove(add))
t.eq(refspecs(), "+refs/heads/*:refs/remotes/origin/*\n" .. extra)
t.eq(r.git("rev-parse", gone), later, "the last plan saw the addition before deleting the ref")

local stale = "+refs/heads/gone:refs/remotes/origin/gone"
local function all_stale()
  r.git("config", "--replace-all", "remote.origin.fetch", stale)
  r.run "git.remote_prune_refspecs"
  r.answer("Prune refspecs of remote", "origin")
  r.shows "All of origin's refspecs are stale."
end
for _, key in ipairs { "d", "r" } do
  all_stale()
  r.git("config", "--add", "remote.origin.fetch", extra)
  t.keys(key)
  r.echoes "remote.origin.fetch changed meanwhile"
  r.idle()
  t.eq(refspecs(), stale .. "\n" .. extra)
end

all_stale()
r.git("update-ref", gone, base)
t.keys "r"
r.echoes "changed meanwhile"
r.idle()
t.eq(r.git("rev-parse", gone), base, "removing a remote also removes its tracking refs")
t.eq(refspecs(), stale)

all_stale()
t.keys "d"
r.eventually(function() return refspecs() == "+refs/heads/*:refs/remotes/origin/*" end,
  "the default replaces an unchanged stale mapping")
