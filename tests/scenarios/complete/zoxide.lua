-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- The picker follows consult-zoxide's repository labels and preserves zoxide's ranking.

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.prompt.layout = "list" ]]
t.resize(240, 30)

local root = t.file("keep", ""):match("^(.*)/[^/]*$")
local missing = root .. "/absent/zoxide"
t.lua(("ned.opt.zoxide.program = %q"):format(missing))
t.keys "M-o"
t.settle()
t.proc.wait_idle(5000)
t.settle()
t.expect_echo("Cannot find the ‘" .. missing .. "’ executable")
local db = root .. "/db"
t.zoxide_fixture(db)

local function git(dir, ...)
  local done = t.proc.run("git", "-C", dir, ...)
  t.eq(done.code, 0, "git " .. table.concat({ ... }, " ") .. ": " .. (done.stderr or ""))
end
local repo, tree, detached = root .. "/repo", root .. "/tree", root .. "/detached"
local plain, gone, other = root .. "/plain", root .. "/gone", root .. "/other"
t.file("repo/f.txt", "f\n")
t.file("detached/f.txt", "d\n")
t.file("plain/p.txt", "p\n")
t.file("gone/g.txt", "g\n")
t.file("other/o.txt", "o\n")
for _, dir in ipairs { repo, detached } do
  git(dir, "init", "-q", "-b", "main")
  git(dir, "-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "c")
end
git(repo, "worktree", "add", "-q", "-b", "feature", tree)
git(detached, "checkout", "-q", "--detach")
local sha = t.proc.run("git", "-C", detached, "rev-parse", "HEAD").stdout:sub(1, 7)

local function native(path)
  return t.windows and path:gsub("/", "\\") or path
end

local want = { repo, tree, plain, detached }
local ranked = {}
for i, dir in ipairs(want) do
  ranked[i] = ("%d.0 %s\n"):format(10 - i, native(dir))
end
local live = table.concat(ranked)
t.file("db/rows", live)
t.file("db/rows-all", live .. "1.0 " .. native(gone) .. "\n")
local program = t.lua [[ return ned.opt.zoxide.program ]]
t.eq(t.proc.run("rm", "-r", gone).code, 0)

local function rows()
  local out = {}
  for line in (t.buffer("completions") or ""):gmatch("[^\n]+") do
    out[#out + 1] = (line:gsub("%s+", " "):gsub("^ ", ""):gsub(" $", ""))
  end
  return out
end

local function press(keys)
  t.keys(keys)
  t.settle()
  t.proc.wait_idle(5000)
  t.settle()
end

local function shows(row, dir)
  local name, under = row:match("^(%S+) (%S+/)")
  if not name then
    return false
  end
  local head, tail = under:match("^(.-)…(.*)$")
  if not head then
    return under .. name == dir
  end
  tail = tail .. name
  return #dir > #head + #tail and dir:sub(1, #head) == head and dir:sub(-#tail) == tail
end

local function row_of(dir, list)
  for _, row in ipairs(list) do
    if shows(row, dir) then
      return row
    end
  end
end

press "M-o"
local shown = rows()
t.eq(#shown, #want, "every live directory: " .. table.concat(shown, " | "))
for i, dir in ipairs(want) do
  t.ok(shows(shown[i], dir), "zoxide's order, absolute paths: " .. shown[i])
end
t.ok(row_of(repo, shown):find(" main %d+%.%d$"), "the branch and the score: " .. row_of(repo, shown))
t.ok(row_of(tree, shown):find(" feature %d+%.%d$"), "a worktree's branch: " .. row_of(tree, shown))
t.ok(row_of(detached, shown):find(" @" .. sha .. " "), "a detached HEAD: " .. row_of(detached, shown))
t.ok(row_of(plain, shown):find("^%S+ %S+/ %d+%.%d$"), "a plain directory: the score")
t.ok(not row_of(gone, shown), "no vanished directory")
t.keys "C-, g"
t.settle()
t.eq(#rows(), 3, "g: the git roots, the worktree among them, " .. table.concat(rows(), " | "))
t.keys "C-, w"
t.settle()
t.ok(#rows() == 1 and shows(rows()[1], tree), "w: the worktree")
t.keys "C-g"
t.settle()

press "M-o"
t.type(root:match("([^/]+)$") .. "/repo")
t.settle()
t.ok(#rows() == 1 and shows(rows()[1], repo), "a slash in the query matches a directory component")
t.keys "C-g"
t.settle()

press "C-/ M-o"
t.eq(#rows(), #want + 1, "C-/ adds the vanished ones")
t.ok(row_of(gone, rows()), "the vanished directory too")
t.keys "C-, d"
t.settle()
t.ok(#rows() == 1 and shows(rows()[1], gone), "d: the dead ones")
t.keys "C-g"
t.settle()

local function dired_at()
  return t.lua [[
    local b = ned.buffer.current()
    return b.mode == "dir" and (b.dir:gsub("/$", "")) or b.mode
  ]]
end

press "M-o"
t.type(other)
t.settle()
t.eq(#rows(), 0, "nothing matches the typed directory")
t.keys "RET"
t.settle()
t.eq(dired_at(), other, "RET opens it")

t.file("db/rows", "3.0 " .. native(plain) .. "\n")
t.config [[
  ned.keymap.set("picker:frequent-dirs", "M-RET", false)
  ned.keymap.set("picker:frequent-dirs", "<f8>", ned.cmd.zoxide.accept_in_terminal)
]]
press "M-o"
t.eq(t.lua [[ return tostring(ned.keymap.lookup("<f8>").cmd) ]], "zoxide.accept_in_terminal")
t.eq(#rows(), 1, "only the directory is shown")
press "RET"
t.eq(dired_at(), plain, "RET opens the only entry")

t.file("db/rows", ("9.0 %s\n4.0 %s\n1.0 %s\n"):format(native(plain), native(other), plain))
press "M-o"
t.eq(#rows(), 2, "each directory once: " .. table.concat(rows(), " | "))
t.ok(row_of(plain, rows()) and row_of(other, rows()), "with forward slashes: " .. table.concat(rows(), " | "))
t.type "plain"
t.settle()
t.keys "RET"
t.settle()
t.proc.wait_idle(5000)
t.settle()
t.eq(dired_at(), plain, "the row opens its directory")

t.file("db/rows", "")
press "M-o"
t.expect_echo("No zoxide entries")

local failed = t.proc.script(t.file("bin/failed-zoxide", "#!/bin/sh\nexit 2\n"))
t.lua(("ned.opt.zoxide.program = %q"):format(failed))
press "M-o"
t.expect_echo("zoxide: exited with 2")
t.lua(("ned.opt.zoxide.program = %q"):format(program))

local log = t.file("db/added", "")
local visited = t.file("track/a/x.txt", "x\n")
local listed = visited:match("^(.*)/a/x.txt$") .. "/b"
t.eq(t.proc.run("mkdir", "-p", listed, root .. "/track/locked").code, 0)
if not t.windows then
  t.eq(t.proc.run("chmod", "000", root .. "/track/locked").code, 0)
end
-- Restore permissions before asserting. A mode-000 directory would prevent copying the tree.
local opened, failure = pcall(function()
  t.open(visited)
  t.lua [[ned.opt.dir.reuse_buffer = true]]
  t.open(listed)
  t.settle()
  t.proc.wait_idle(5000)
  t.keys "^"
  t.settle()
  t.proc.wait_idle(5000)
  t.open(listed)
  t.settle()
  t.proc.wait_idle(5000)
  if not t.windows then
    t.open(root .. "/track/locked")
  end
  t.settle()
  t.proc.wait_idle(5000)
end)
if not t.windows then
  t.proc.run("chmod", "700", root .. "/track/locked")
end
assert(opened, failure)
local file = assert(io.open(log))
local added = {}
for line in file:lines() do added[line] = (added[line] or 0) + 1 end
file:close()
local paths = {}
for path in pairs(added) do paths[#paths + 1] = path end
table.sort(paths)
t.eq(added[native(listed)], 2, "once per visit")
t.eq(added[native(root .. "/track")], 1, "the reused buffer visited its parent")
t.eq(table.concat(paths, "\n"), native(root .. "/track") .. "\n" .. native(root .. "/track/a") .. "\n" .. native(listed),
  "visiting and listing pass their native directories to zoxide add")

if not t.windows then
  local pipe = t.file("slow/keep", ""):gsub("/keep$", "/wait")
  t.eq(t.proc.run("mkfifo", pipe).code, 0)
  local slow = t.file("slow/zoxide", '#!/bin/sh\nexec cat "${0%/*}/wait"\n')
  t.eq(t.proc.run("chmod", "+x", slow).code, 0)
  t.lua(string.format([[ ned.opt.zoxide.program = %q ]], slow))
  t.keys "M-o"
  -- The input gate delays the first frame of a pending query.
  t.settle()
  t.ok(t.api.wait_screen("Querying zoxide directories", 5000), t.screen())
  t.ok(t.screen():find("to cancel", 1, true), t.screen())
  t.keys "C-g"
  t.proc.wait_idle(5000)
  t.settle()
  t.eq(t.lua [[ return ned.picker.session() == nil ]], true)
  t.ok(not t.screen():find("Querying zoxide directories", 1, true), t.screen())
  t.lua [[ ned.opt.zoxide.program = "zoxide" ]]
end
