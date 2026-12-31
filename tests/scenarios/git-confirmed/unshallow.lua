-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local tip = r.commit("Second", { ["a.txt"] = "two\n" })
r.git("clone", "-q", "--bare", ".", "../origin.git")
r.git("remote", "add", "origin", "../origin.git")
r.git("switch", "-q", "-c", "archive")
local archive = r.commit("Unpublished", { ["a.txt"] = "three\n" })
r.git("switch", "-q", "main")
r.wrap [[
case " $* " in
  *" fetch "*" --unshallow "*)
    if test -f "$0.included"; then
      git config --local --unset-all remote.origin.fetch
      git config --local include.path "$0.included"
    elif test -f "$0.armed"; then
      git remote set-branches origin release
    fi ;;
esac
]]
r.open()
local key = "remote.origin.fetch"
local old = "+refs/heads/main:refs/heads/archive"
local function unshallow()
  r.git("fetch", "-q", "--depth=1", "origin", "main")
  t.eq(r.git("rev-parse", "--is-shallow-repository"), "true")
  r.git("config", key, old)
  r.run "git.remote_unshallow"
  r.shows "Also replace refspec"
  t.keys "y"
  r.idle()
  t.eq(r.git("rev-parse", "--is-shallow-repository"), "false")
  t.eq(r.git("rev-parse", "archive"), archive, "the old destination kept its unpublished tip")
  t.eq(r.git("rev-parse", "origin/main"), tip)
end
unshallow()
t.eq(r.git("config", "--get-all", key), "+refs/heads/*:refs/remotes/origin/*")
r.git_in(r.top .. "/origin.git", "branch", "release", tip)
r.git_in(r.top .. "/origin.git", "branch", "topic", tip)
t.file("wrapped-git.armed", "")
unshallow()
t.eq(r.git("rev-parse", "origin/topic"), tip, "the fetch used the agreed wildcard")
t.eq(r.git("config", "--get-all", key), "+refs/heads/release:refs/remotes/origin/release")
t.file("wrapped-git.included", '[remote "origin"]\n fetch = ' .. old .. '\n')
unshallow()
t.eq(r.git("config", "--get-all", key), old, "the same value moved out of the editable file")
t.eq(t.git.git(r.dir, "config", "--local", "--get-all", key).code, 1)
