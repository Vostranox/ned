-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("branch", "--track", "topic", "main")
r.git("config", "branch.topic.description", "Review\nthis")
local name = r.git("log", "-1", "--format=%cs", "topic") .. "-topic"
local shelf = "refs/shelved/" .. name
r.wrap [[
case " $* " in
  *" for-each-ref --format=%(worktreepath) refs/heads/topic "*)
    if test -f .git/armed && ! git config --local --get branch.topic.description >/dev/null; then
      mv .git/armed .git/checking
      while test -f .git/checking; do sleep .02; done
    fi ;;
  *" update-ref --stdin "*)
    if test -f .git/edit; then
      rm .git/edit
      git config --add branch.second.description "More settings"
      exit 1
    fi
    if test -f .git/adopt; then
      rm .git/adopt
      git worktree add -q ../adopted topic || exit 1
      git config branch.topic.description "New owner" || exit 1
      git -C ../adopted commit -q --allow-empty -m Adopted || exit 1
    fi ;;
esac
]]
r.open()
r.write(".git/armed", "")
r.run "git.branch_shelve"
r.answer("Shelve branch", "topic")
r.eventually(function() return r.read(".git/checking") end, "checking deletion after the config move")
t.keys "C-g"
t.settle()
assert(os.remove(r.dir .. "/.git/checking"))
r.eventually(function() return not r.has(shelf) end, "cancellation removes the copy")
r.idle()
t.ok(r.has "refs/heads/topic" and not r.has(shelf))
t.eq(r.git("config", "branch.topic.description"), "Review\nthis")
t.eq(r.git("rev-parse", "--abbrev-ref", "topic@{upstream}"), "main")

r.run "git.branch_shelve"
r.answer("Shelve branch", "topic")
r.eventually(function() return not r.has "refs/heads/topic" end, "shelving can be retried")
r.idle()
r.write(".git/adopt", "")
r.run "git.branch_unshelve"
r.answer("Unshelve branch", name)
r.eventually(function() return not r.read(".git/adopt") end, "another checkout adopts the copy")
r.idle()
t.ok(r.has(shelf))
t.eq(r.git("log", "-1", "--format=%s", "topic"), "Adopted")
t.eq(r.git("config", "branch.topic.description"), "New owner")
t.eq(r.git("rev-parse", "--abbrev-ref", "topic@{upstream}"), "main")

-- An edit alone also makes the restored configuration somebody else's.
r.git("branch", "--track", "second", "main")
r.run "git.branch_shelve"
r.answer("Shelve branch", "second")
r.eventually(function() return not r.has "refs/heads/second" end, "second is shelved")
r.idle()
r.write(".git/edit", "")
r.run "git.branch_unshelve"
r.answer("Unshelve branch", name:gsub("topic$", "second"))
r.eventually(function() return not r.read(".git/edit") end, "the settings have changed")
r.idle()
t.ok(r.has "refs/heads/second")
t.eq(r.git("config", "branch.second.description"), "More settings")
t.eq(r.git("rev-parse", "--abbrev-ref", "second@{upstream}"), "main")
