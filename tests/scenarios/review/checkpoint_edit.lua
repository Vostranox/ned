-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- Committing two edited hunks can succeed for one file and fail for the other.
local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")
local function write(name, text)
  local f = assert(io.open(dir .. "/" .. name .. ".txt", "wb"))
  f:write(text .. "\n")
  f:close()
end
local function wait_for(key)
  for _ = 1, 200 do
    if t.lua("return " .. key) then return end
    t.git.wait(100)
  end
  error("no " .. key)
end
local function checkpoint()
  t.lua(([[
    taken = nil
    ned.spawn(function() taken = ned.checkpoint.create { path = %q }.ref end)
  ]]):format(dir))
  wait_for "taken"
end
local function open_review(name)
  t.open(dir .. "/" .. name .. ".txt")
  t.settle()
  t.lua [[
    opened = nil
    ned.spawn(function() opened = ned.review.open {}.buffer end)
  ]]
  wait_for "opened"
end

write("left", "old left")
write("right", "old right")
checkpoint()
write("left", "left")
write("right", "right")
open_review("right")
t.lua [[
  ned.buffer.get("right.txt"):insert(0, "mine ")
]]
t.keys "M-a"
t.settle()
local ok, why = t.config [[
  ned.on("buffer.pre_save", function()
    if closing then
      local view = closing
      closing = nil
      aborted, abort_error = pcall(ned.command.run, "review.abort", {}, { view = view })
      finished, finish_error = pcall(ned.command.run, "review.finish", {}, { view = view })
    end
  end)
]]
t.ok(ok, why)
t.lua [[ closing = ned.view.current() ]]
for _, name in ipairs { "left", "right" } do
  t.lua(([[
    local text = "+" .. %q
    local at = assert(ned.buffer.current():text():find(text .. "\n", 1, true))
    ned.view.current():set_selections({ at + #text - 1 })
  ]]):format(name))
  t.keys "t"
  t.type " edited"
  t.keys "ESC"
end
t.keys "C-c C-c"
t.ok(t.git.wait(20000))
t.settle()
t.expect_echo_match("1 refused")
t.ok(t.lua [[ return ned.buffer.current():text():find("+right edited\n", 1, true) ~= nil ]],
  "the refused text stays in the review")
t.keys "M-a"
local function counts()
  return t.lua [[
    for _, d in ipairs(ned.decor.namespace("review"):get(ned.buffer.current())) do
      if d.kind == "eol" and d.text:find("pending", 1, true) then return d.text end
    end
  ]]
end
for _ = 1, 200 do
  t.git.wait(100)
  t.settle()
  if counts() and not counts():find("0 kept", 1, true) then break end
end
t.expect_text("left.txt", "left edited\n")
t.eq(t.lua "return aborted", false)
t.eq(t.lua "return finished", false)
t.ok(t.lua [[ return tostring(abort_error):find("still busy", 1, true) ~= nil
                  and tostring(finish_error):find("still busy", 1, true) ~= nil ]])
t.expect_text("right.txt", "mine right\n")
t.eq(counts(), "1 pending, 1 kept, 0 rejected")

local function disk(name)
  local f = assert(io.open(dir .. "/" .. name .. ".txt", "rb"))
  local text = f:read("a")
  f:close()
  return text
end
ok, why = t.config [[
  ned.on("buffer.pre_save", function()
    if keep_in then
      local view = keep_in
      keep_in = nil
      local at = assert(view.buffer:text():find("modified   alias.txt", 1, true))
      view:set_selections({ at - 1 })
      kept_while_saving, keep_error = pcall(ned.command.run, "review.keep", {}, { view = view })
    end
    if race then
      local path = race
      race = nil
      ned.fs.write(path, "outside\n")
    end
  end)
]]
t.ok(ok, why)
local function go(name)
  t.lua(([[
    local at = assert(ned.buffer.current():text():find("modified   " .. %q .. ".txt", 1, true))
    ned.view.current():set_selections({at - 1})
  ]]):format(name))
end
local function reject()
  t.keys "k y"
  t.ok(t.git.wait(20000))
  t.settle()
end
local function fail_save(name, original)
  t.lua(("race = %q"):format(dir .. "/" .. name .. ".txt"))
  go(name)
  reject()
  t.expect_text(name .. ".txt", original or ("old " .. name .. "\n"))
  t.eq(disk(name), "outside\n")
end
fail_save("left")
t.eq(counts(), "1 pending, 0 kept, 1 rejected")
t.lua [[ ned.buffer.get("right.txt"):delete(0, 5) ]]
go("right")
reject()
t.expect_text("right.txt", "old right\n")
t.eq(disk("left"), "outside\n")
go("left")
local help = t.lua [[ return ned.command.describe("review.reject").doc ]]
t.ok(help:find("retry a failed save", 1, true), help)
t.keys "k"
t.settle()
t.eq(disk("left"), "outside\n")
t.expect_text("left.txt", "old left\n")
t.eq(t.lua [[ return ned.buffer.get("left.txt").modified ]], true)
t.eq(counts(), "0 pending, 0 kept, 2 rejected")
t.keys "C-c C-k"
t.settle()

for _, action in ipairs { "finish", "abort", "retry", "gone", "encoding" } do
  write(action, "old " .. action)
  checkpoint()
  write(action, action)
  open_review(action)
  t.keys "g S"
  t.ok(t.git.wait(20000))
  t.settle()
  t.eq(counts(), "0 pending, 1 kept, 0 rejected")
  fail_save(action)
  if action == "gone" then
    t.lua [[ ned.spawn(function() ned.buffer.get("gone.txt"):kill() end) ]]
    wait_for [[ned.buffer.get("gone.txt") == nil]]
  elseif action == "encoding" then
    t.lua [[ ned.view.current():set_buffer(ned.buffer.get("encoding.txt")) ]]
    t.keys "C-c m u"
    t.settle()
    t.lua [[ ned.spawn(function() ned.command.run("file.set_encoding", { "utf-16le" }) end) ]]
    t.settle()
    t.expect_echo "The buffer is saved in UTF-16 LE with BOM from now on"
    t.lua [[ ned.view.current():set_buffer(ned.buffer.get(opened)) ]]
    go(action)
  else
    t.lua(([[ ned.buffer.get(%q):insert(0, "mine\n") ]]):format(action .. ".txt"))
  end
  if action == "retry" or action == "gone" or action == "encoding" then
    t.keys "k"
    t.settle()
    t.expect_echo_match(action .. "%.txt was not saved")
    t.keys "k"
    t.settle()
    t.expect_echo_match("Nothing left to reject here")
  end
  if action == "finish" then
    t.keys "C-c C-c"
    t.settle()
    t.expect_echo "finish.txt is not saved: its rejected change is still on disk"
    t.eq(counts(), "0 pending, 0 kept, 1 rejected")
  end
  t.keys "C-c C-k"
  wait_for "ned.buffer.get(opened) == nil"
  if action == "encoding" then
    t.expect_text("encoding.txt", "old encoding\n")
  elseif action ~= "gone" then
    t.expect_text(action .. ".txt", "mine\nold " .. action .. "\n")
  end
  t.eq(disk(action), "outside\n")
end

local middle = string.rep("\nunchanged", 12) .. "\n"
write("pair", "old first" .. middle .. "old last")
checkpoint()
write("pair", "first" .. middle .. "last")
open_review("pair")
local function hunk(text)
  t.lua(([[
    local at = assert(ned.buffer.current():text():find(%q, 1, true))
    ned.view.current():set_selections({at - 1})
  ]]):format("+" .. text .. "\n"))
end
hunk("first")
reject()
hunk("last")
reject()
t.eq(disk("pair"), "old first" .. middle .. "old last\n")
t.lua(("race = %q"):format(dir .. "/pair.txt"))
t.keys "u"
t.settle()
t.eq(disk("pair"), "outside\n")
hunk("first")
t.keys "k"
t.settle()
t.expect_echo_match("Nothing left to reject here")
t.eq(disk("pair"), "outside\n")
hunk("last")
t.keys "u"
t.settle()
t.eq(disk("pair"), "outside\n")
t.expect_text("pair.txt", "old first" .. middle .. "last\n")
t.keys "C-c C-k"
t.settle()

-- A failed write and its retry preserve the rejected line's trailing blanks.
write("trim", "old trim  ")
checkpoint()
write("trim", "trim")
open_review("trim")
fail_save("trim", "old trim  \n")
t.keys "k"
t.settle()
t.eq(disk("trim"), "outside\n")
t.expect_text("trim.txt", "old trim  \n")
assert(os.remove(dir .. "/trim.txt"))
t.keys "k"
t.settle()
t.eq(io.open(dir .. "/trim.txt", "rb"), nil, "retry cannot recreate the missing file")
t.keys "C-c C-k"
t.settle()

write("cleanup", "old trim  ")
checkpoint()
write("cleanup", "trim")
open_review("cleanup")
go("cleanup")
reject()
t.eq(disk("cleanup"), "old trim  \n")
t.keys "u"
t.settle()
t.eq(disk("cleanup"), "trim\n")
t.eq(counts(), "1 pending, 0 kept, 0 rejected")
t.keys "C-c C-k"
t.settle()

write("legacy", "caf\xe9")
write("unsaved", "caf\xe9")
checkpoint()
write("legacy", "tea")
write("unsaved", "tea")
t.open(dir .. "/unsaved.txt")
t.settle()
open_review("legacy")
t.lua [[ ned.buffer.get("unsaved.txt"):insert(0, "mine\n") ]]
go("legacy")
reject()
t.eq(disk("legacy"), "caf\xe9\n")
t.expect_text("legacy.txt", "caf\\351\n")
t.eq(t.lua [[ return ned.buffer.get("legacy.txt").modified ]], false)
t.keys "u"
t.ok(t.git.wait(20000))
t.settle()
t.eq(disk("legacy"), "tea\n")
t.expect_text("legacy.txt", "tea\n")
go("unsaved")
reject()
t.expect_echo_match("unsaved%.txt cannot be edited here")
t.eq(disk("unsaved"), "tea\n")
t.expect_text("unsaved.txt", "mine\ntea\n")
t.eq(counts(), "2 pending, 0 kept, 0 rejected")
t.keys "C-c C-k"
t.settle()

-- Only the second block changed. The first is now at the second's old line.
local function blocks(first, second)
  local lines = {}
  for i = 1, 50 do lines[i] = "line " .. i end
  for _, at in ipairs { 20, 40 } do
    for i = -3, 3 do lines[at + i] = "copy " .. i end
  end
  lines[20], lines[40] = first, second
  return table.concat(lines, "\n")
end
local prefix = string.rep("inserted\n", 20)
write("unopened", blocks("X", "X"))
checkpoint()
write("unopened", prefix .. blocks("X", "Y"))
open_review("cleanup")
hunk("Y")
reject()
t.eq(disk("unopened"), prefix .. blocks("X", "X") .. "\n")
t.keys "u"
t.ok(t.git.wait(20000))
t.settle()
t.eq(disk("unopened"), prefix .. blocks("X", "Y") .. "\n")
t.keys "C-c C-k"
t.settle()

-- The buffer opens after Git has already removed the prefix.
write("late", blocks("old", "new"))
checkpoint()
write("late", prefix .. blocks("new", "new"))
open_review("cleanup")
hunk("inserted")
reject()
t.eq(disk("late"), blocks("new", "new") .. "\n")
t.open(dir .. "/late.txt")
t.settle()
t.lua [[ ned.view.current():set_buffer(ned.buffer.get(opened)) ]]
hunk("new")
reject()
t.eq(disk("late"), blocks("old", "new") .. "\n")
go("late")
t.keys "u"
t.ok(t.git.wait(20000))
t.settle()
t.eq(disk("late"), prefix .. blocks("new", "new") .. "\n")
t.expect_text("late.txt", disk("late"))
t.eq(counts(), "2 pending, 0 kept, 0 rejected")
t.keys "C-c C-k"
t.settle()

write("copies", blocks("X", "X"))
checkpoint()
write("copies", prefix .. blocks("X", "Y"))
open_review("copies")
hunk("Y")
reject()
t.eq(disk("copies"), prefix .. blocks("X", "X") .. "\n")
t.keys "u"
t.settle()
t.eq(disk("copies"), prefix .. blocks("X", "Y") .. "\n")
hunk("Y")
reject()
t.lua [[ ned.buffer.get("copies.txt"):insert(0, "mine\n") ]]
t.keys "u"
t.settle()
t.expect_text("copies.txt", "mine\n" .. prefix .. blocks("X", "Y") .. "\n")
t.eq(disk("copies"), prefix .. blocks("X", "X") .. "\n")
hunk("Y")
reject()
t.lua [[
  local b = ned.buffer.get("copies.txt")
  local at = assert(b:text():find("X\ncopy 1\ncopy 2\ncopy 3\nline 44", 1, true))
  b:insert(at - 1, "my ")
]]
t.keys "u"
t.settle()
t.expect_text("copies.txt", "mine\n" .. prefix .. blocks("X", "my X") .. "\n")
t.eq(counts(), "1 pending, 0 kept, 1 rejected")
t.keys "C-c C-k"
t.settle()

write("conflict", blocks("old", "new"))
checkpoint()
write("conflict", blocks("new", "new"))
open_review("conflict")
t.lua [[
  local b = ned.buffer.get("conflict.txt")
  local at = assert(b:text():find("new", 1, true)) - 1
  b:replace(at, at + 3, "mine")
  ned.spawn(function() b:save() end)
]]
t.settle()
hunk("new")
reject()
t.expect_text("conflict.txt", blocks("mine", "new") .. "\n")
t.eq(disk("conflict"), blocks("mine", "new") .. "\n")
t.eq(counts(), "1 pending, 0 kept, 0 rejected")
t.keys "C-c C-k"
t.settle()

write("closed", blocks("old", "new"))
checkpoint()
write("closed", blocks("new", "new"))
open_review("conflict")
write("closed", blocks("mine", "new"))
hunk("new")
reject()
t.eq(disk("closed"), blocks("mine", "new") .. "\n")
t.eq(counts(), "1 pending, 0 kept, 0 rejected")
t.keys "C-c C-k"
t.settle()

write("twins", blocks("X", "X"))
checkpoint()
write("twins", blocks("Y", "Y"))
open_review("twins")
local function undo_twins()
  t.lua [[
    local view, review = ned.view.current(), ned.buffer.current()
    local b = ned.buffer.get("twins.txt")
    view:set_buffer(b)
    b:undo()
    view:set_buffer(review)
  ]]
end
t.lua [[
  local b = ned.buffer.get("twins.txt")
  b:replace(0, b:len(), "temporary\n")
]]
t.settle()
undo_twins()
t.settle()
t.eq(t.lua [[ return ned.buffer.get("twins.txt").modified ]], false)
t.keys "g"
t.ok(t.git.wait(20000))
t.settle()
hunk("Y")
reject()
t.eq(disk("twins"), blocks("X", "Y") .. "\n")
undo_twins()
t.lua [[ ned.spawn(function() ned.buffer.get("twins.txt"):save() end) ]]
t.settle()
t.eq(disk("twins"), blocks("Y", "Y") .. "\n")
t.keys "C-c C-c"
t.ok(t.git.wait(20000))
t.settle()
t.expect_echo_match("worktree changed")
t.eq(counts(), "1 pending, 0 kept, 1 rejected")
t.keys "g"
t.ok(t.git.wait(20000))
t.settle()
t.eq(counts(), "2 pending, 0 kept, 0 rejected")
hunk("Y")
reject()
t.eq(disk("twins"), blocks("X", "Y") .. "\n")
t.keys "g"
t.ok(t.git.wait(20000))
t.settle()
t.eq(counts(), "1 pending, 0 kept, 0 rejected")
hunk("Y")
reject()
t.eq(disk("twins"), blocks("X", "X") .. "\n")
t.keys "C-c C-c"
wait_for "ned.buffer.get(opened) == nil"
t.settle()
open_review("twins")
t.ok(t.lua [[ return ned.buffer.current():text():find("No change.", 1, true) ~= nil ]])
t.keys "C-c C-k"
t.settle()

write("part", "first" .. middle .. "last")
checkpoint()
write("part", "FIRST" .. middle .. "LAST")
open_review("part")
hunk("FIRST")
t.keys "s"
t.lua [[ ned.buffer.get("part.txt"):insert(0, "mine\n") ]]
hunk("LAST")
reject()
t.keys "C-c C-c"
t.settle()
t.expect_echo "part.txt is not saved: its rejected change is still on disk"
t.eq(counts(), "0 pending, 1 kept, 1 rejected")
t.expect_text("part.txt", "mine\nFIRST" .. middle .. "last\n")
t.eq(disk("part"), "FIRST" .. middle .. "LAST\n")
t.keys "u"
t.settle()
t.expect_text("part.txt", "mine\nFIRST" .. middle .. "LAST\n")
t.keys "C-c C-k"
t.settle()

write("partial", "first" .. middle .. "last")
checkpoint()
write("partial", "FIRST" .. middle .. "LAST")
open_review("partial")
hunk("FIRST")
t.keys "s"
hunk("LAST")
reject()
t.keys "C-c C-c"
wait_for "ned.buffer.get(opened) == nil"
t.eq(disk("partial"), "FIRST" .. middle .. "last\n")

-- Keep both conversions visible to Git even with automatic checkout conversion enabled.
local attrs = assert(io.open(dir .. "/.gitattributes", "ab"))
attrs:write("breaks.txt -text\nmixed.txt -text\nmarked.txt -text\nwindows.txt text eol=crlf\nconverted.txt ident\n")
attrs:write("dos.txt -text\nclassic.txt -text\nmarked-edit.txt -text\n")
attrs:close()
local bom = "\239\187\191"
if not t.windows then
  write("diary", "before")
  write("private", bom .. "before")
  write("changed", "original")
  write("untouched", "someone else's text")
  t.eq(t.proc.run("chmod", "700", dir .. "/diary.txt").code, 0)
  t.eq(t.proc.run("chmod", "600", dir .. "/private.txt").code, 0)
  t.eq(t.proc.run("chmod", "600", dir .. "/untouched.txt").code, 0)
  checkpoint()
  assert(os.remove(dir .. "/changed.txt"))
  t.eq(t.proc.run("ln", dir .. "/untouched.txt", dir .. "/changed.txt").code, 0)
  write("diary", "after")
  write("private", bom .. "after")
  open_review("private")
  t.keys "K y"
  t.ok(t.git.wait(20000))
  t.settle()
  t.eq(disk("diary"), "before\n")
  t.eq(disk("private"), bom .. "before\n")
  t.eq(t.stat(dir .. "/diary.txt").mode, "700")
  t.eq(t.stat(dir .. "/private.txt").mode, "600")
  t.eq(disk("changed"), "original\n")
  t.eq(disk("untouched"), "someone else's text\n")
  t.eq(t.stat(dir .. "/changed.txt").mode, "600")
  t.keys "C-c C-k"
  t.settle()
end

write("linked", "before")
t.eq(t.proc.run("ln", dir .. "/linked.txt", dir .. "/alias.txt").code, 0)
checkpoint()
write("linked", "after")
open_review("linked")
go("alias")
t.keys "s"
go("linked")
reject()
t.eq(disk("alias"), "after\n")
t.eq(disk("linked"), "after\n")
t.eq(counts(), "1 pending, 1 kept, 0 rejected")
-- A failed save leaves the inverse in the visit. Keep the alias before retrying.
go("alias")
t.keys "u"
fail_save("linked", "before\n")
t.lua [[ ned.view.current():set_buffer(ned.buffer.get("linked.txt")) ]]
t.keys "C-c m u"
t.settle()
t.lua [[ ned.view.current():set_buffer(ned.buffer.get(opened)) ]]
go("alias")
t.keys "s"
go("linked")
t.keys "k"
t.settle()
t.expect_echo_match("linked%.txt cannot be edited here")
t.eq(disk("alias"), "outside\n")
go("alias")
t.keys "u"
go("linked")
t.lua [[ keep_in = ned.view.current() ]]
t.keys "k"
t.settle()
t.eq(t.lua "return kept_while_saving", false)
t.ok(t.lua [[ return tostring(keep_error):find("still busy", 1, true) ~= nil ]])
t.eq(disk("linked"), "before\n")
t.keys "C-c C-k"
t.settle()

if not t.windows then
  checkpoint()
  write("script", "echo ok")
  open_review("linked")
  t.keys "k"
  t.eq(t.proc.run("chmod", "755", dir .. "/script.txt").code, 0)
  t.keys "y"
  t.ok(t.git.wait(20000))
  t.settle()
  t.eq(disk("script"), "echo ok\n")
  t.eq(t.stat(dir .. "/script.txt").mode, "755")
  t.eq(counts(), "1 pending, 0 kept, 0 rejected")
  t.keys "C-c C-k"
  t.settle()
end

write("marked", bom .. "first")
write("breaks", "one\ntwo")
checkpoint()
write("marked", bom .. "changed")
write("breaks", "one\r\ntwo\r")
t.open(dir .. "/breaks.txt")
t.settle()
open_review("marked")
go("marked")
reject()
t.eq(disk("marked"), bom .. "first\n")
t.expect_text("marked.txt", "first\n")
go("breaks")
reject()
t.eq(disk("breaks"), "one\ntwo\n")
t.expect_text("breaks.txt", "one\ntwo\n")
t.keys "C-c C-k"
t.settle()

-- The second line is unchanged context. Saving the first line through the visit
-- would convert the restored LF back to CRLF.
write("mixed", "a\nb\r")
checkpoint()
write("mixed", "a\r\nb\r")
open_review("mixed")
go("mixed")
reject()
t.eq(disk("mixed"), "a\nb\r\n")
t.expect_text("mixed.txt", "a\nb\r\n")
t.keys "C-c C-c"
wait_for "ned.buffer.get(opened) == nil"
t.settle()
t.eq(disk("mixed"), "a\nb\r\n")

-- The buffer keeps the proposed LFs while the save writes the file's own breaks.
for file, eol in pairs { dos = "\r\n", classic = "\r" } do
  local path = dir .. "/" .. file .. ".txt"
  local before = "one" .. eol .. "two" .. eol
  t.file(path, before)
  t.open(path)
  t.settle()
  checkpoint()
  t.lua [[
    local b = ned.buffer.current()
    b:replace(0, b:len(), "one\nupdated\n")
    ned.spawn(function() b:save() end)
  ]]
  t.settle()
  t.eq(disk(file), "one" .. eol .. "updated" .. eol)
  open_review(file)
  reject()
  t.eq(disk(file), before)
  t.keys "C-c C-k"
  t.settle()
end

local function edit_added(text)
  t.keys "M-a"
  t.settle()
  t.lua(([[
    local b = ned.buffer.current()
    local at = assert(b:text():find(%q, 1, true))
    b:insert(at, "my ")
  ]]):format("+" .. text .. "\n"))
  t.keys "C-c C-c"
  t.ok(t.git.wait(20000))
  t.settle()
end

write("marked-edit", bom .. "first\nsecond")
checkpoint()
write("marked-edit", bom .. "first\nreplacement")
open_review("marked-edit")
edit_added("replacement")
t.eq(disk("marked-edit"), bom .. "first\nmy replacement\n")
t.expect_text("marked-edit.txt", "first\nmy replacement\n")
t.keys "C-c C-k"
t.settle()

local tail = string.rep("\nrest", 18)
write("dirty", "first\nold" .. tail)
checkpoint()
write("dirty", "first\nagent" .. tail)
open_review("dirty")
t.lua [[
  local b = ned.buffer.get("dirty.txt")
  b:insert(b:len(), "mine\n")
]]
t.keys "S"
t.eq(counts(), "0 pending, 1 kept, 0 rejected")
edit_added("agent")
t.expect_echo_match("1 not saved")
t.eq(disk("dirty"), "first\nagent" .. tail .. "\n")
t.expect_text("dirty.txt", "first\nmy agent" .. tail .. "\nmine\n")
t.eq(counts(), "1 pending, 0 kept, 0 rejected")
t.keys "C-c C-k"
t.settle()

write("windows", "old\r")
checkpoint()
write("windows", "new\r")
open_review("windows")
go("windows")
reject()
t.eq(disk("windows"), "old\r\n")
t.expect_text("windows.txt", "old\r\n")
t.keys "u"
t.settle()
t.eq(disk("windows"), "new\r\n")
edit_added("new")
t.eq(disk("windows"), "my new\r\n")
t.expect_text("windows.txt", "my new\r\n")
t.eq(counts(), "0 pending, 1 kept, 0 rejected")
t.keys "C-c C-k"
t.settle()

-- Only Git knows how to expand the identifier in the context line.
write("converted", "old\n$Id: original $")
checkpoint()
write("converted", "agent\n$Id: expanded $")
open_review("converted")
edit_added("agent")
local converted = disk("converted")
t.ok(converted:match("^my agent\n%$Id: %x+ %$\n$"), converted)
t.expect_text("converted.txt", converted)
t.eq(counts(), "0 pending, 1 kept, 0 rejected")
t.keys "C-c C-k"
t.settle()

write("before", "old" .. middle .. "last")
checkpoint()
assert(os.rename(dir .. "/before.txt", dir .. "/after.txt"))
write("after", "changed" .. middle .. "last")
open_review("after")
t.ok(t.lua [[
  local text = ned.buffer.current():text()
  return text:find("before.txt -> after.txt", 1, true) and text:find("+changed\n", 1, true) ~= nil
]])
t.keys "M-a"
t.settle()
t.expect_echo "This list has nothing to edit"
t.keys "C-c C-k"
t.settle()

checkpoint()
write("added", "new line")
open_review("added")
t.keys "M-a"
t.settle()
hunk("new line")
t.lua [[
  local view = ned.view.current()
  view:set_selections({ view:selections()[1].head + 1 })
]]
t.keys "t"
t.type "my "
t.keys "C-c C-c"
t.ok(t.git.wait(20000))
t.settle()
t.eq(disk("added"), "my new line\n")
t.expect_text("added.txt", "my new line\n")
