-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Under the review policy, only accepted hunks reach the file, including edits made during review.
-- ext: api

local t = ned.test
t.scheme "ned-adv360"
local lines = {}
for n = 1, 12 do
  lines[#lines + 1] = "line " .. n
end
local original = table.concat(lines, "\n") .. "\n"
local path = t.file("notes.txt", original)
t.api.start()
local user = t.api.client()
t.api.call(user, "file.open", { path = path, focus = true })
local agent = t.api.client { class = "agent" }

local function revision()
  return t.api.call(user, "buffer.read", { path = path }).revision
end

local function edit(line, text)
  return {
    range = { start = { line = line, character = 0 }, ["end"] = { line = line, character = #lines[line + 1] } },
    text = text,
  }
end

local function counts(name)
  return t.lua(([[
    for _, d in ipairs(ned.decor.namespace("review"):get(ned.buffer.get(%q))) do
      if d.kind == "eol" and d.text:find("pending", 1, true) then
        return d.text
      end
    end
    return "(no counts)"
  ]]):format(name))
end

local function select(name)
  t.lua(([[
    for _, v in ipairs(ned.view.list()) do
      if v.buffer.name == %q then
        v:select()
        return
      end
    end
    error("no window shows " .. %q)
  ]]):format(name, name))
end

local function go(text)
  t.lua(([[
    local b, v = ned.buffer.current(), ned.view.current()
    local s = "\n" .. b:text()
    local at = s:find("\n" .. %q, 1, true)
    assert(at, "no line " .. %q)
    v:set_selections({ at - 1 })
  ]]):format(text, text))
end

local pending = t.api.send(agent, "buffer.edit", {
  path = path,
  base_revision = revision(),
  edits = { edit(0, "LINE 1"), edit(11, "LINE 12") },
})
t.ok(t.api.wait_screen("Proposal  notes.txt", 5000), "the proposal shows in the review buffer: " .. t.screen())
t.eq(t.api.poll(pending), nil, "the agent waits for the review")
t.expect_text("notes.txt", original)
t.ok(not t.screen():find("wants buffer.edit", 1, true), "no permission prompt instead")
select "proposal: notes.txt"
local review = t.buffer("proposal: notes.txt")
t.ok(review:find("-line 1\n+LINE 1\n", 1, true), review)
t.ok(review:find("\n1 file, 2 hunks:\n\n", 1, true), review)
t.eq(counts "proposal: notes.txt", "2 pending, 0 kept, 0 rejected")
go "@@ -1,"
t.keys "s"
go "@@ -9,"
t.keys "k"
t.eq(counts "proposal: notes.txt", "0 pending, 1 kept, 1 rejected")
t.expect_text("notes.txt", original)
t.keys "C-c C-c"
local answered = t.api.wait(pending)
t.ok(answered.result and answered.result.reviewed, "the agent hears that its edit was reviewed")
t.expect_text("notes.txt", original:gsub("^line 1\n", "LINE 1\n"))
t.eq(t.buffer("proposal: notes.txt"), nil, "the review is closed")
t.lua [[
  local b = ned.buffer.get("notes.txt")
  b:undo()
]]
t.expect_text("notes.txt", original)

local written = t.api.send(agent, "file.write", { path = t.file("other.txt", "a\nb\nc\n"), text = "a\nB\nc\n" })
t.ok(t.api.wait_screen("Proposal  other.txt", 5000), t.screen())
select "proposal: other.txt"
t.keys "M-a"
t.expect_echo "Editing the list: C-c C-c commits, M-a aborts"
t.lua [[
  local b, v = ned.buffer.current(), ned.view.current()
  local at = b:text():find("+B\n", 1, true)
  v:set_selections({ at + 1 })
]]
t.keys "t"
t.type " and more"
t.keys "C-c C-c"
t.settle()
review = t.buffer("proposal: other.txt")
t.ok(review:find("+B and more\n", 1, true), review)
t.eq(counts "proposal: other.txt", "0 pending, 1 kept, 0 rejected", "an edited hunk is kept")
t.keys "C-c C-c"
local wrote = t.api.wait(written)
t.ok(wrote.result, "the write was reviewed")
t.eq(wrote.result.bytes, #"a\nB and more\nc\n")
t.open "other.txt"
t.expect_text("other.txt", "a\nB and more\nc\n")

local refused = t.api.send(agent, "buffer.edit", { path = path, base_revision = revision(), edits = { edit(5, "six") } })
t.ok(t.api.wait_screen("Proposal  notes.txt", 5000), t.screen())
select "proposal: notes.txt"
t.keys "C-c C-k"
t.eq(t.api.wait(refused).error.kind, "user_rejected")
t.expect_text("notes.txt", original)

local same = t.api.call(agent, "buffer.edit", { path = path, base_revision = revision(), edits = { edit(2, "line 3") } })
t.ok(same.reviewed ~= nil, "an edit that changes nothing is answered at once")

local crlf = table.concat(lines, "\r\n") .. "\r\n"
local windows = t.file("windows.txt", crlf)
local proposed = crlf:gsub("^line 1\r\n", "LINE 1\r\n"):gsub("line 12\r\n$", "LINE 12\r\n")
local partial = t.api.send(agent, "file.write", { path = windows, text = proposed })
t.ok(t.api.wait_screen("Proposal  windows.txt", 5000), t.screen())
select "proposal: windows.txt"
go "@@ -1,"
t.keys "s"
go "@@ -9,"
t.keys "k"
t.keys "C-c C-c"
t.ok(t.api.wait(partial).result, "one hunk was applied")
local saved = assert(io.open(windows, "rb"))
t.eq(saved:read("*a"), crlf:gsub("^line 1\r\n", "LINE 1\r\n"), "the hunk keeps CRLF throughout")
saved:close()
