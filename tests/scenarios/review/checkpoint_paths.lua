-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Rejecting or restoring checkpoint changes preserves unrelated hunks and unsaved edits.
-- ext: api, git, proc, watch

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")
local name = "review: turn/1"

local function path(file)
  return dir .. "/" .. file
end

local function read(file)
  local f = io.open(path(file), "rb")
  if not f then
    return nil
  end
  local s = f:read("a")
  f:close()
  return s
end

local function write(file, text)
  local f = assert(io.open(path(file), "wb"))
  f:write(text)
  f:close()
  t.ext("watch", "inject", path(file), "modified")
end

local function lines(change)
  local out = {}
  for n = 1, 20 do
    out[#out + 1] = change[n] or ("line " .. n)
  end
  return table.concat(out, "\n") .. "\n"
end

local function go(text, after)
  t.lua(([[
    local b, v = ned.buffer.current(), ned.view.current()
    local s = "\n" .. b:text()
    local from = assert(s:find("\n" .. %q, 1, true), "no line " .. %q)
    local at = s:find("\n" .. %q, from, true)
    assert(at, "no line " .. %q .. " in " .. b.name)
    v:set_selections({ at - 1 })
  ]]):format(after, after, text, text))
end

local function counts()
  return t.lua(([[
    for _, d in ipairs(ned.decor.namespace("review"):get(ned.buffer.get(%q))) do
      if d.kind == "eol" and d.text:find("pending", 1, true) then
        return d.text
      end
    end
    return "(no counts)"
  ]]):format(name))
end

local function until_counted(want)
  for _ = 1, 400 do
    if counts() == want then
      return
    end
    t.git.wait(1000)
    t.settle()
  end
  error("the review never counted " .. want .. ": " .. counts())
end

local function settled()
  t.ok(t.git.wait(20000), "git finished")
  t.settle()
end

for _, file in ipairs({ "multi.txt", "single.txt", "visited.txt" }) do
  write(file, lines {})
end
t.api.start()
local user = t.api.client()
t.api.call(user, "file.open", { path = path("visited.txt"), focus = true })
t.ok(t.ext("watch", "wait_idle"), "the files are watched")
t.eq(t.api.call(user, "checkpoint.create", { path = dir, label = "before", session = "turn" }).n, 1)

local multi = lines { [2] = "agent 2", [18] = "agent 18" }
write("multi.txt", multi)
write("visited.txt", multi)
write("single.txt", lines { [2] = "agent 2" })
t.ok(t.ext("watch", "wait_idle"), "the hub passed the changes on")
t.advance(400)
t.settle()
t.expect_text("visited.txt", multi)

t.api.call(user, "review.open", { path = dir, session = "turn" })
settled()
t.ok(t.buffer(name), "the review shows")
t.eq(counts(), "5 pending, 0 kept, 0 rejected")

go("@@ -1,", "modified   multi.txt")
t.keys "k"
t.keys "y"
until_counted("4 pending, 0 kept, 1 rejected")
t.eq(read("multi.txt"), lines { [18] = "agent 18" })
go("@@ -1,", "modified   multi.txt")
t.keys "u"
until_counted("5 pending, 0 kept, 0 rejected")
t.eq(read("multi.txt"), multi)

write("single.txt", lines { [2] = "agent 2", [18] = "later 18" })
t.ok(t.ext("watch", "wait_idle"), "the change is seen")
go("@@ -1,", "modified   single.txt")
t.keys "k"
t.keys "y"
until_counted("4 pending, 0 kept, 1 rejected")
t.eq(read("single.txt"), lines { [18] = "later 18" }, "the change the review never showed stays")
go("@@ -1,", "modified   single.txt")
t.keys "u"
until_counted("5 pending, 0 kept, 0 rejected")
t.eq(read("single.txt"), lines { [2] = "agent 2", [18] = "later 18" }, "u is the exact inverse")

t.lua [[
  local b = ned.buffer.get("visited.txt")
  b:insert(#b:text(), "unsaved\n")
]]
go("@@ -1,", "modified   visited.txt")
t.keys "k"
t.keys "y"
until_counted("4 pending, 0 kept, 1 rejected")
t.expect_text("visited.txt", lines { [18] = "agent 18" } .. "unsaved\n")
t.eq(read("visited.txt"), multi, "the buffer was not saved")
t.lua [[ assert(ned.buffer.get("visited.txt").modified, "still modified") ]]

go("+agent 18", "modified   multi.txt")
t.keys "M-a"
t.expect_echo "Editing the list: C-c C-c commits, M-a aborts"
t.lua [[
  local b, v = ned.buffer.current(), ned.view.current()
  local s = b:text()
  local from = assert(s:find("modified   multi.txt", 1, true))
  local at = assert(s:find("+agent 18\n", from, true))
  v:set_selections({ at + 8 })
]]
t.keys "t"
t.type " edited"
t.keys "C-c C-c"
settled()
for _ = 1, 100 do
  if read("multi.txt") == lines { [2] = "agent 2", [18] = "agent 18 edited" } then
    break
  end
  t.git.wait(1000)
  t.settle()
end
t.eq(read("multi.txt"), lines { [2] = "agent 2", [18] = "agent 18 edited" })
t.keys "C-c C-k"
settled()

local before = read("multi.txt")
local restored = t.api.call(user, "checkpoint.restore", { path = dir, session = "turn", n = 1, paths = { "multi.txt" } })
t.ok(restored.saved, "the restore names the checkpoint it took")
t.eq(table.concat(restored.restored, ", "), "multi.txt")
t.eq(read("multi.txt"), lines {})
local listed = t.api.call(user, "checkpoint.list", { path = dir, session = "turn" }).checkpoints
t.eq(listed[1].label, "before restore")
t.eq(listed[1].ref, restored.saved)
t.api.call(user, "checkpoint.restore", { path = dir, session = "turn", n = listed[1].n, paths = { "multi.txt" } })
t.eq(read("multi.txt"), before, "the restore is undone")

for session, n in pairs { turn = listed[1].n + 2, ["other:turn"] = 1 } do
  local function count()
    return #t.api.call(user, "checkpoint.list", { path = dir, session = session }).checkpoints
  end
  local taken = count()
  local missing = t.api.try(user, "checkpoint.restore", { path = dir, session = session, n = n })
  t.ok(missing.error, "a restore of a missing checkpoint of " .. session .. " fails")
  t.ok(missing.error.message:find("/" .. n .. " is gone", 1, true), missing.error.message)
  t.eq(missing.error.kind, "not_found")
  local diffed = t.api.try(user, "checkpoint.diff", { path = dir, session = session, n = n })
  t.eq(diffed.error.kind, "not_found")
  t.eq(count(), taken, "no checkpoint is taken for " .. session)
end
t.eq(read("multi.txt"), before, "the files stay")

write("rename-old.txt", "renamed file\n")
local rename = t.api.call(user, "checkpoint.create", { path = dir, session = "rename" })
assert(os.rename(path("rename-old.txt"), path("rename-new.txt")))
local undo = t.api.call(user, "checkpoint.restore", { path = dir, session = "rename", n = rename.n })
t.eq(read("rename-old.txt"), "renamed file\n")
t.eq(read("rename-new.txt"), nil)
table.sort(undo.restored)
t.eq(table.concat(undo.restored, ", "), "rename-new.txt, rename-old.txt")

-- The same contents would let Git pair these two untouched files as a rename.
name = "review: ignores/1"
write("src/.gitignore", "*.local\n")
write("src/hidden.txt", "personal notes\n")
local ignores = { path = dir, session = "ignores" }
t.eq(t.api.call(user, "checkpoint.create", ignores).n, 1)
-- The visible tree has not changed since turn one. The review still starts there.
write("src/mine.local", "personal notes\n")
t.touch(path("src/mine.local"), os.time() + 10)
local capture = t.api.call(user, "checkpoint.create", ignores)
t.eq(capture.n, 2, "a new ignored file changes the checkpoint even when the visible tree is the same")
t.eq(t.api.call(user, "checkpoint.create", ignores).n, capture.n)
write("src/.gitignore", "hidden.txt\n")
write("src/new.local", "created during the turn\n")
t.touch(path("src/new.local"), os.time() - 10)
local changed = t.api.call(user, "checkpoint.diff", ignores).files
t.eq(#changed, 2)
t.eq(changed[1].path, "src/.gitignore")
t.eq(changed[2].path, "src/new.local")
local checking = t.api.send(user, "review.open", { path = dir, session = "ignores", n = 1, wait = true })
t.ok(t.api.wait_screen("2 files, 2 hunks:", 20000), t.screen())
settled()
t.eq(counts(), "2 pending, 0 kept, 0 rejected")
t.keys "g"
settled()
t.ok(not t.buffer(name):find("personal notes", 1, true), "untouched files stay out of the review")
t.keys "K y"
until_counted("0 pending, 0 kept, 2 rejected")
t.eq(read("src/mine.local"), "personal notes\n")
t.eq(read("src/hidden.txt"), "personal notes\n")
t.eq(read("src/new.local"), nil)
t.eq(read("src/.gitignore"), "*.local\n")
t.keys "C-c C-c"
t.eq(t.api.wait(checking).result.rejected, 2)
settled()
t.eq(t.buffer(name), nil, "restoring the ignore rule restores the original checkpoint tree")
write("src/.gitignore", "hidden.txt\n")
local restored_rules = t.api.call(user, "checkpoint.restore", { path = dir, session = "ignores", n = 1 })
t.eq(table.concat(restored_rules.restored, ", "), "src/.gitignore")
t.eq(read("src/mine.local"), "personal notes\n")
t.eq(read("src/hidden.txt"), "personal notes\n")

-- A directory move keeps the children's timestamps. An unrelated nested rule
-- must neither split a rename nor hide a change to a newly ignored file.
name = "review: rules/1"
t.file(path("old-dir/child.txt"), "child of a moved directory\n")
local rules = { path = dir, session = "rules" }
t.api.call(user, "checkpoint.create", rules)
assert(os.rename(path("old-dir"), path("new-dir")))
write("src/hidden.txt", "edited before hiding\n")
write("src/.gitignore", "*.local\nhidden.txt\n")
local statuses = {}
for _, change in ipairs(t.api.call(user, "checkpoint.diff", rules).files) do
  statuses[change.path] = change.status
end
t.eq(statuses["new-dir/child.txt"], "renamed")
t.eq(statuses["src/hidden.txt"], "modified")
t.api.call(user, "review.open", rules)
settled()
-- A pure rename has no text for git apply to match against a later replacement.
go("renamed", "renamed")
t.keys "k"
write("new-dir/child.txt", "my replacement\n")
t.keys "y"
t.ok(t.api.wait_screen("new-dir/child.txt changed on disk", 20000), t.screen())
t.eq(read("new-dir/child.txt"), "my replacement\n")
t.eq(read("old-dir/child.txt"), nil)
write("new-dir/child.txt", "child of a moved directory\n")
t.keys "K y"
until_counted("0 pending, 0 kept, 3 rejected")
t.eq(read("src/hidden.txt"), "personal notes\n")
t.eq(read("old-dir/child.txt"), "child of a moved directory\n")
t.eq(read("new-dir/child.txt"), nil)
t.keys "C-c C-c"
settled()
t.eq(t.buffer(name), nil)

local hidden = { path = dir, session = "hide-edit" }
name = "review: hide-edit/1"
t.api.call(user, "checkpoint.create", hidden)
write("src/hidden.txt", "another edit\n")
write("src/.gitignore", "*.local\nhidden.txt\n")
t.api.call(user, "review.open", hidden)
settled()
go("modified   src/hidden.txt", "modified   src/hidden.txt")
t.keys "k y"
until_counted("1 pending, 0 kept, 1 rejected")
t.eq(read("src/hidden.txt"), "personal notes\n")
write("src/hidden.txt", "outside edit\n")
t.keys "S C-c C-c"
settled()
t.ok(t.api.wait_screen("The worktree changed", 20000), t.screen())
t.eq(read("src/hidden.txt"), "outside edit\n")
write("src/hidden.txt", "personal notes\n")
t.keys "C-c C-c"
settled()
t.eq(t.buffer(name), nil, "Finish checks the rejected text even with the rule kept")
t.eq(#t.api.call(user, "checkpoint.diff", hidden).files, 0)
write("src/hidden.txt", "before restore\n")
local restored_hidden = t.api.call(user, "checkpoint.restore", {
  path = dir, session = "hide-edit", n = 1, paths = { "src/hidden.txt" },
})
t.eq(table.concat(restored_hidden.restored, ", "), "src/hidden.txt")
t.eq(read("src/hidden.txt"), "personal notes\n")
t.eq(read("src/.gitignore"), "*.local\nhidden.txt\n")
local saved = t.api.call(user, "checkpoint.list", hidden).checkpoints[1]
t.eq(saved.ref, restored_hidden.saved)
t.api.call(user, "checkpoint.restore", {
  path = dir, session = "hide-edit", n = saved.n, paths = { "src/hidden.txt" },
})
t.eq(read("src/hidden.txt"), "before restore\n", "undo restores the ignored edit")

-- The insertion moves the first copy to the old line number of the second.
name = "review: moved/1"
local old, new = "old name.txt", "new name.txt"
local block, prefix = lines {}, string.rep("added\n", 20)
local original = block .. block
local moved = prefix .. block .. lines { [10] = "agent 10" }
write(old, original)
t.api.call(user, "checkpoint.create", { path = dir, session = "moved" })
local function move(text)
  assert(os.rename(path(old), path(new)))
  write(new, text)
  if not t.windows then t.eq(t.proc.run("chmod", "+x", path(new)).code, 0) end
end
move(moved)
local waiting = t.api.send(user, "review.open", { path = dir, session = "moved", wait = true })
t.ok(t.api.wait_screen("1 file, 2 hunks:", 20000), t.screen())
settled()
local metadata = t.windows and 1 or 2
t.eq(counts(), (2 + metadata) .. " pending, 0 kept, 0 rejected")
if not t.windows then t.ok(t.buffer(name):find("now executable", 1, true)) end
local function decide(line, keys)
  go(line, "renamed")
  t.keys(keys)
  settled()
end
decide("+added", "s")
decide("+agent 10", "s")
t.eq(counts(), metadata .. " pending, 2 kept, 0 rejected")
t.keys "K"
local changes = t.windows and "1 rename" or "1 rename, 1 permission change"
t.ok(t.screen():find("Reject " .. changes .. "?", 1, true), t.screen())
t.keys "n"

-- Keeping the heading skips the rejected text. An explicit rejection can still undo it.
decide("+added", "k y")
until_counted(metadata .. " pending, 1 kept, 1 rejected")
decide("+agent 10", "k y")
until_counted(metadata .. " pending, 0 kept, 2 rejected")
t.eq(read(new), original)
if not t.windows then t.eq(t.stat(path(new)).mode:sub(1, 1), "7") end
decide("renamed", "s K")
t.expect_echo_match("Nothing left to reject here")
local function refuse(file, text)
  t.keys "k"
  write(file, text)
  t.keys "y"
  t.ok(t.api.wait_screen(file .. " changed on disk", 20000), t.screen())
  t.eq(read(file), text)
end
refuse(new, "replacement\n")
t.eq(read(old), nil)
write(new, original)
refuse(old, "occupied\n")
t.eq(read(new), original)
assert(os.remove(path(old)))
decide("renamed", "k y")
t.eq(read(new), nil)
t.eq(read(old), original)
if not t.windows then t.eq(t.stat(path(old)).mode:sub(1, 1), "6") end
decide("+added", "u")
until_counted("1 pending, 0 kept, " .. (1 + metadata) .. " rejected")
t.eq(read(old), prefix .. original)
t.keys "<backspace>"
t.settle()
t.expect_text(old, prefix .. original)
decide("renamed", "u")
until_counted((2 + metadata) .. " pending, 0 kept, 0 rejected")
t.eq(read(old), nil)
t.eq(read(new), moved, "undo changed only the second copy")
if not t.windows then t.eq(t.stat(path(new)).mode:sub(1, 1), "7") end

-- A repeated rename and mode change are pending again on refresh.
decide("renamed", "k y")
until_counted("0 pending, 0 kept, " .. (2 + metadata) .. " rejected")
move(block .. lines { [10] = "again" })
t.keys "g"
settled()
until_counted((1 + metadata) .. " pending, 0 kept, 0 rejected")
decide("+again", "k y")
until_counted(metadata .. " pending, 0 kept, 1 rejected")
t.eq(read(new), original)
decide("renamed", "k y")
t.eq(read(old), original)
if not t.windows then t.eq(t.stat(path(old)).mode:sub(1, 1), "6") end
t.keys "C-c C-c"
t.eq(t.api.wait(waiting).result.rejected, 1 + metadata, "the API counts every decision")
settled()

name = "review: links/1"
t.eq(t.git.git(dir, "config", "core.symlinks", "true").code, 0)
write("old", "original\n")
write("new", "new")
local link = path("current")
t.symlink("old", link)
t.api.call(user, "checkpoint.create", { path = dir, session = "links" })
assert(os.remove(link))
t.symlink("new", link)
t.api.call(user, "file.open", { path = link })
t.expect_text("current", "new")
t.api.call(user, "review.open", { path = dir, session = "links" })
settled()
go("+new", "modified   current")
t.keys "k y"
until_counted("0 pending, 0 kept, 1 rejected")
t.eq(t.readlink(link), "old")
t.eq(read("new"), "new")
t.keys "u"
until_counted("1 pending, 0 kept, 0 rejected")
t.eq(t.readlink(link), "new")
t.eq(read("old"), "original\n")
t.keys "M-a"
t.settle()
t.expect_echo "This list has nothing to edit"
t.keys "C-c C-k"
settled()

-- The diff reaches 64 MiB among the removed lines, before the new line.
name = "review: large/1"
write("first.txt", "before\n")
write("early.txt", lines {})
local large = assert(io.open(path("large.txt"), "wb"))
local line = string.rep("x", 8192) .. "\n"
for _ = 1, 8192 do
  assert(large:write(line))
end
assert(large:close())
t.api.call(user, "checkpoint.create", { path = dir, session = "large" })
write("large.txt", "new\n")
t.api.call(user, "review.open", { path = dir, session = "large" })
settled()
local incomplete = t.buffer(name)
t.ok(incomplete:find("the diff was cut", 1, true), incomplete)
t.ok(not incomplete:find("No change.", 1, true), incomplete)
write("first.txt", "after\n")
assert(os.rename(path("early.txt"), path("earlier.txt")))
write("earlier.txt", lines { [2] = "agent 2" })
t.api.call(user, "file.open", { path = path("large.txt"), focus = false })
t.keys "g"
settled()
t.eq(counts(), "3 pending, 0 kept, 0 rejected")
local refreshed = t.buffer(name)
t.ok(refreshed:find("the diff was cut", 1, true), "the review reports the size limit")
t.ok(refreshed:find("modified   first.txt", 1, true), "the complete file stays")
decide("+agent 2", "k y")
until_counted("2 pending, 0 kept, 1 rejected")
t.eq(read("earlier.txt"), lines {})
t.keys "u"
until_counted("3 pending, 0 kept, 0 rejected")
t.keys "K y"
until_counted("0 pending, 0 kept, 3 rejected")
t.eq(read("early.txt"), lines {})
t.eq(read("first.txt"), "before\n")
t.eq(read("large.txt"), "new\n")
t.expect_text("large.txt", "new\n")
