-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

-- Git status and prompts distinguish names with invisible bytes and keep each name on one line.
local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
if t.windows then return end

local function write(name)
  local f = io.open(g.dir .. "/" .. name, "wb")
  if f then
    f:write(name)
    f:close()
  end
  return f ~= nil
end

write("two\nlines")
write([[two\012lines]])
write("with, comma")
-- macOS refuses names that are not UTF-8.
local bytes = write("same-" .. string.char(254)) and write("same-" .. string.char(255))
g.command("git.status")
local status = "demo"

local function unfold(heading, shown)
  g.point(status, heading)
  if not t.buffer(status):find(shown, 1, true) then t.keys "TAB" end
  g.point(status, shown)
end
g.point(status, [["two\012lines"]])
local text = t.buffer(status)
t.ok(text:find("\nwith, comma\n", 1, true), "a plain name shows as it is:\n" .. text)

local function kept(name)
  local f = io.open(g.dir .. "/" .. name, "rb")
  if f then f:close() end
  return f ~= nil
end

local function discard(shown)
  g.point(status, shown)
  g.command("git.discard")
  g.wait(function() return (t.buffer("Minibuf-1") or ""):find("Delete " .. shown .. "?", 1, true) end,
    "the question names " .. shown)
end

local literal = assert(text:find("\ntwo\\012lines\n", 1, true))
t.lua(("ned.view.current():set_selections({%d})"):format(literal))
g.command("git.discard")
g.wait(function() return (t.buffer("Minibuf-1") or ""):find([[Delete "two\\012lines"?]], 1, true) end,
  "a literal backslash is escaped")
t.keys "n"
discard([["two\012lines"]])
t.keys "y"
g.wait(function() return not kept("two\nlines") end, "the file of the row is deleted")
t.ok(kept([[two\012lines]]), "the literal name stays")
if bytes then
  g.point(status, [["same-\376"]])
  discard([["same-\377"]])
  t.keys "y"
  g.wait(function() return not kept("same-" .. string.char(255)) end, "the file asked about is deleted")
  t.ok(kept("same-" .. string.char(254)), "its lookalike is not")
end

write("tab\there")
g.git("add", "tab\there")
g.command("git.refresh")
unfold("Staged changes (", [[new file   "tab\011here"]])
discard([["tab\011here"]])
t.keys "n"
