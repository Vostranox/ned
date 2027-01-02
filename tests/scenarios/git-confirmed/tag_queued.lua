-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("clone", "-q", "--bare", ".", "../origin.git")
r.git("remote", "add", "origin", "../origin.git")
r.git("config", "remote.origin.tagOpt", "--tags")
r.git("-C", "../origin.git", "tag", "received")
r.git("worktree", "add", "-q", "-b", "busy", "../linked")
r.wrap [[
case " $* " in
  *" fetch --progress "*"origin "*)
    : >../waiting
    while test -f ../waiting; do sleep .02; done ;;
esac
]]
r.open()
t.open(r.top .. "/linked/README")
r.idle()
r.run "git.fetch_upstream"
r.eventually(function() return r.read("waiting", r.top) end, "the linked worktree is fetching")

t.open(r.dir .. "/README")
r.run "git.tag_prune"
r.answer("Prune tags using remote", "")
r.shows "Delete the 1 tags on origin"
t.keys "y"

-- The command's progress indicator can replace the queue notice in the echo area.
r.eventually(function()
  return (t.buffer("Messages") or ""):find("Queued git push", 1, true)
end, "the push queues behind the linked worktree's fetch")

assert(os.remove(r.top .. "/waiting"))
r.idle()
t.expect_messages("refs/tags/received now exists locally")
local tag = "refs/tags/received"
t.eq(r.git("rev-parse", tag), r.git("-C", "../origin.git", "rev-parse", tag), "the fetched tag stays")
