-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Checkpoint review can reject individual hunks while preserving work from before the agent's turn.
-- ext: api, git, watch

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")
local name = "review: turn/1"

local function path(name)
  return dir .. "/" .. name
end

local function read(name)
  local f = io.open(path(name), "rb")
  if not f then
    return nil
  end
  local s = f:read("a")
  f:close()
  return s
end

local function write(name, text)
  local f = assert(io.open(path(name), "wb"))
  f:write(text)
  f:close()
  t.ext("watch", "inject", path(name), "modified")
end

local function go(text, after)
  t.lua(([[
    local b, v = ned.buffer.current(), ned.view.current()
    local s = "\n" .. b:text()
    local from = 1
    if %q ~= "" then
      from = assert(s:find("\n" .. %q, 1, true), "no line " .. %q)
    end
    local at = s:find("\n" .. %q, from, true)
    assert(at, "no line " .. %q .. " in " .. b.name)
    v:set_selections({ at - 1 })
  ]]):format(after or "", after or "", after or "", text, text))
end

local function counts(name)
  return t.lua(([[
    for _, d in ipairs(ned.decor.namespace("review"):get(ned.buffer.get(%q))) do
      if d.kind == "eol" and d.text:find("pending", 1, true) then
        return d.text
      end
    end
    return "(no counts)"
  ]]):format(name))
end

local function settled()
  t.ok(t.git.wait(20000), "git finished")
  t.settle()
end

local function until_counted(want)
  for _ = 1, 400 do
    if counts(name) == want then
      return
    end
    t.git.wait(1000)
    t.settle()
  end
  error("the review never counted " .. want .. ": " .. counts(name))
end

local function lines(change)
  local out = {}
  for n = 1, 20 do
    out[#out + 1] = change[n] or ("line " .. n)
  end
  return table.concat(out, "\n") .. "\n"
end

write("src/notes.txt", lines {})
local mine = { ["a.txt"] = read("a.txt"), ["b.py"] = read("b.py"), ["new.txt"] = read("new.txt") }
t.api.start()
local user = t.api.client()
t.api.call(user, "file.open", { path = path("src/notes.txt"), focus = true })
t.ok(t.ext("watch", "wait_idle"), "the file is watched")
local taken = t.api.call(user, "checkpoint.create", { path = dir, label = "fix the frobnicator", session = "turn" })
t.eq(taken.n, 1)
t.eq(taken.label, "fix the frobnicator")
local readme = read("README.md")

local agent = lines { [2] = "agent 2", [18] = "agent 18" }
write("src/notes.txt", agent)
write("README.md", readme .. "agent's line\n")
write("agent.txt", "made by the agent\n")
t.ok(t.ext("watch", "wait_idle"), "the hub passed the changes on")
t.advance(400)
t.settle()
t.expect_text("notes.txt", agent)

t.api.call(user, "review.open", { path = dir, session = "turn" })
settled()
local review = t.buffer(name)
t.ok(review, "the review shows")
t.ok(review:find('base: checkpoint 1 (', 1, true) and review:find('"fix the frobnicator")', 1, true), review)
t.ok(review:find("3 files, 4 hunks:\n\n", 1, true), review)
t.eq(counts(name), "4 pending, 0 kept, 0 rejected")
t.ok(review:find("modified   src/notes.txt (+2 −2)", 1, true), review)
t.ok(review:find("new file   agent.txt", 1, true), review)

t.lua [[
  ned.keymap.set("yes-or-no", "<f6>", "window.other")
  ned.keymap.set("agent-review", "<f6>", "window.other")
]]
t.keys "K"
t.ok(t.screen():find("Reject 4 hunks?", 1, true), t.screen())
t.keys "<f6>"
t.eq(t.lua "return ned.buffer.current().name", name)
t.keys "S"
t.expect_messages "The review is still busy with the last change"
t.ok(t.screen():find("Reject 4 hunks?", 1, true), t.screen())
t.eq(counts(name), "4 pending, 0 kept, 0 rejected", "Keep cannot override a pending rejection")
t.keys "<f6> n"

go("@@ -1,", "modified   src/notes.txt")
t.keys "k"
t.ok(t.screen():find("Reject hunk?", 1, true), "k asks: " .. t.screen())
t.keys "y"
until_counted("3 pending, 0 kept, 1 rejected")
local back = lines { [18] = "agent 18" }
t.expect_text("notes.txt", back)
t.eq(read("src/notes.txt"), back, "the buffer was saved")
t.lua [[ assert(not ned.buffer.get("notes.txt").modified, "saved") ]]

go "modified   README.md"
t.keys "k"
t.keys "y"
until_counted("2 pending, 0 kept, 2 rejected")
go "new file   agent.txt"
t.keys "k"
t.keys "y"
until_counted("1 pending, 0 kept, 3 rejected")
t.eq(read("README.md"), readme, "the README is as it was")
t.eq(read("agent.txt"), nil, "the agent's new file is gone")
for file, text in pairs(mine) do
  t.eq(read(file), text, "the user's own change of " .. file .. " stays")
end
t.ok(io.open(path("tmpdir/one")) ~= nil, "and the user's untracked files")
t.eq(counts(name), "1 pending, 0 kept, 3 rejected")

t.lua [[
  ned.keymap.set("agent-review", "u", false)
  ned.keymap.set("agent-review", "U", { cmd = ned.cmd.review.undo, when = "list.browsing" })
  ned.keymap.set("agent-review", "Z", { cmd = ned.cmd.review.undo, when = "list.browsing" })
  ned.keymap.set("global-override", "U", { cmd = ned.cmd.review.abort, when = function() return true end })
]]
go("@@ -1,", "modified   src/notes.txt")
t.keys "s"
t.expect_echo "A rejected hunk is put back already: Z brings it back first"
t.keys "Z"
until_counted("2 pending, 0 kept, 2 rejected")
t.expect_text("notes.txt", agent)
t.eq(read("src/notes.txt"), agent)
go("@@ -15,", "modified   src/notes.txt")
t.keys "s"
t.settle()
t.eq(counts(name), "1 pending, 1 kept, 2 rejected")

t.keys "C-c C-c"
for _ = 1, 400 do
  if not t.buffer(name) then
    break
  end
  t.git.wait(1000)
  t.settle()
end
t.eq(t.buffer(name), nil, "the review is closed")
local listed = t.api.call(user, "checkpoint.list", { path = dir, session = "turn" }).checkpoints
t.eq(#listed, 2)
t.eq(listed[1].label, "reviewed")
t.eq(listed[1].n, 2)

write("deleted.txt", "old\n")
t.api.call(user, "checkpoint.create", { path = dir, session = "deleted" })
write("deleted.txt", "agent\n")
t.api.call(user, "file.open", { path = path("deleted.txt"), focus = true })
t.ok(t.ext("watch", "wait_idle"))
t.api.call(user, "review.open", { path = dir, session = "deleted" })
settled()
go "modified   deleted.txt"
assert(os.remove(path("deleted.txt")))
t.ext("watch", "inject", path("deleted.txt"), "removed")
t.ok(t.ext("watch", "wait_idle"))
t.advance(400)
t.settle()
t.ok(t.buffer("Messages"):find("deleted.txt was deleted on disk", 1, true))
t.keys "k y"
settled()
t.expect_echo_match("changed on disk during the review")
t.eq(read("deleted.txt"), nil)
t.expect_text("deleted.txt", "agent\n")
t.eq(counts("review: deleted/1"), "1 pending, 0 kept, 0 rejected")
