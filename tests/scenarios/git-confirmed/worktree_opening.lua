-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local old, new = r.top .. "/old", r.top .. "/moved"
r.git("worktree", "add", "-qb", "recipes", old)
r.write("draft", "soup\n", old)
local original = assert(r.read("README", old))
local script = r.wrap [[
case " $* " in
  *" worktree move "*) hold=.git/moving ;;
  *" for-each-ref "*" refs/heads/recipes "*)
    test -f "$0.armed" || exit 0
    rm "$0.armed"
    hold="$0.reader" ;;
  *) exit 0 ;;
esac
pwd >"$hold"
while test -f "$hold"; do sleep .02; done
]]
r.open()
r.move_worktree(old, new)
r.eventually(function() return r.read(".git/moving") end, "the move is waiting")
t.file("wrapped-git.armed", "")
t.open(old .. "/README")
r.eventually(function()
  local path = t.lua("return ned.buffer.current().path") or ""
  return path:gsub("\\", "/") == old .. "/README"
end, "the linked README is current")
t.lua [[ late = ned.buffer.current() ]]
t.keys "C-x g"
r.eventually(function() return (t.buffer("old") or ""):find("draft", 1, true) end, "status opened during the move")
r.eventually(function() return r.read("../wrapped-git.reader", r.top) end, "status is reading the recipes branch")
assert(os.remove(r.dir .. "/.git/moving"))
r.eventually(function() return r.read("draft", new) == "soup\n" end, "Git moves the checkout with a reader running")
assert(os.remove(script .. ".reader"))
r.eventually(function() return t.lua("return ned.buffer.current().name") == "moved" end, "status follows")
r.idle()
r.git("worktree", "add", "-qb", "lists", old)
r.write("draft", "shopping\n", old)
t.keys "s"
r.idle()
t.eq(r.git_in(old, "ls-files", "--", "draft"), "")
t.eq(r.git_in(new, "show", ":draft"), "soup")

t.lua [[
  ned.window.current():set_buffer(late)
  late:insert(0, "edited ")
]]
r.run "file.save"
r.eventually(function() return r.read("README", new) == "edited " .. original end, "Save follows the late visit")
t.eq(r.read("README", old), original, "Save left the replacement checkout alone")
