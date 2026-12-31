-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Resolving individual diff3 conflicts from status leaves pending buffer decisions alone.
-- ext: git, watch

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("linear")
local function git(...)
  local r = t.git.git(dir, ...)
  t.eq(r.code, 0, table.concat({ ... }, " ") .. ": " .. tostring(r.stderr))
end

local lines = {}
for n = 1, 40 do
  lines[n] = "line " .. n
end
local function change(branch)
  lines[2] = "line 2 on " .. branch
  lines[30] = "line 30 on " .. branch
  t.file(dir .. "/a.txt", table.concat(lines, "\n") .. "\n")
  git("commit", "-q", "-a", "-m", "Change lines on " .. branch)
end

git("checkout", "-q", "-b", "topic")
change("topic")
git("checkout", "-q", "main")
change("main")
t.file(dir .. "/.gitattributes", "a.txt conflict-marker-size=12\n")
local merge = t.git.git(dir, "-c", "merge.conflictStyle=diff3", "merge", "topic")
t.eq(merge.code, 1, "the merge stops on the conflicts: " .. tostring(merge.stderr))

local function on_disk()
  local f = assert(io.open(dir .. "/a.txt", "rb"))
  local text = f:read("a")
  f:close()
  return text
end

local function status()
  return "\n" .. (t.buffer("linear") or "")
end

local function at(text, from)
  local s = status()
  local found = s:find(text, s:find(from or "", 1, true) or 1, true)
  t.ok(found, "no " .. text .. " in:\n" .. s)
  local start = s:sub(1, found):match(".*\n()") or 1
  t.lua(("ned.view.current():set_selections({%d})"):format(start - 2))
end

local original = on_disk()
local _, bases = original:gsub(("|"):rep(12), "")
t.eq(bases, 2, "both conflicts include their base")
t.ok(original:find("line 2 on topic", 1, true) and original:find("line 30 on topic", 1, true),
  "both topic changes appear in the conflicts:\n" .. original)
t.open(dir .. "/b.py")
t.keys "M-x git.status_dwim RET"
t.git.wait(20000)
t.settle()
for _ = 1, 3 do
  if status():find("line 30 on topic", 1, true) then
    break
  end
  at(status():find("\n[%w ]*a%.txt") and "a.txt" or "Unstaged changes")
  t.keys "TAB"
  t.git.wait(20000)
  t.settle()
end
t.ok(status():find("line 30 on topic", 1, true), "the conflicts show:\n" .. status())
t.ok(not t.buffer("a.txt"), "no buffer visits a.txt")

at("a.txt")
t.keys "M-x"
t.type "git.conflict_keep_upper"
t.keys "RET"
t.git.wait(20000)
t.settle()
t.ok((t.echo() or ""):find("not in a conflict", 1, true), "outside a conflict it refuses: " .. tostring(t.echo()))
t.eq(on_disk(), original, "refusing at the heading leaves both conflicts unchanged")

local keys = {
  ["C-m o"] = "git.conflict_keep_upper",
  ["C-m t"] = "git.conflict_keep_lower",
  ["C-m b"] = "git.conflict_keep_both",
  ["C-m B"] = "git.conflict_keep_base",
  ["C-m c"] = "git.conflict_keep_current",
  ["C-m a"] = "git.conflict_keep_all",
}
for k, cmd in pairs(keys) do
  t.eq(t.lua(("return ned.keymap.lookup(%q).cmd"):format(k)), cmd, k)
end
t.eq(t.lua [[ return ned.keymap.lookup("RET").cmd ]], "git.visit_other", "RET still visits: C-m is its own")
for _, k in ipairs { "C-c m u", "C-c m l", "C-c m a", "C-c m b", "C-c m c" } do
  t.eq(t.lua(("return ned.keymap.lookup(%q).cmd"):format(k)), nil, k .. " is unbound")
end

at("line 30 on topic")
t.keys "C-m t"
for _ = 1, 50 do
  t.git.wait(200)
  t.settle()
  if not on_disk():find("line 30 on main", 1, true) then
    break
  end
end
local text = on_disk()
t.ok(text:find("\nline 29\nline 30 on topic\nline 31\n", 1, true), "the lower version is saved:\n" .. text)
t.ok(text:find("<<<<<<<", 1, true) and text:find("line 2 on main", 1, true), "the first conflict stays")
t.ok(not t.buffer("a.txt"), "the buffer the command visited goes")

for _ = 1, 50 do
  if not status():find("line 30 on main", 1, true) then
    break
  end
  t.git.wait(200)
  t.settle()
end
at("line 2 on topic")
t.keys "C-m b"
for _ = 1, 50 do
  t.git.wait(200)
  t.settle()
  if not on_disk():find("<<<<<<<", 1, true) then
    break
  end
end
text = on_disk()
t.ok(text:find("^line 1\nline 2 on main\nline 2 on topic\nline 3\n"), "both versions, no base:\n" .. text)

local path = dir .. "/a.txt"
t.file(path, original)
t.open(path)
t.settle()
t.lua [[ local b = ned.buffer.current(); b:insert(#b:text(), "mine\n") ]]
local outside = original .. "outside\n"
t.file(path, outside)
t.ext("watch", "inject", path, "modified")
t.ok(t.ext("watch", "wait_idle"))
t.settle()
t.ok(t.lua [[ return table.concat(ned.buffer.get("a.txt").minors, " ") ]]:find("changed-on-disk", 1, true))
t.lua [[ ned.view.current():set_buffer(ned.buffer.get("linear")) ]]
t.keys "g"
t.git.wait(20000)
t.settle()
t.keys "M-4"
t.git.wait(20000)
t.settle()
at("line 2 on topic")
t.keys "C-m b"
t.git.wait(20000)
t.settle()
t.eq(on_disk(), outside)
t.expect_echo "a.txt has unsaved changes: save or undo them first"
t.eq(t.buffer("a.txt"), original .. "mine\n", "the entire unsaved conflict stays")
t.eq(t.lua [[ return ned.buffer.get("a.txt").modified ]], true)
