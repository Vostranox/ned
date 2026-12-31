-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Stash cleanup preserves and reports edits made after its initial comparison.
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local script = r.wrap [[
case " $* " in
  *" rev-parse HEAD "*)
    if [ -f "$0.armed" ]; then
      if [ "$(cat "$0.armed")" = 1 ]; then rm "$0.armed"; printf 'typed later\n' >a.txt; else echo 1 >"$0.armed"; fi
    fi ;;
esac
]]
-- One HEAD query follows comparison. Another starts the final cleanup.
local function arm(n) t.file("wrapped-git.armed", n .. "\n") end
r.open()

local function stash(name)
  r.run "git.stash_both"
  r.shows "Stash message"
  arm(1)
  t.type(name)
  t.keys "RET"
end

r.write("a.txt", "saved\n")
r.write("b.txt", "saved too\n")
stash "late"
r.echoes "Clean-up stopped: a.txt"
r.idle()
t.ok(not io.open(script .. ".armed"), "the edit came after the last comparison")
t.eq(r.read("a.txt"), "typed later\n", "the later edit is still there")
t.eq(r.read("b.txt"), "saved too\n", "nothing was cleaned up")
t.eq(r.git("show", "stash@{0}:a.txt"), "saved")

r.run "git.stash_finish_cleanup"
r.eventually(function() return r.read("a.txt") == "a\n" and r.read("b.txt") == "b\n" end, "both files restored")
r.idle()
t.ok(not (t.buffer("Messages") or ""):find("Cleaned up after stash", 1, true))
t.eq(r.read("a.txt"), "a\n")
t.eq(r.read("b.txt"), "b\n")

r.write("a.txt", "saved\n")
r.write("b.txt", "saved too\n")
stash "again"
r.echoes "Clean-up stopped: a.txt"
r.idle()
r.write("a.txt", "saved\n")
arm(2)
r.run "git.stash_finish_cleanup"
r.echoes "Left files in place: a.txt"
t.eq(r.read("a.txt"), "typed later\n")
t.eq(r.read("b.txt"), "b\n")

r.git("reset", "-q", "--hard")
r.git("stash", "clear")
r.write("late", "staged later\n", r.top)
r.write("a.txt", "staged\n")
r.git("add", "a.txt")
r.write("a.txt", "a\n")
r.idle()
r.wrap(([[
case " $* " in
  *" rev-parse HEAD "*)
    if [ -f "$0.armed" ]; then rm "$0.armed"; unset GIT_INDEX_FILE; git update-index --cacheinfo 100644,%s,a.txt; fi ;;
esac
]]):format(r.git("hash-object", "-w", "../late")))
stash "index"
r.echoes "Clean-up stopped: a.txt"
r.idle()
t.eq(r.git("show", ":a.txt"), "staged later", "the version staged meanwhile is still staged")
t.eq(r.git("show", "stash@{0}^2:a.txt"), "staged")
r.run "git.stash_finish_cleanup"
r.eventually(function() return r.git("show", ":a.txt") == "a" end, "index restored")
r.idle()
t.ok(not (t.buffer("Messages") or ""):find("Cleaned up after stash", 1, true))
t.eq(r.git("status", "--porcelain"), "")

-- Fail the write precondition after the initial comparison, before restore starts.
r.wrap [[
case " $* " in
  *" rev-parse HEAD "*)
    if test -f "$0.armed"; then mv "$0.armed" "$0.checked"; fi ;;
  *" stash list --format=%H "*)
    if test -f "$0.checked"; then
      rm "$0.checked" a.txt
      echo 'error: failed stash check' >&2
      exit 1
    fi ;;
esac
]]
r.write("a.txt", "stashed before deletion\n")
stash "guard"
r.echoes "failed stash check"
r.idle()
t.eq(r.read("a.txt"), nil)
r.run "git.stash_finish_cleanup"
r.echoes "Left files in place: a.txt"
r.idle()
t.eq(r.read("a.txt"), nil, "a failed check cannot authorize recreating the user's file")
r.git("restore", "--", "a.txt")

r.commit("Nested", { ["sub/file"] = "nested\n" })
for removed, replacement in pairs { ["a.txt"] = "a.txt/child", ["sub/file"] = "sub" } do
  r.git("rm", "-q", removed)
  r.wrap(([[
case " $* " in
  *" restore "*" --worktree "*) echo yes >"$0.restored" ;;
  *" stash list --format=%%H "*)
    if test -f "$0.restored"; then
      rm "$0.restored"
      unset GIT_INDEX_FILE
      git update-index --add --cacheinfo "100644,%s,%s"
    fi ;;
esac
]]):format(r.git("hash-object", "-w", "../late"), replacement))
  stash "replacement"
  r.echoes("Clean-up stopped: " .. removed)
  r.idle()
  t.eq(r.git("show", ":" .. replacement), "staged later", "the new entry stays in the index")
  r.git("reset", "-q", "--hard")
end
