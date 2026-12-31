-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: clip, proc

-- Buffer commands ask before discarding edits and keep the original path after a failed Save As.

local t = ned.test
t.area_keys()
t.config [[
  ned.keymap.set("global", "<f5>", "buffer.kill_current")
  ned.keymap.set("global", "<f6>", "buffer.kill_others")
  ned.keymap.set("global", "<f7>", "buffer.rename")
  ned.keymap.set("global", "<f8>", "path.copy_full")
  ned.keymap.set("global", "<f10>", "path.copy_name")
  ned.keymap.set("global", "<f11>", "act.copy_relative_path")
  ned.keymap.set("global", "<f12>", "edit.yank_pop")
  ned.keymap.set("global", "<f9>", "buffer.kill_matching")
]]

local function state()
  return t.ext("clip", "state")
end

local function exists(name)
  return t.lua(string.format("return ned.buffer.get(%q) ~= nil", name))
end

local path = t.file("a.txt", "alpha\n")
t.open(path)
t.type "new "
t.keys "<f5>"
t.ok(t.screen():find("Buffer a.txt modified; kill anyway? (y, n, s)", 1, true), "the question shows")
t.keys "n"
t.eq(exists("a.txt"), true, "`n` keeps the buffer")
t.keys "C-x k RET"
t.keys "s"
t.eq(exists("a.txt"), false, "`s` saved it, then killed it")
t.open(path)
t.expect_text("a.txt", "new alpha\n")
t.keys "<f5>"
t.eq(exists("a.txt"), false, "an unmodified buffer goes without a question")

t.keys "C-x k"
t.type "Messages"
t.keys "RET"
t.expect_echo "Messages keeps the editor's messages"

t.open(t.file("b.txt", "b\n"))
t.lua [[ ned.buffer.create { name = "kept notes", kind = "notes" } ]]
t.lua [[ ned.opt.buffers.kill_others_keep = { "scratch", "quake", "running", "notes" } ]]
local c = t.file("c.txt", "c\n")
t.open(c)
t.keys "<f6>"
t.expect_echo "Killed 1 buffer(s); kept scratch, kept notes."
t.eq(exists("b.txt"), false)
t.eq(exists("c.txt"), true, "the shown buffer stays")
t.eq(exists("scratch"), true)
t.eq(exists("kept notes"), true, "its kind is kept")
t.lua [[ ned.opt.buffers.kill_others_keep = { "scratch", "quake", "running" } ]]

t.keys "<f7>"
t.type "scratch"
t.keys "RET"
t.ok(t.screen():find("‘scratch’ is taken by", 1, true), t.screen())
t.keys "C-a C-k"
t.type "renamed"
t.keys "RET"
t.eq(exists("renamed"), true)

t.keys "<f8>"
t.eq(state().ring[1], c)
t.expect_echo("Copied " .. c)

t.open(t.file("d.txt", "d\n"))
t.keys "C-x C-b"
t.eq(exists("Buffer List"), true)
local list = t.buffer "Buffer List"
t.ok(list:find("d.txt", 1, true), "the list names d.txt")
t.ok(list:find("renamed", 1, true), "and the renamed buffer")
t.eq(t.lua("return ned.buffer.current().name"), "Buffer List")
local row = t.screen():match("[^\n]*renamed[^\n]*")
t.ok(row and not row:match("^%s*%d+%s"), "no line numbers in the buffer list\n" .. t.screen())
t.lua [[
  local b = ned.buffer.current()
  local at = b:text():find("renamed", 1, true)
  ned.view.current():set_selections({ at - 1 })
]]
t.keys "d x"
t.eq(exists("renamed"), false, "`d` then `x` killed it")
t.eq(exists("d.txt"), true)

t.keys "C-x o"
t.open(t.file("e1.txt", "e\n"))
t.open(t.file("e2.txt", "e\n"))
t.keys "<f9>"
t.ok(t.screen():find("Files", 1, true), "the groups show, with their counts:\n" .. t.screen())
t.type "Files"
t.keys "RET"
-- The regexp also searches full paths, so match only the current buffer's name.
t.type "^e2\\.txt$"
t.keys "RET"
t.expect_echo "Killed 0 buffer(s)."
t.eq(exists("e2.txt"), true, "never the current buffer")
t.eq(exists("e1.txt"), true, "the previous buffer did not match")
t.keys "C-x <left> <f9>"
t.type "Files"
t.keys "RET"
t.type "^e"
t.keys "RET"
t.eq(exists("e1.txt"), true)
t.eq(exists("e2.txt"), false)

t.keys "C-x C-w"
t.type "written.txt"
t.keys "RET"
t.eq(exists("written.txt"), true)
t.expect_text("written.txt", "e\n")


t.lua [[ ned.buffer.create { name = "foo", kind = "notes" } ]]
t.lua [[ ned.buffer.create { name = "bar", kind = "drafts" } ]]
t.lua [[ ned.buffer.create { name = "baz", kind = "notes", keep = true } ]]
t.keys "<f9>"
t.type "notes, drafts, messages"
t.keys "RET RET"
t.expect_echo "Killed 3 buffer(s); kept baz."
t.eq(exists("kept notes"), false, "a kind kills every buffer of it")
t.eq(exists("foo"), false)
t.eq(exists("bar"), false)
t.eq(exists("baz"), true, "its keep")
t.eq(exists("Messages"), true, "never `Messages`")

t.open(t.file("plain.txt", ""))
t.type "ab"
t.keys "M-x"
t.type "buffer_list.mark_kill"
t.settle()
t.eq(t.lua "return ned.picker.session().current", nil, "the command is hidden outside its place")
t.keys "<f6>"
t.settle()
t.eq(t.lua "return ned.picker.session().current", "buffer_list.mark_kill", "show all reaches the refusal")
t.keys "RET"
t.expect_echo "No buffer on this line"
t.expect_text("plain.txt", "ab")
t.keys "C-/"
t.expect_text("plain.txt", "", "the undo history is intact")

local function disk(path)
  local f = io.open(path, "r")
  local text = f and f:read("a")
  if f then f:close() end
  return text
end
local dir = t.file("sub/keep.txt", "")
dir = dir:sub(1, #dir - #"keep.txt")
local source = t.file("w.txt", "words\n")
t.open(source)
t.keys "C-x C-w C-a C-k"
t.type(dir)
t.keys "RET"
t.eq(disk(dir .. "w.txt"), "words\n", "written into the directory")

local other = t.file("other.txt", "other\n")
t.keys "C-x C-w C-a C-k"
t.type(other)
t.keys "RET n"
t.eq(disk(other), "other\n", "a no writes nothing")
t.keys "C-x C-w C-a C-k"
t.type(other)
t.keys "RET y"
t.eq(disk(other), "words\n", "the unmodified buffer was written over the file")
t.type "new "
local third = t.file("third.txt", "third\n")
t.keys "C-x C-w C-a C-k"
t.type(third)
t.keys "RET y"
t.eq(disk(third), "new words\n", "the confirmed overwrite of a modified buffer")

t.type "still "
t.keys "C-u C-x C-w C-a C-k"
t.type(third .. "/child.txt")
t.keys "RET"
t.eq(t.lua("return ned.buffer.current().name"), "third.txt", "the failed write kept the visited file")
t.lua [[ ned.buffer.current().kind = "hex" ]]
t.keys "C-x C-s"
t.eq(disk(third), "new still words\n", "ordinary Save uses the original binding even after a kind change")

local lines = t.file("lines.txt", "one\ntwo\nthree\nfour\n")
t.open(lines)
local function copied_with(heads, region)
  t.lua(([[ ned.view.current():set_selections(%s, { region = %q }) ]]):format(heads, region))
  t.keys "<f8>"
  local copied = state().ring[1]
  t.eq(t.ext("clip", "clipboard"), copied, "the clipboard and kill ring agree")
  t.expect_echo("Copied " .. copied)
  return copied
end
t.eq(copied_with("{ { mark = 4, head = 7 } }", "active"), lines .. ":2", "one line")
t.eq(copied_with("{ { mark = 5, head = 10 } }", "active"), lines .. ":2-3", "two lines")
t.eq(copied_with("{ { mark = 0, head = 14 } }", "active"), lines .. ":1-3", "up to the fourth line's start")
t.eq(copied_with("{ { mark = 14, head = 4 } }", "active"), lines .. ":2-3", "backwards")
t.eq(copied_with("{ { mark = 4, head = 7 } }", "inactive"), lines, "no region, no lines")

local range = copied_with("{ { mark = 4, head = 14 } }", "active")
t.open(c)
t.keys "C-x C-f C-y RET"
t.eq(state().head, 4)
t.eq(state().mark, 14)
t.eq(state().active, true)
t.keys "<f8>"
t.eq(state().ring[1], range)
t.keys "<f10>"
t.eq(t.ext("clip", "clipboard"), "lines.txt:2-3")
t.expect_echo "Copied lines.txt:2-3"

t.open(t.file("pasted.txt", ""))
t.keys "<f12>"
t.type(range)
t.keys "RET"
t.expect_text("pasted.txt", range)

local self = t.file("self.txt", "self.txt\nsecond\n")
t.open(self)
t.lua [[ ned.view.current():set_selections({ { head = 1, mark = 12 } }, { region = "active" }) ]]
t.keys "<f11>"
t.eq(state().ring[1], "self.txt:1-2")
t.ok(t.echo() ~= "Copied self.txt:1-2")

if not t.windows then
  local canonical = t.file("canonical.txt", "canonical.txt\nsecond\n")
  local link = canonical:gsub("canonical%.txt$", "link.txt")
  t.eq(t.proc.run("ln", "-s", canonical, link).code, 0)
  t.open(link)
  t.lua [[ ned.view.current():set_selections({ { head = 1, mark = 16 } }, { region = "active" }) ]]
  t.keys "<f11>"
  t.eq(state().ring[1], "canonical.txt:1-2", "the canonical name of the visited link")
end
