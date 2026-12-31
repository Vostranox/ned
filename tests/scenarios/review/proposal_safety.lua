-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- Changing the file or its visiting buffer while a proposal waits must leave the new target alone.
local t = ned.test
t.scheme "ned-adv360"

local function select_review()
  t.lua [[
    for _, v in ipairs(ned.view.list()) do
      if v.buffer.name:find("^proposal: ") then v:select() return end
    end
    ned.view.current():set_buffer(ned.buffer.get(review_name))
  ]]
end

local function propose(path, text)
  t.lua(([[
    answer = nil
    review_name = "proposal: " .. %q
    ned.spawn(function()
      answer = ned.review.propose{path = %q, text = %q, title = "first\nsecond"}.outcome
    end)
  ]]):format(path:match("[^/]+$"), path, text or "agent\n"))
  t.settle()
  select_review()
  t.keys "S"
  t.eq(t.lua [[
    local b = ned.buffer.current()
    for _, d in ipairs(ned.decor.namespace("review"):get(b)) do
      if d.kind == "eol" and d.text:find("pending", 1, true) then
        return select(2, b:text():sub(1, d.from):gsub("\n", ""))
      end
    end
  ]], 2, "the tally follows both lines of the proposal title")
end

local function refuse()
  select_review()
  t.keys "C-c C-c"
  t.settle()
  t.eq(t.lua "return answer", nil, "the proposal still waits after a refused write")
  t.keys "C-c C-k"
  t.settle()
  t.eq(t.lua "return answer", "rejected")
end

local path = t.file("empty.txt", "")
propose(path)
assert(os.remove(path))
refuse()
t.ok(not io.open(path, "rb"), "a deleted file stays deleted")

path = t.file("visited.txt", "")
t.open(path)
t.settle()
propose(path)
assert(os.remove(path))
refuse()
t.expect_text("visited.txt", "")
t.ok(not io.open(path, "rb"), "a deleted visited file stays deleted")

path = t.file("recreate.txt", "original\n")
t.open(path)
t.settle()
assert(os.remove(path))
propose(path)
t.keys "C-c C-c"
t.settle()
t.eq(t.lua "return answer", "accepted")
t.expect_text("recreate.txt", "agent\n")
local file = assert(io.open(path, "rb"))
t.eq(file:read("a"), "agent\n")
file:close()

path = t.file("later.txt", "original\n")
propose(path)
t.open(path)
t.lua [[ ned.buffer.current():insert(0, "mine\n") ]]
refuse()
t.expect_text("later.txt", "mine\noriginal\n")
file = assert(io.open(path, "rb"))
t.eq(file:read("a"), "original\n")
file:close()

path = t.file("first.txt", "my file\n")
t.open(path)
t.settle()
propose(path)
t.open(path)
t.keys "C-x C-w"
t.type "second.txt"
t.keys "RET"
t.settle()
refuse()
t.expect_text("second.txt", "my file\n")

local ok, why = t.config [[
  ned.on("buffer.pre_save", function()
    if race then
      local target = race
      race = nil
      ned.fs.write(target, "outside\n")
      if mark_in then
        marked, mark_error = pcall(ned.command.run, "review.reject", {}, { view = mark_in })
        mark_in = nil
      end
    end
  end)
]]
t.ok(ok, why)
for _, action in ipairs { "retry", "cleanup", "finish", "abort", "gone", "close", "encoding" } do
  local name = action .. ".txt"
  path = t.file(name, "original\n")
  t.open(path)
  t.settle()
  propose(path, action == "cleanup" and "agent  " or nil)
  t.lua(("race = %q"):format(path))
  if action == "retry" then t.lua [[ mark_in = ned.view.current() ]] end
  t.keys "C-c C-c"
  t.settle()
  t.eq(t.lua "return answer", nil)
  if action == "retry" then
    t.eq(t.lua "return marked", false, "the proposal is frozen during the write")
    t.keys "k"
    t.settle()
    t.expect_echo_match("already in the buffer")
  elseif action == "cleanup" then
    t.keys "M-a"
    t.settle()
    t.expect_echo("This list has nothing to edit")
  end
  local proposed = action == "cleanup" and "agent  " or "agent\n"
  t.expect_text(name, proposed)
  local edit = action == "finish" or action == "abort"
  if edit then
    t.lua(([[ ned.buffer.get(%q):insert(0, "mine\n") ]]):format(name))
  elseif action == "encoding" then
    t.lua [[ ned.view.current():set_buffer(ned.buffer.get("encoding.txt")) ]]
    t.keys "C-c m u"
    t.settle()
    t.lua [[ ned.spawn(function() ned.command.run("file.set_encoding", { "utf-16le" }) end) ]]
    t.settle()
    t.expect_echo "The buffer is saved in UTF-16 LE with BOM from now on"
    select_review()
  elseif action == "gone" then
    t.lua [[ ned.spawn(function() ned.buffer.get("gone.txt"):kill() end) ]]
    t.settle()
    t.eq(t.lua [[ return ned.buffer.get("gone.txt") == nil ]], true)
  end
  if action == "close" then
    t.lua [[ ned.spawn(function() ned.buffer.current():kill() end) ]]
  else
    t.keys(action == "abort" and "C-c C-k" or "C-c C-c")
  end
  t.settle()
  if action == "retry" or action == "cleanup" then
    t.eq(t.lua "return answer", nil, "retry waits for the conflict to be resolved")
    t.eq(t.lua(("return ned.buffer.get(%q).modified"):format(name)), true)
    local outside = assert(io.open(path, "rb"))
    t.eq(outside:read("a"), "outside\n")
    outside:close()
    t.lua(("ned.view.current():set_buffer(ned.buffer.get(%q))"):format(name))
    t.keys "C-c m u"
    t.settle()
    select_review()
    t.keys "C-c C-c"
    t.settle()
  end
  t.eq(t.lua "return answer", action == "abort" and "rejected" or "accepted", action)
  if action == "finish" or action == "gone" or action == "encoding" then
    t.expect_echo_match(action .. "%.txt was not saved")
  end
  if action ~= "gone" then t.expect_text(name, edit and "mine\nagent\n" or proposed) end
  file = assert(io.open(path, "rb"))
  t.eq(file:read("a"), (action == "retry" or action == "cleanup") and proposed or "outside\n")
  file:close()
end

path = t.file("linked.txt", "original\n")
local twin = path:gsub("linked%.txt$", "twin.txt")
t.eq(t.proc.run("ln", path, twin).code, 0)
propose(path)
t.keys "C-c C-c"
t.settle()
t.eq(t.lua "return answer", "accepted")
for _, name in ipairs { path, twin } do
  file = assert(io.open(name, "rb"))
  t.eq(file:read("a"), "agent\n", name)
  file:close()
end

local function disk(name, text)
  local f = assert(io.open(name, "rb"))
  t.eq(f:read("a"), text, name)
  f:close()
end

path = t.file("alias.txt", "original\n")
twin = path:gsub("alias%.txt$", "shown.txt")
t.eq(t.proc.run("ln", path, twin).code, 0)
t.open(twin)
t.settle()
t.lua [[ ned.buffer.current():insert(0, "mine\n") ]]
propose(path, "mine\nagent\n")
t.keys "C-c C-c"
t.settle()
t.eq(t.lua "return answer", "accepted")
t.expect_text("shown.txt", "mine\nagent\n")
t.ok(t.lua "return ned.buffer.get('shown.txt').modified", "unsaved text is not saved for the agent")
disk(path, "original\n")

path = t.file("alias2.txt", "original\n")
twin = path:gsub("alias2%.txt$", "shown2.txt")
t.eq(t.proc.run("ln", path, twin).code, 0)
t.open(twin)
t.settle()
propose(path)
t.keys "C-c C-c"
t.settle()
t.eq(t.lua "return answer", "accepted")
t.expect_text("shown2.txt", "agent\n")
t.ok(not t.lua "return ned.buffer.get('shown2.txt').modified", "saved")
disk(path, "agent\n")

path = t.file("alias3.txt", "original\n")
twin = path:gsub("alias3%.txt$", "shown3.txt")
t.eq(t.proc.run("ln", path, twin).code, 0)
propose(path)
t.open(twin)
t.settle()
t.lua [[ ned.buffer.current():insert(0, "mine\n") ]]
refuse()
t.expect_text("shown3.txt", "mine\noriginal\n")
disk(path, "original\n")
