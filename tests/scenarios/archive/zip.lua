-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: proc

-- ZIP navigation returns to the archive in Dired. Members open read-only and marked files extract.

local t = ned.test
t.area_keys()
t.lua [[ ned.opt.dir.collapse = true ]]

local first = t.file("pack/src/docs/guide.md", "# Guide\n")
local src = first:match("^(.*)/docs/guide%.md$")
local dir = src:match("^(.*)/src$")
t.file("pack/src/main.rs", "fn main() {}\n")
t.file("pack/src/notes.txt", "notes\n")
t.eq(t.proc.fixture(t.tar("bsd"), "--format", "zip", "-cf", dir .. "/pack.zip", "-C", src, "docs", "main.rs", "notes.txt").code, 0)

local listing = t.lua(([[ return ned.dir.open(%q).name ]]):format(dir))
t.settle()

local goto_name = dofile(t.root() .. "/tests/scenarios/archive/support/goto_name.lua")

local function exists(path)
  return t.proc.run("test", "-e", path).code == 0
end

local function read(path)
  local file = assert(io.open(path, "rb"))
  local text = file:read("a")
  file:close()
  return text
end

goto_name(listing, "pack.zip")
t.keys "RET"
t.settle()
local zip = "pack.zip/"
local members = t.buffer(zip)
t.ok(members, "the archive lists in a buffer of its own")
t.eq(t.lua "return ned.buffer.current().name", zip, "the listing shows in the window")
t.eq(t.lua "return ned.buffer.current().mode", "archive")
local names = {}
for name in members:gmatch("%d%d:%d%d ([^\n]+)") do
  names[#names + 1] = name
end
t.eq(table.concat(names, " "), "docs main.rs notes.txt", "directories first, then the files by name")
-- Windows tar records permissions for everyone.
t.ok(members:find(t.windows and "drwxrwxrwx" or "drwxr%-xr%-x"), "a directory's line:\n" .. members)
t.ok(t.screen():find("2 files   1 directory", 1, true), "the header line counts:\n" .. t.screen())
t.ok(t.screen():find(" docs|guide.md", 1, true), "a single entry collapses after its directory:\n" .. t.screen())

goto_name(zip, "docs")
t.keys "RET"
t.settle()
t.ok(t.buffer(zip):find(" guide.md\n", 1, true), "docs lists in place:\n" .. t.buffer(zip))
t.ok(not t.buffer(zip):find("main.rs", 1, true), "the top's members are gone")
t.keys "^"
t.settle()
t.ok(t.buffer(zip):find(" main.rs\n", 1, true), "^ lists the top again")
local point = t.lua "return ned.view.current():selections()[1].head"
t.eq(t.buffer(zip):sub(point + 1, point + 4), "docs", "point on the directory left")

goto_name(zip, "main.rs")
t.keys "RET"
t.settle()
t.eq(t.lua "return ned.buffer.current().name", "main.rs (pack.zip)")
t.eq(t.buffer("main.rs (pack.zip)"), "fn main() {}\n")
t.eq(t.lua "return ned.buffer.current().mode", "rust", "the mode its name chooses")
t.eq(t.lua "return ned.buffer.current().read_only", true, "read-only")
t.lua(("ned.view.current():set_buffer(ned.buffer.get(%q))"):format(zip))
t.settle()
t.eq(t.lua "return ned.buffer.current().name", zip)

goto_name(zip, "main.rs")
t.keys "m"
goto_name(zip, "notes.txt")
t.keys "s"
t.settle()
point = t.lua "return ned.view.current():selections()[1].head"
t.eq(t.buffer(zip):sub(point + 1, point + 9), "notes.txt", "sorting keeps point on the same member")
t.ok(t.buffer(zip):find("\n%* [^\n]* main%.rs\n"), "sorting preserves the mark")
goto_name(zip, "main.rs")
t.keys "u"
t.settle()
t.ok(not t.buffer(zip):find("\n%* "), "the selected mark was removed")
goto_name(zip, "main.rs")
t.keys "m m U"
t.settle()
t.ok(not t.buffer(zip):find("\n%* "), "all marks were removed before extraction")

goto_name(zip, "docs")
t.keys "m"
goto_name(zip, "notes.txt")
t.keys "m"
t.settle()
t.ok(t.buffer(zip):find("\n%* [^\n]* docs\n"), "docs is marked:\n" .. t.buffer(zip))
t.ok(t.screen():find("2 marked", 1, true), "the header line counts the marks:\n" .. t.screen())
t.keys "C"
t.settle()
t.type "out"
t.keys "RET"
t.settle()
for _ = 1, 200 do
  if exists(dir .. "/out/notes.txt") then
    break
  end
  t.proc.run("sleep", "0.02")
  t.settle()
end
t.eq(read(dir .. "/out/notes.txt"), "notes\n", "notes.txt is extracted")
t.eq(read(dir .. "/out/docs/guide.md"), "# Guide\n", "docs is extracted with its contents")
t.ok(not exists(dir .. "/out/main.rs"), "the member not marked stays in the archive")
t.expect_echo_match "^Extracted 2 members to .*/out/$"

t.keys "^"
t.settle()
t.eq(t.lua "return ned.buffer.current().name", listing)
point = t.lua "return ned.view.current():selections()[1].head"
t.eq(t.buffer(listing):sub(point + 1, point + 8), "pack.zip", "point on the archive")
