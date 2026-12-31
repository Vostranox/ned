-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Stash cleanup compares contents even when file metadata is stale and preserves later edits.
-- ext: git, proc

local t = ned.test
t.scheme "ned-adv360"
local dir = t.file("repo/README", "base\n"):match("^(.*)/README$")
-- The fixture's own configuration names programs, which run only in a trusted project.
t.lua(("ned.opt.project.trusted_dirs = { %q }"):format(dir))

local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, table.concat({ ... }, " ") .. ": " .. out.stderr)
  return out.stdout
end

local function write(name, bytes)
  local file = assert(io.open(dir .. "/" .. name, "wb"))
  assert(file:write(bytes))
  file:close()
end

local function read(name)
  local file = io.open(dir .. "/" .. name, "rb")
  if not file then
    return nil
  end
  local bytes = file:read("a")
  file:close()
  return bytes
end

local function eventually(check, what)
  for _ = 1, 200 do
    if check() then
      return
    end
    t.advance(100)
    t.ok(t.git.wait(20000), "the repository settles")
    t.settle()
  end
  t.ok(check(), what .. "\n" .. tostring(t.echo()))
end

local function press(keys)
  t.keys(keys)
  t.ok(t.git.wait(20000), "git settles")
end

-- Git can be idle between checking HEAD and listing changes.
local function stash(keys, name)
  t.keys(keys)
  t.ok(t.api.wait_screen("Stash message", 20000), t.screen())
  t.type(name)
  t.keys "RET"
end

git("init", "-q", "-b", "main")
write("a.txt", "a\n")
write("b.txt", "b\n")
write("other.txt", "other\n")
write("x.txt", "x\n")
write("y.txt", "y\n")
write("gone.txt", "restored\n")
git("add", ".")
git("commit", "-qm", "Base")
t.git.open(dir)
t.open(dir .. "/README")
-- Using the stash list avoids refreshing both diffs after every fixture edit.
press "M-x git.stash_list RET"

write("a.txt", "a staged\n")
write("added.txt", "staged addition\n")
git("add", "a.txt", "added.txt")
git("rm", "-q", "gone.txt")
write("b.txt", "b staged\n")
local blob = git("hash-object", "-w", "b.txt"):gsub("%s+$", "")
git("update-index", "--cacheinfo", "100644," .. blob .. ",b.txt")
local stale = "b.txt\n"
if not t.windows then
  t.eq(t.proc.run("touch", "-d", "2001-01-01T00:00:00", dir .. "/a.txt").code, 0)
  stale = "a.txt\nb.txt\n"
end
t.eq(git("-c", "diff.autoRefreshIndex=false", "diff", "--name-only"), stale, "they look changed")
stash("z z", "stale")
eventually(function()
  return read("a.txt") == "a\n" and read("b.txt") == "b\n" and git("status", "--porcelain") == ""
end, "the clean-up ran")
t.ok(not tostring(t.echo()):find("Kept stash", 1, true), tostring(t.echo()))
t.eq(git("stash", "list", "--format=%gs"), "On main: stale\n")
t.eq(git("show", "stash@{0}:a.txt"), "a staged\n")
t.eq(git("show", "stash@{0}:b.txt"), "b staged\n")
t.eq(git("status", "--porcelain"), "")
git("stash", "drop", "-q")

local hook = dir .. "/.git/hooks/reference-transaction"
local function on_store(commands)
  write(".git/hooks/reference-transaction", "#!/bin/sh\nif test \"$1\" = committed && grep -q ' refs/stash$'; then\n" .. commands .. "\nfi\n")
  if not t.windows then
    t.eq(t.proc.run("chmod", "+x", hook).code, 0)
  end
end

local function finish()
  t.keys "M-x"
  t.type "git.stash_finish_cleanup"
  t.keys "RET"
end

local function finish_and_check(done)
  finish()
  eventually(done, "the stashed files are back in place")
  t.ok(t.git.wait(20000), "git settles")
  t.ok(not (t.buffer("Messages") or ""):find("Cleaned up after stash", 1, true))
end

local function echo_has(part)
  eventually(function() return tostring(t.echo()):find(part, 1, true) ~= nil end, part)
end

-- The stash holds an earlier version, but the file is now untracked.
write("added.txt", "newly staged\n")
git("add", "added.txt")
on_store [[
  unset GIT_INDEX_FILE
  git update-index --force-remove -- added.txt
  printf 'untracked replacement\n' >added.txt
]]
stash("z z", "replaced")
echo_has("Clean-up stopped: added.txt")
t.ok(not t.echo():find("stash_finish_cleanup", 1, true), t.echo())
assert(os.remove(hook))
t.eq(git("show", "stash@{0}:added.txt"), "newly staged\n")
finish()
echo_has("Left files in place: added.txt")
t.eq(read("added.txt"), "untracked replacement\n")
t.eq(git("ls-files", "--", "added.txt"), "")
assert(os.remove(dir .. "/added.txt"))
git("stash", "drop", "-q")

on_store [[
  printf 'a later\n' >a.txt
  printf 'other later\n' >other.txt
  printf 'x later\n' >x.txt
  printf 'y later\n' >y.txt
  printf 'made later\n' >later.txt
]]
write("a.txt", "a saved\n")
write("u.txt", "untracked\n")
write("b.txt", "saved unstaged\n")
stash("z - u z", "race")
eventually(function()
  return tostring(t.echo()):find("Kept stash", 1, true) ~= nil
end, "the clean-up stopped")
local refusal = tostring(t.echo())
for _, part in ipairs {
  "(On main: race)",
  "Clean-up stopped: a.txt, other.txt, x.txt and 1 more",
  "git.stash_finish_cleanup",
} do
  t.ok(refusal:find(part, 1, true), refusal)
end
press "$"
local log = t.buffer("process: repo") or ""
t.ok(log:find("a.txt\nother.txt\nx.txt\ny.txt", 1, true), log)
press "q"
t.eq(git("show", "stash@{0}:a.txt"), "a saved\n", "the stash holds the change")
t.eq(git("show", "stash@{0}^3:u.txt"), "untracked\n", "and the untracked file")
t.eq(read("a.txt"), "a later\n", "nothing was cleaned up")
t.eq(read("u.txt"), "untracked\n", "not even the untracked file")
t.eq(read("other.txt"), "other later\n")
assert(os.remove(hook))

finish_and_check(function() return read("a.txt") == "a\n" and not read("u.txt") end)
t.eq(read("a.txt"), "a\n")
t.eq(read("u.txt"), nil)
t.eq(read("other.txt"), "other later\n", "a file the stash does not hold stays")
t.eq(read("later.txt"), "made later\n", "and so does a later untracked file")
t.eq(git("status", "--porcelain"), " M other.txt\n M x.txt\n M y.txt\n?? later.txt\n")
t.eq(git("stash", "list", "--format=%gs"), "On main: race\n", "the stash is kept")
finish()
eventually(function()
  return tostring(t.echo()):find("No stopped stash clean-up", 1, true) ~= nil
end, "a finished clean-up is forgotten")

assert(os.remove(dir .. "/later.txt"))
git("restore", "--", "other.txt", "x.txt", "y.txt")

write("a.txt", "a staged\n")
write("b.txt", "b staged\n")
git("add", "--", "a.txt", "b.txt")
write("a.txt", "a working\n")
write("b.txt", "b working\n")
on_store [[
  printf 'a named\n' >a.txt
  blob=$(printf 'b staged later\n' | git hash-object -w --stdin) || exit 1
  git update-index --cacheinfo "100644,$blob,b.txt"
]]
stash("z x", "keep index")
echo_has("Clean-up stopped: a.txt (working tree), b.txt (index)")
assert(os.remove(hook))
t.eq(git("show", "stash@{0}^2:b.txt"), "b staged\n")
t.eq(read("b.txt"), "b working\n")
finish_and_check(function() return read("a.txt") == "a staged\n" and read("b.txt") == "b staged later\n" end)
t.eq(git("show", ":a.txt"), "a staged\n")
t.eq(read("a.txt"), "a staged\n")
t.eq(git("show", ":b.txt"), "b staged later\n")
t.eq(read("b.txt"), "b staged later\n")
git("reset", "--hard", "-q", "HEAD")

write(".git/info/attributes", "a.txt filter=trim\n")
git("config", "filter.trim.clean", [[sed 's/ *$//']])
write("a.txt", "before refusal\n")
write("b.txt", "also saved\n")
on_store [[printf 'named version\n' >a.txt]]
stash("z z", "later edit")
echo_has("Clean-up stopped: a.txt")
assert(os.remove(hook))
write("a.txt", "before refusal   \n")
finish()
echo_has("Left files in place: a.txt")
t.eq(read("a.txt"), "before refusal   \n")
t.eq(read("b.txt"), "b\n")
write("a.txt", "named version   \n")
finish()
echo_has("Left files in place: a.txt")
t.eq(read("a.txt"), "named version   \n")

write("a.txt", "named version\n")
local original = git("rev-parse", "HEAD"):sub(1, 7)
git("commit", "--allow-empty", "-qm", "Moved")
finish()
echo_has("HEAD moved from " .. original)
t.ok(not tostring(t.echo()):find("git.stash_finish_cleanup", 1, true), tostring(t.echo()))
t.eq(read("a.txt"), "named version\n")
git("restore", "--", "a.txt")

write(".git/info/attributes", "notes.txt filter=trim\n")
write("draft", "saved draft\n")
write("notes.txt", "saved notes\n")
on_store [[
  rm draft && mkdir draft && printf 'only copy\n' >draft/child
  printf 'new notes\n' >notes.txt
]]
stash("z - u z", "untracked")
echo_has("Clean-up stopped: draft, notes.txt")
t.ok(not tostring(t.echo()):find("git.stash_finish_cleanup", 1, true), tostring(t.echo()))
assert(os.remove(hook))
t.eq(git("show", "stash@{0}^3:draft"), "saved draft\n")
t.eq(git("show", "stash@{0}^3:notes.txt"), "saved notes\n")
t.eq(read("notes.txt"), "new notes\n")
write("notes.txt", "saved notes   \n")
finish()
echo_has("Left files in place: draft, notes.txt")
t.eq(read("draft/child"), "only copy\n")
t.eq(read("notes.txt"), "saved notes   \n")
t.ok(not tostring(t.echo()):find("git.stash_finish_cleanup", 1, true), tostring(t.echo()))
git("stash", "drop", "-q")
finish()
echo_has("no longer in the stash list")
t.ok(not tostring(t.echo()):find("retry", 1, true), tostring(t.echo()))
t.ok(not tostring(t.echo()):find("git.stash_finish_cleanup", 1, true), tostring(t.echo()))
t.eq(read("draft/child"), "only copy\n")

-- The clean filter restores the saved bytes between hashes, independent of scheduling.
assert(os.remove(dir .. "/draft/child"))
assert(os.remove(dir .. "/notes.txt"))
write("transient", "saved bytes\n")
write(".git/info/attributes", "transient filter=refill\n")
git("config", "filter.refill.clean", [[cat && if test -f .git/refill; then cat .git/refill >transient && rm .git/refill; fi]])
on_store [[
  cp transient .git/refill
  printf 'temporary bytes\n' >transient
]]
stash("z - u z", "transient")
eventually(function() return read("transient") == nil end, "a difference that vanished permits clean-up")
t.eq(git("show", "stash@{0}^3:transient"), "saved bytes\n")
assert(os.remove(hook))

-- The last clean filter changes the first file after Git hashed it in the same batch.
t.file("repo/pair/a.txt", "first saved\n")
write("pair/z.txt", "last saved\n")
write(".git/info/attributes", "pair/z.txt filter=rewrite\n")
git("config", "filter.rewrite.clean", [[cat && if test -f .git/armed; then
  printf 'only copy\n' >pair/a.txt && rm .git/armed
fi]])
on_store [[touch .git/armed]]
stash("z - u z", "rewrite")
echo_has("Clean-up stopped: pair/a.txt")
assert(os.remove(hook))
t.eq(git("show", "stash@{0}^3:pair/a.txt"), "first saved\n")
t.eq(read("pair/a.txt"), "only copy\n")
finish()
echo_has("Left files in place: pair/a.txt")
t.eq(read("pair/a.txt"), "only copy\n")
t.eq(read("pair/z.txt"), nil)
assert(os.remove(dir .. "/pair/a.txt"))

git("config", "core.symlinks", "true")
t.symlink("a.txt", dir .. "/link-a")
t.symlink("a.txt", dir .. "/link-b")
t.symlink("a.txt", dir .. "/link-c")
t.symlink("b.txt", dir .. "/.git/other-link")
write("trigger", "saved\n")
write(".git/info/attributes", "trigger filter=links\n")
git("config", "filter.links.clean", [[cat && if test -f .git/armed; then
  rm .git/armed link-a link-b && mv .git/other-link link-a && printf 'a.txt' >link-b
fi]])
on_store [[touch .git/armed]]
stash("z - u z", "links")
echo_has("Clean-up stopped: link-a, link-b")
assert(os.remove(hook))
t.eq(read("link-a"), "b\n")
t.eq(read("link-b"), "a.txt")
t.eq(read("link-c"), nil)
t.eq(read("trigger"), nil)
assert(os.remove(dir .. "/link-a"))
assert(os.remove(dir .. "/link-b"))

write(".git/info/attributes", "a.txt text eol=crlf\nconverted filter=prefix\n")
git("config", "filter.prefix.clean", [[sed 's/^local: //']])
git("config", "filter.prefix.smudge", [[sed 's/^/local: /' && if test -f .git/armed; then
  printf 'only copy\n' >x.txt && rm .git/armed
fi]])
write("a.txt", "converted\r\n")
write("converted", "local: contents\n")
write("x.txt", "saved x\n")
on_store [[printf 'changed\n' >b.txt]]
stash("z - u z", "checkout conversions")
echo_has("Clean-up stopped: b.txt")
assert(os.remove(hook))
t.eq(git("show", "stash@{0}:a.txt"), "converted\n")
t.eq(git("show", "stash@{0}^3:converted"), "contents\n")
write(".git/armed", "")
finish()
echo_has("Left files in place: x.txt")
t.eq(read("x.txt"), "only copy\n")
t.eq(read("a.txt"), "a\r\n")
t.eq(read("converted"), nil)
git("restore", "--", "b.txt", "x.txt")

write("a.txt", "first change\n")
write("b.txt", "second change\n")
write(".git/info/attributes", "b.txt filter=unpack\n")
git("config", "filter.unpack.clean", "cat")
git("config", "filter.unpack.smudge", [[line=$(cat)
if test "$line" = b; then echo unpack-failed >&2; exit 1; fi
printf '%s\n' "$line"]])
git("config", "filter.unpack.required", "true")
stash("z z", "partial restore")
echo_has("(On main: partial restore)")
t.ok(tostring(t.echo()):find("filter", 1, true), tostring(t.echo()))
t.eq(read("a.txt"), "a\n")
t.eq(read("b.txt"), nil)
t.eq(git("show", "stash@{0}:b.txt"), "second change\n")
git("config", "filter.unpack.smudge", "cat")
finish_and_check(function() return read("a.txt") == "a\n" and read("b.txt") == "b\n" end)
t.eq(read("a.txt"), "a\n")
t.eq(read("b.txt"), "b\n")

write("a.txt", "saved before failure\n")
on_store [[
  printf 'a.txt filter=unpack\n' >.git/info/attributes
  git config filter.unpack.clean cat
  git config filter.unpack.smudge 'echo unpack-failed >&2; exit 1'
  git config filter.unpack.required true
]]
stash("z z", "failed restore")
echo_has("(On main: failed restore)")
t.ok(tostring(t.echo()):find("filter", 1, true), tostring(t.echo()))
t.ok(tostring(t.echo()):find("git.stash_finish_cleanup", 1, true), tostring(t.echo()))
git("config", "filter.unpack.smudge", "cat")
write("a.txt", "saved before failure\n")
write(".git/hooks/reference-transaction", [[#!/bin/sh
if test "$1" = prepared && grep -q ' refs/stash$'; then exit 1; fi
]])
stash("z z", "unpublished")
echo_has("hook")
t.eq(git("stash", "list", "-1", "--format=%gs"), "On main: failed restore\n")
assert(os.remove(hook))
finish_and_check(function() return read("a.txt") == "a\n" end)
t.eq(read("a.txt"), "a\n")
