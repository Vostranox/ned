-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Copy and rename ask about the link itself even if its target is missing.
local t = ned.test
t.scheme "ned-adv360"
local source = t.file("docs/source.txt", "mine")
local link = source:gsub("source%.txt$", "link.txt")
local missing = source:gsub("source%.txt$", "missing.txt")
t.symlink(missing, link)
t.open(t.file("notes.txt", "docs/source.txt\n"))

local function act(key, answer, swap, destination)
  t.lua "ned.view.current():set_selections({ 1 })"
  t.keys "C-."
  t.settle()
  t.keys(key)
  t.settle()
  t.keys "M-> C-k"
  t.type(destination or link)
  t.keys "RET"
  t.settle()
  t.ok(t.screen():gsub("%s", ""):find("alreadyexists", 1, true), t.screen())
  if swap then
    assert(os.rename(source, source .. "." .. key))
    t.file("docs/source.txt", "substitute")
  end
  t.keys(answer)
  t.settle()
end

act("r", "n")
act("c", "n")
act("c", "y")
local file = assert(io.open(link, "rb"))
t.eq(file:read("a"), "mine")
file:close()
t.eq(io.open(missing, "rb"), nil, "the missing target was left alone")

for _, key in ipairs { "c", "r" } do
  act(key, "y", true)
  local kept = assert(io.open(link, "rb"))
  t.eq(kept:read("a"), "mine", "a different source cannot overwrite the destination")
  kept:close()
  assert(os.remove(source))
  assert(os.rename(source .. "." .. key, source))
end

-- Copy follows an unchanged link, so its referent must survive the question too.
local alias = source:gsub("source%.txt$", "alias.txt")
t.symlink(source, alias)
t.open(t.file("alias-note.txt", "docs/alias.txt\n"))
act("c", "y", true)
local kept = assert(io.open(link, "rb"))
t.eq(kept:read("a"), "mine")
kept:close()
act("c", "y")
local copied = assert(io.open(link, "rb"))
t.eq(copied:read("a"), "substitute", "a fresh selection copies the new target")
copied:close()
act("c", "y", false, alias) -- Copying a link onto itself must leave the link intact.
act("r", "y", true)
t.file("docs/source.txt", "changed again")
local renamed = assert(io.open(link, "rb"))
t.eq(renamed:read("a"), "changed again", "rename moved the link itself")
renamed:close()

-- The source can change while Act still waits for the action key.
t.open "notes.txt"
t.lua "ned.view.current():set_selections({ 1 })"
t.keys "C-."
t.settle()
assert(os.rename(source, source .. ".old"))
local child = t.file("docs/source.txt/keep", "child")
t.keys "r"
t.settle()
t.keys "M-> C-k"
t.type(source .. ".new")
t.keys "RET"
t.settle()
local untouched = assert(io.open(child, "rb"))
t.eq(untouched:read("a"), "child", "the substituted directory stayed in place")
untouched:close()
