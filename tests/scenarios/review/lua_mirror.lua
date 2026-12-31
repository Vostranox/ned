-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Lua checkpoint and proposal calls return the review decision and errors to the caller.
-- ext: git

local t = ned.test
t.scheme "ned-adv360"

-- Keep HEAD, the index and the working file distinct so the checkpoint's source is observable.
local path = t.file("demo/a.txt", "committed\n")
local dir = assert(path:match("^(.*)/a%.txt$"))
local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, out.stderr)
  return out.stdout
end

git("init", "-q", "-b", "main")
git("add", "a.txt")
git("commit", "-q", "-m", "Base")
t.file("demo/a.txt", "staged\n")
git("add", "a.txt")
t.file("demo/a.txt", "in progress\n")
t.file("demo/new.txt", "untracked\n")
t.file("demo/.gitattributes", "created.txt text eol=crlf\n")
t.open(path)
t.settle()

local function wait_for(key)
  local deadline = os.time() + 60
  while not t.lua(("return mirror[%q] ~= nil"):format(key)) do
    assert(os.time() < deadline, "no " .. key)
    t.git.wait(100)
  end
end

t.lua [[
  mirror = {}
  ned.spawn(function()
    local taken = ned.checkpoint.create { label = "before the change" }
    mirror.ref = taken.ref
    mirror.label = taken.label
    mirror.listed = #ned.checkpoint.list {}.checkpoints
  end)
]]
wait_for "listed"
local ref = t.lua "return mirror.ref"
t.ok(ref:find("^refs/ned/checkpoints/demo[^/]*/user/%d+$"), ref)
t.eq(t.lua "return mirror.label", "before the change")
t.eq(t.lua "return mirror.listed", 1)
t.eq(git("show", ref .. ":a.txt"), "in progress\n", "the checkpoint has the working file")
t.eq(git("show", ref .. ":new.txt"), "untracked\n", "the checkpoint includes untracked files")
t.eq(git("show", ":a.txt"), "staged\n", "the checkpoint leaves the index alone")

t.lua(([[
  ned.spawn(function()
    mirror.outcome = ned.review.propose { path = %q, text = "proposed\n" }.outcome
  end)
]]):format(path))
t.settle()
t.eq(t.lua "return mirror.outcome", nil, "still waiting for the user")
t.lua [[
  for _, v in ipairs(ned.view.list()) do
    if v.buffer.name == "proposal: a.txt" then
      v:select()
    end
  end
]]
t.eq(t.lua "return ned.buffer.current().name", "proposal: a.txt", "the proposal shows in its review buffer")
t.keys "S"
t.keys "C-c C-c"
wait_for "outcome"
t.eq(t.lua "return mirror.outcome", "accepted", "every hunk kept")

t.lua(([[
  ned.spawn(function()
    local ok, err = pcall(ned.review.propose, { path = %q, text = "x" })
    mirror.unreadable = { ok, tostring(err) }
  end)
]]):format(dir))
wait_for "unreadable"
t.eq(t.lua "return mirror.unreadable[1]", false, tostring(t.lua "return mirror.unreadable[2]"))

t.lua(([[
  ned.spawn(function()
    mirror.titled = ned.review.propose { path = %q, text = "titled\n", title = "openDiff" }.outcome
  end)
]]):format(path))
t.settle()
t.lua [[
  for _, v in ipairs(ned.view.list()) do
    if v.buffer.name == "proposal: a.txt" then
      v:select()
    end
  end
]]
t.keys "S"
t.keys "C-c C-c"
wait_for "titled"
t.eq(t.lua "return mirror.titled", "accepted")
t.expect_text("a.txt", "titled\n")

local new = t.file("demo/created.txt", "created\r\n")
-- A sparse binary larger than the blob reader's 32 MiB limit.
local large = dir .. "/large.bin"
local binary = assert(io.open(large, "wb"))
assert(binary:seek("set", 32 * 1024 * 1024))
assert(binary:write("\0"))
binary:close()
git("config", "core.symlinks", "true")
local link = dir .. "/created-link"
t.symlink("a.txt", link)
t.lua [[ ned.spawn(function() mirror.opened = { pcall(ned.review.open, {}) } end) ]]
wait_for "opened"
t.ok(t.lua "return mirror.opened and mirror.opened[1]", tostring(t.lua "return mirror.opened and tostring(mirror.opened[2])"))
local shown = t.lua [[
  local names = {}
  for _, v in ipairs(ned.view.list()) do names[#names + 1] = v.buffer.name end
  return table.concat(names, ", ")
]]
t.ok(shown:find("review: ", 1, true), shown)

local function reject_created(name)
  t.lua(([[
    local v = ned.window.current()
    local at = assert(v.buffer:text():find("new file   " .. %q, 1, true))
    v:set_selections({at - 1})
  ]]):format(name))
  t.keys "k"
  t.keys "y"
  t.ok(t.git.wait(20000))
  t.settle()
end
local function expect_removed(path)
  for _ = 1, 200 do
    local remaining = io.open(path, "rb")
    if not remaining then return end
    remaining:close()
    t.git.wait(100)
    t.settle()
  end
  error("file was not rejected: " .. path .. " " .. (t.echo() or ""))
end
local function expect_changed(name)
  reject_created(name)
  for _ = 1, 200 do
    if (t.echo() or ""):find("changed on disk", 1, true) then break end
    t.git.wait(100)
    t.settle()
  end
  t.expect_echo_match("changed on disk")
end
t.file("demo/created.txt", "mine\r\n")
expect_changed("created.txt")
local edited = assert(io.open(new, "rb"))
t.eq(edited:read("a"), "mine\r\n")
edited:close()
t.file("demo/created.txt", "created\r\n")
reject_created("created.txt")
expect_removed(new)
reject_created("large.bin")
expect_removed(large)

assert(os.remove(link))
t.file("demo/created-link", "a.txt")
expect_changed("created-link")
git("config", "core.symlinks", "false")
reject_created("created-link")
expect_removed(link)
t.keys "u"
t.ok(t.git.wait(20000))
t.settle()
local restored = assert(io.open(link, "rb"))
t.eq(restored:read("a"), "a.txt", "undo restores the literal link target")
restored:close()

t.lua(([[
  ned.spawn(function()
    local ok, err = pcall(ned.checkpoint.create, { path = %q })
    mirror.outside = tostring(err)
  end)
]]):format(dir:match("^%a:") and dir:match("^%a:") .. "/" or "/"))
wait_for "outside"
t.ok(t.lua("return mirror.outside"):find("repository", 1, true), t.lua "return mirror.outside")

t.lua(([[
  ned.spawn(function()
    local taken = ned.checkpoint.create { path = %q, session = "other" }
    mirror.other = taken.session
  end)
]]):format(path))
wait_for "other"
t.eq(t.lua "return mirror.other", "other")
t.file("demo/a.txt", "after both\n")
t.lua(([[
  ned.spawn(function()
    mirror.invalid = pcall(ned.checkpoint.restore, { path = %q, session = 7 })
    local ok, err = pcall(ned.checkpoint.restore, { path = %q, files = { "a.txt" } })
    mirror.typo = not ok and tostring(err):find("files", 1, true) ~= nil
    mirror.total = #ned.checkpoint.list { path = %q }.checkpoints
  end)
]]):format(path, path, path))
wait_for "total"
t.eq(t.lua "return mirror.invalid", false)
t.eq(t.lua "return mirror.typo", true)
t.eq(t.lua "return mirror.total", 2)
local disk = assert(io.open(path, "rb"))
t.eq(disk:read("a"), "after both\n")
disk:close()
