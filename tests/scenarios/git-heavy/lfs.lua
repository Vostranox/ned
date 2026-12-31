-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git
-- Gutter actions preserve hydrated LFS data when Git can supply only the pointer.

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-heavy/support/driver.lua")
local git = h.git
local path = h.dir .. "/data.csv"
local contents = "item,count\nfirst,1\nsecond,2\n"
local oid = "b1c3e68a1372e4822234698bae3276be9137939a0285c0f9aafdea9ea6ede9bb"
local pointer = "version https://git-lfs.github.com/spec/v1\noid sha256:" .. oid .. "\nsize " .. #contents
t.file(h.dir .. "/.git/info/attributes", "data.csv filter=lfs diff=lfs merge=lfs -text\n")
if t.git.git(h.dir, "lfs", "version").code == 0 then
  git("config", "filter.lfs.process", "git-lfs filter-process")
  git("config", "filter.lfs.required", "true")
else
  -- Simulate LFS without git-lfs. Skipping smudge returns the pointer even with a local object.
  local object = ".git/lfs/objects/b1/c3/" .. oid
  t.file(h.dir .. "/" .. object, contents)
  t.file(h.dir .. "/.git/pointer", pointer .. "\n")
  git("config", "filter.lfs.clean", "while IFS= read -r line; do printf '%s\\n' \"$line\"; done <.git/pointer")
  git("config", "filter.lfs.smudge", [[if test -n "$GIT_LFS_SKIP_SMUDGE"; then
    while IFS= read -r line; do printf '%s\n' "$line"; done
  else
    while IFS= read -r line; do printf '%s\n' "$line"; done <]] .. object .. "\nfi")
end
t.file(path, contents)
git("add", "data.csv")
git("commit", "-qm", "Track a CSV with LFS")
t.eq(git("show", "HEAD:data.csv"), pointer)
t.eq(git("cat-file", "--filters", "HEAD:data.csv"), contents:sub(1, -2))
t.eq(git("status", "--porcelain"), "")
t.open(path)
local function bars()
  return t.lua [[return #ned.decor.namespace("git-gutter"):get(ned.buffer.current())]]
end
h.wait(function()
  return bars() > 0 or (t.buffer("Messages") or ""):find("LFS base unavailable", 1, true)
end, "read the LFS base")
local marks = bars()
for _, keys in ipairs({ "C-x v n", "C-x v S" }) do
  h.press(keys)
  if t.screen():find("Revert current hunk", 1, true) then h.press "y" end
  t.eq(h.bytes("data.csv"), contents, "saved bytes after " .. keys)
  t.eq(git("show", ":data.csv"), pointer, "index after " .. keys)
  t.ok((t.echo() or ""):find("LFS base unavailable", 1, true), t.screen())
end
t.eq(marks, 0, "a hydrated CSV has no pointer hunk")
