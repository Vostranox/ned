-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- A recovered draft stays on disk until saved, without being offered twice.

local t = ned.test
t.scheme "ned-adv360"

local function asks(question)
  return t.screen():gsub("\n", ""):find(question, 1, true) ~= nil
end

local file = t.file("work/notes.txt", "saved\n")
local state = t.lua [[ return ned.dirs.state ]]
local session = state .. "/recover/20261111T101010.000000000Z-0123456789abcdef"
t.file(session .. "/01-notes.txt", "saved\nunsaved line\n")
t.file(session .. "/02-interrupted.txt.part", "another buf")
local header = "# copy\tbuffer\tfile\tencoding\tbom\teol\twas\tdisk (copies are UTF-8 with LF line endings, as ned held them)\n"
local row = "01-notes.txt\tnotes.txt\t" .. (file:gsub("\\", "\\\\")) .. "\tUTF-8\t-\tLF\t-\t-\n"
local unrelated = { session .. "-other", state .. "/recover/20261111T101010Z-2" }
for _, dir in ipairs(unrelated) do
  t.file(dir .. "/01-notes.txt", "unrelated\n")
  t.file(dir .. "/MANIFEST", header .. row)
end
t.file(session .. "/03-short.txt", "incomplete record\n")
t.file(
  session .. "/MANIFEST",
  header .. row .. "02-interrupted.txt\tinterrupted.txt\t/work/interrupted.txt\tUTF-8\t-\tLF\t-\tmissing\n"
    .. "03-short.txt\tshort.txt\t-\tUTF-8\t-\tLF\t-\n"
)

t.open(t.file("start.txt", "start\n"))
for _, answer in ipairs { "C-g", "n n" } do
  t.keys "M-x file.recover_session RET"
  t.settle()
  t.keys(answer)
  t.settle()
  t.eq(t.lua "return ned.buffer.current().name", "start.txt")
  t.eq(t.lua "return #ned.window.list()", 1, "dismiss the unused diff")
end
t.lua [[ ned.spawn(function() ned.command.run("file.recover_session") end) ]]
t.settle()
t.ok(asks "work/notes.txt? (y or n)", "each copy is asked about")
t.ok(t.buffer "Recover":find("+unsaved line", 1, true), "the diff against the file is shown")
t.keys "y"
t.settle()
t.eq(t.buffer "notes.txt", "saved\nunsaved line\n", "the copy's text is back")
t.eq(t.lua [[ return ned.buffer.get("notes.txt").modified ]], true, "modified, not saved")
t.expect_echo_match "1 restored %(not saved%), 0 deleted, 0 kept"
t.eq(t.lua "return ned.buffer.current().name", "notes.txt", "Save targets the recovered file")

t.lua [[ ned.spawn(function() _G.again = select(2, pcall(ned.command.run, "file.recover_session")) end) ]]
t.settle()
local again = t.lua [[ return tostring(_G.again) ]]
t.ok(again:find("No recovery copies wait", 1, true), "nothing is left to recover: " .. again)
for _, dir in ipairs(unrelated) do
  t.ok(t.stat(dir .. "/01-notes.txt"), "the other folder's copy stays")
end
t.ok(t.stat(session .. "/02-interrupted.txt.part"), "a copy cut short is not offered, and stays")
t.ok(t.stat(session .. "/03-short.txt"), "a copy with a short row stays")
t.ok(t.stat(session .. "/01-notes.txt"), "a second crash can still recover these notes")
t.keys "M-x file.save RET"
t.settle()
t.ok(not io.open(session .. "/01-notes.txt", "rb"), "a successful save retires the copy")

local drafts = state .. "/recover/20261111T101011.000000000Z-0123456789abcdef"
t.file(drafts .. "/01-Untitled", "a draft\n")
t.file(drafts .. "/MANIFEST", header .. "01-Untitled\tUntitled\t-\tUTF-8\t-\tLF\t-\t-\n")
t.lua [[ ned.spawn(function() ned.command.run("file.recover_session") end) ]]
t.settle()
t.ok(asks "Restore the copy of Untitled? (y or n)", "the draft is asked about: " .. t.screen())
t.ok(t.buffer "Recover":find("+a draft", 1, true), "the diff shows its text")
t.keys "y"
t.settle()
t.expect_echo_match "1 restored %(not saved%), 0 deleted, 0 kept"
t.eq(t.buffer "Untitled", "a draft\n")
local shown = t.lua [[
  local shown = {}
  for _, w in ipairs(ned.window.list()) do shown[#shown + 1] = w.role .. " " .. w.buffer.name end
  return table.concat(shown, ", ")
]]
t.eq(shown, "window Untitled, popup Recover", "the draft is in the window, beside its diff")
t.eq(t.lua [[ return ned.buffer.get("Untitled").modified ]], true, "modified, not saved")

local last = state .. "/recover/20261111T101012.000000000Z-0123456789abcdef"
t.file(last .. "/01-notes.txt", "late\n")
t.file(last .. "/MANIFEST", header .. row)
t.lua [[
  local popup = ned.window.list()[2]
  _G.closing = ned.window.list()[1]
  _G.closing:split "right"
  _G.closing:select()
  popup:select()
  ned.spawn(function() ned.command.run("file.recover_session") end)
]]
t.settle()
t.ok(asks "work/notes.txt? (y or n)", "the question waits: " .. t.screen())
t.lua [[ _G.closing:close() ]]
t.keys "y"
t.settle()
t.expect_echo_match "1 restored %(not saved%), 0 deleted, 0 kept"
t.eq(t.buffer "notes.txt", "late\n")

local pair = state .. "/recover/20261111T101013.000000000Z-0123456789abcdef"
t.file(pair .. "/01-First", "first draft\n")
t.file(pair .. "/02-Second", "second draft\n")
t.file(pair .. "/MANIFEST", header .. "01-First\tFirst\t-\tUTF-8\t-\tLF\t-\t-\n"
  .. "02-Second\tSecond\t-\tUTF-8\t-\tLF\t-\t-\n")
t.keys "<f1> e"
t.settle()
t.eq(t.lua "return ned.buffer.current().name", "Messages")
t.keys "M-x file.recover_session RET"
t.settle()
t.ok(asks "Restore the copy of First?", t.screen())
t.keys "y"
t.settle()
t.ok(asks "Restore the copy of Second?", t.screen())
t.ok(t.lua [[
  for _, w in ipairs(ned.window.list()) do
    if w.buffer.name == "Recover" then return w.buffer:text():find("+second draft", 1, true) ~= nil end
  end
  return false
]], "the remaining comparison is still displayed")
t.keys "C-g"
t.settle()
t.eq(t.lua "return ned.buffer.current():text()", "first draft\n")
t.ok(t.stat(pair .. "/02-Second"), "cancelling leaves the second copy")
