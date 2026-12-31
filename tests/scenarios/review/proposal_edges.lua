-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Pending proposals preserve adjacent edits and reject changes that overlap the proposed text.
-- ext: api, proc

local t = ned.test
t.scheme "ned-adv360"

local function numbered(n, change)
  local out = {}
  for i = 1, n do
    out[#out + 1] = (change or {})[i] or ("line " .. i)
  end
  return table.concat(out, "\n") .. "\n"
end

local original = numbered(12)
local path = t.file("notes.txt", original)
local dir = path:match("^(.*)/")
local server = t.api.start()
local user = t.api.client()
t.api.call(user, "file.open", { path = path, focus = true })
local agent = t.api.client { class = "agent" }

local function read(file)
  local f = io.open(file, "rb")
  if not f then
    return nil
  end
  local s = f:read("a")
  f:close()
  return s
end

local function revision()
  return t.api.call(user, "buffer.read", { path = path }).revision
end

local function edit(line, text)
  local old = "line " .. (line + 1)
  return {
    range = { start = { line = line, character = 0 }, ["end"] = { line = line, character = #old } },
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

local function reviews(file)
  return t.lua(([[
    local names = {}
    for _, b in ipairs(ned.buffer.list()) do
      if b.name:find("proposal: " .. %q, 1, true) == 1 then
        names[#names + 1] = b.name
      end
    end
    table.sort(names)
    return names
  ]]):format(file))
end

local function select(name)
  t.lua(([[
    for _, v in ipairs(ned.view.list()) do
      if v.buffer.name == %q then
        v:select()
        return
      end
    end
    ned.view.current():set_buffer(ned.buffer.get(%q))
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

local function type_before(line, text)
  t.lua(([[
    local b = ned.buffer.get("notes.txt")
    local at = assert(("\n" .. b:text()):find("\n" .. %q .. "\n", 1, true), "no line " .. %q)
    b:insert(at - 1, %q)
  ]]):format(line, line, text))
end

local function start_accept(name)
  select(name)
  t.keys "S"
  t.keys "C-c C-c"
end

local function accept(name)
  start_accept(name)
  t.settle()
end

local pending = t.api.send(agent, "buffer.edit", { path = path, base_revision = revision(), edits = { edit(5, "six") } })
t.ok(t.api.wait_screen("Proposal  notes.txt", 5000), t.screen())
type_before("line 7", "below\n")
type_before("line 6", "above\n")
accept "proposal: notes.txt"
t.ok(t.api.wait(pending).result, "the agent hears its edit was reviewed")
local merged = numbered(12, { [6] = "above\nsix\nbelow" })
t.expect_text("notes.txt", merged)

t.lua(([[ local b = ned.buffer.get("notes.txt"); b:replace(0, #b:text(), %q) ]]):format(original))
pending = t.api.send(agent, "buffer.edit", { path = path, base_revision = revision(), edits = { edit(0, "first") } })
t.ok(t.api.wait_screen("Proposal  notes.txt", 5000), t.screen())
t.lua [[ ned.buffer.get("notes.txt"):insert(0, "// ") ]]
accept "proposal: notes.txt"
t.ok(t.buffer("proposal: notes.txt"), "the review stays open")
t.ok((t.echo() or ""):find("where the proposal changes it", 1, true), "it says why: " .. tostring(t.echo()))
t.expect_text("notes.txt", "// " .. original)
select "proposal: notes.txt"
t.keys "C-c C-k"
t.eq(t.api.wait(pending).error.kind, "user_rejected")

t.lua(([[ local b = ned.buffer.get("notes.txt"); b:replace(0, #b:text(), %q) ]]):format(original))
local other = t.api.client { class = "agent" }
local at = revision()
local first = t.api.send(agent, "buffer.edit", { path = path, base_revision = at, edits = { edit(6, "seven") } })
t.ok(t.api.wait_screen("Proposal  notes.txt", 5000), t.screen())
local second = t.api.send(other, "buffer.edit", { path = path, base_revision = at, edits = { edit(7, "eight") } })
for _ = 1, 100 do
  if #reviews("notes.txt") == 2 then
    break
  end
  t.settle()
end
local shown = reviews("notes.txt")
t.eq(#shown, 2, "two reviews")
accept(shown[1])
accept(shown[2])
t.ok(t.api.wait(first).result and t.api.wait(second).result, "both agents hear their edits were reviewed")
t.expect_text("notes.txt", numbered(12, { [7] = "seven", [8] = "eight" }))

local block = "a\nX\nb\n"
local filler = "\n\n\n\n\n\n\n\n"
local twins = t.file("twins.txt", block .. filler .. block)
local proposing = t.api.send(agent, "review.propose", { path = twins, text = "a\nY\nb\n" .. filler .. "a\nY\nb\n" })
t.ok(t.api.wait_screen("Proposal  twins.txt", 5000), t.screen())
select "proposal: twins.txt"
t.eq(counts "proposal: twins.txt", "2 pending, 0 kept, 0 rejected")
go "@@ -1,"
t.keys "s"
t.eq(counts "proposal: twins.txt", "1 pending, 1 kept, 0 rejected")
t.keys "C-c C-c"
t.eq(t.api.wait(proposing).result.outcome, "partial")
t.eq(read(twins), "a\nY\nb\n" .. filler .. block, "only the kept twin is written")

for _, decision in ipairs { "rejected", "pending", "kept" } do
  local file = decision .. ".txt"
  local joined = t.file(file, numbered(20))
  local name = "proposal: " .. file
  local request = t.api.send(agent, "review.propose", {
    path = joined, text = numbered(20, { [5] = "FIVE", [13] = "THIRTEEN" }),
  })
  t.ok(t.api.wait_screen("Proposal  " .. file, 5000), t.screen())
  select(name)
  t.eq(counts(name), "2 pending, 0 kept, 0 rejected")
  go "+FIVE"
  t.keys "s"
  go "+THIRTEEN"
  if decision == "rejected" then
    t.keys "k"
    t.eq(counts(name), "0 pending, 1 kept, 1 rejected")
  elseif decision == "kept" then
    t.keys "s"
    t.eq(counts(name), "0 pending, 2 kept, 0 rejected")
  end
  local before = counts(name)
  t.keys "M-a"
  t.settle()
  t.lua [[
    local b = ned.buffer.current()
    local at = assert(b:text():find(" line 8\n", 1, true))
    b:insert(at, "edited ")
  ]]
  t.keys "C-c C-c"
  t.settle()
  if decision == "kept" then
    t.eq(counts(name), "0 pending, 1 kept, 0 rejected")
    t.keys "C-c C-c"
    t.eq(t.api.wait(request).result.outcome, "partial")
    t.eq(read(joined), numbered(20, { [5] = "FIVE", [8] = "edited line 8", [13] = "THIRTEEN" }))
  else
    t.expect_echo_match("1 refused")
    t.expect_messages "This edit joins a hunk that is not kept: keep that hunk first"
    t.ok(t.buffer(name):find("edited line 8", 1, true), "the correction stays editable")
    t.keys "C-c C-c"
    t.settle()
    t.eq(t.api.poll(request), nil, "a repeated commit cannot lose the correction")
    t.eq(read(joined), numbered(20))
    t.keys "M-a"
    t.settle()
    t.eq(counts(name), before, "aborting the correction keeps both decisions")
    t.keys "C-c C-c"
    t.eq(t.api.wait(request).result.outcome, "partial")
    t.eq(read(joined), numbered(20, { [5] = "FIVE" }))
  end
end

local function empty(file)
  local proposed = t.api.send(agent, "review.propose", { path = dir .. "/" .. file, text = "" })
  local base = file:match "[^/]+$"
  t.ok(t.api.wait_screen("Proposal  " .. base, 5000), t.screen())
  t.ok(t.screen():find("new file", 1, true) and t.screen():find("An empty file", 1, true), t.screen())
  t.eq(read(dir .. "/" .. file), nil, "not made before the decision")
  return proposed, "proposal: " .. base
end
local made, review = empty "pkg/__init__.py"
t.eq(read(dir .. "/pkg"), nil, "nor its directory")
accept(review)
t.eq(t.api.wait(made).result.outcome, "accepted")
t.eq(read(dir .. "/pkg/__init__.py"), "", "the empty file exists")
local left
left, review = empty ".npmignore"
select(review)
t.keys "C-c C-k"
t.eq(t.api.wait(left).result.outcome, "rejected")
t.eq(read(dir .. "/.npmignore"), nil, "rejected, it is not made")
t.open "stub.txt"
left, review = empty "stub.txt"
accept(review)
t.eq(t.api.wait(left).result.outcome, "accepted")
t.eq(read(dir .. "/stub.txt"), "", "saved through its buffer")

local latin1 = dir .. "/latin1.txt"
local bytes = "caf\xe9\n" .. numbered(10)
local f = assert(io.open(latin1, "wb"))
f:write(bytes)
f:close()
local refused = t.api.try(agent, "review.propose", { path = latin1, text = "cafe\n" .. numbered(10) })
t.ok(refused.error and refused.error.message:find("not UTF-8", 1, true), "an error: " .. tostring(refused.result))
t.eq(read(latin1), bytes, "the file is as it was")

local plain = t.file("plain.txt", "a\nb\nc\n")
local patching = t.api.send(agent, "review.propose", {
  path = plain,
  patch = "--- plain.txt\t2026-11-07 10:00:00\n+++ plain.txt\t2026-11-07 10:01:00\n@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n",
})
t.ok(t.api.wait_screen("Proposal  plain.txt", 5000), t.screen())
accept "proposal: plain.txt"
t.eq(t.api.wait(patching).result.outcome, "accepted")
t.eq(read(plain), "a\nB\nc\n")

-- Save As keeps the buffer id and revision, but an edit by path still names the first file.
local from = t.file("from.txt", original)
local id = t.api.call(user, "file.open", { path = from, focus = true }).buffer
at = t.api.call(user, "buffer.read", { path = from }).revision
pending = t.api.send(agent, "buffer.edit", { path = from, base_revision = at, edits = { edit(0, "first") } })
t.ok(t.api.wait_screen("Proposal  from.txt", 5000), t.screen())
select "from.txt"
t.keys "C-x C-w"
t.type "to.txt"
t.keys "RET"
t.settle()
t.eq(t.api.call(user, "buffer.read", { buffer = id }).revision, at)
accept "proposal: from.txt"
t.expect_text("to.txt", original)
t.eq(t.api.poll(pending), nil, "the review still waits")
select "proposal: from.txt"
t.keys "C-c C-k"
t.eq(t.api.wait(pending).error.kind, "user_rejected")

pending = t.api.send(agent, "buffer.edit", { buffer = id, base_revision = at, edits = { edit(0, "first") } })
t.ok(t.api.wait_screen("Proposal  to.txt", 5000), t.screen())
accept "proposal: to.txt"
t.ok(t.api.wait(pending).result.reviewed)
t.expect_text("to.txt", numbered(12, { [1] = "first" }))
t.eq(read(from), original)
t.eq(read(dir .. "/to.txt"), original, "buffer edits stay unsaved")

local clean = t.file("clean.txt", "x\r\n")
t.api.call(user, "file.open", { path = clean, focus = true })
local saving = t.api.send(agent, "file.write", { path = clean, text = "agent  \n" })
t.ok(t.api.wait_screen("Proposal  clean.txt", 5000), t.screen())
accept "proposal: clean.txt"
t.eq(read(clean), "agent  \r\n")
t.eq(t.api.wait(saving).result.bytes, #read(clean))
select "clean.txt"
t.lua [[ ned.buffer.current():insert(0, "mine ") ]]
t.keys "C-x C-s"
t.settle()
t.eq(read(clean), "mine agent\r\n", "a manual save still trims whitespace")

local bom = "\239\187\191"
local marked = t.file("marked.txt", bom .. "before\n")
t.api.call(user, "file.open", { path = marked, focus = true })
saving = t.api.send(agent, "file.write", { path = marked, text = bom .. "after\n" })
t.ok(t.api.wait_screen("Proposal  marked.txt", 5000), t.screen())
accept "proposal: marked.txt"
t.ok(t.api.wait(saving).result)
t.eq(read(marked), bom .. "after\n")
t.expect_text("marked.txt", "after\n")

local windows = t.file("windows.txt", "old\r\nend\r\n")
saving = t.api.send(agent, "review.propose", { path = windows, text = "changed\r\nend\r\n" })
t.ok(t.api.wait_screen("Proposal  windows.txt", 5000), t.screen())
select "proposal: windows.txt"
t.keys "M-a"
t.settle()
go "+changed"
t.keys "<end> t RET"
t.type "mine"
t.keys "C-c C-c"
t.settle()
t.eq(counts "proposal: windows.txt", "0 pending, 1 kept, 0 rejected")
t.keys "C-c C-c"
t.eq(t.api.wait(saving).result.outcome, "partial")
t.eq(read(windows), "changed\r\nmine\r\nend\r\n")

local same = t.file("same.txt", "unchanged\n")
t.eq(t.api.call(agent, "file.write", { path = same, text = "unchanged\n" }).bytes, 0)

local draft = t.file("draft.txt", "x\n")
t.api.call(user, "file.open", { path = draft, focus = true })
saving = t.api.send(agent, "file.write", { path = draft, text = "agent\n" })
t.ok(t.api.wait_screen("Proposal  draft.txt", 5000), t.screen())
t.lua [[ ned.buffer.get("draft.txt"):insert(0, "mine\n") ]]
accept "proposal: draft.txt"
local function buffer_only(reply)
  t.eq(reply.error.kind, "conflict")
  t.ok(reply.error.message:find("only to the buffer", 1, true), reply.error.message)
end
buffer_only(t.api.wait(saving))
t.expect_text("draft.txt", "mine\nagent\n")
t.eq(read(draft), "x\n")
buffer_only(t.api.try(agent, "file.write", { path = draft, text = "mine\nagent\n" }))
t.eq(read(draft), "x\n")

local ok, why = t.config [[
  ned.on("buffer.pre_save", function(ev)
    if ev.buffer.name == "slow.txt" then
      waiting = true
      ned.sleep(5000)
      waiting = false
    end
  end)
]]
t.ok(ok, why)
local slow = t.file("slow.txt", "x\n")
t.api.call(user, "file.open", { path = slow, focus = true })
saving = t.api.send(agent, "file.write", { path = slow, text = "agent\n" })
t.ok(t.api.wait_screen("Proposal  slow.txt", 5000), t.screen())
-- Settling would advance the clock through the hook before the second client edits.
start_accept "proposal: slow.txt"
t.ok(t.lua "return waiting", "the hook is waiting")
local start = { line = 0, character = 0 }
t.api.call(user, "buffer.edit", {
  path = slow, edits = { { range = { start = start, ["end"] = start }, text = "mine\n" } },
})
t.advance(5000)
buffer_only(t.api.wait(saving))
t.expect_text("slow.txt", "mine\nagent\n")
t.eq(read(slow), "x\n")

-- One live turn can receive file proposals through the agent's API connection too.
local program = t.exe(server.cli:match("^(.*)/[^/]+$") .. "/ned-test-acp")
local target = t.file("proj/task.txt", "before\n")
local next_file = t.file("proj/other.txt", "other\n")
t.open(target)
t.lua(([[
  ned.opt.agents.default = "codex"
  ned.opt.agents.use_acp = { "codex" }
  ned.opt.agents.choose = false
  ned.opt.agents.acp_adapters = { codex = { command = %q, label = "Codex" } }
]]):format(program))
t.keys "M-x agents.new_here RET"
t.ok(t.api.wait_screen("Let Codex", 5000), t.screen())
t.settle()
t.advance(500)
t.keys "M-y"
local function state(want)
  t.api.call(user, "agent.wait", { session = "proj/codex", ["until"] = { want } })
end
state("idle")
local session = t.lua [[ return ned.agents.get("proj/codex"):id() ]]
local caller = t.api.client { class = "agent", session = session }
local another = t.api.client { class = "agent", session = session }
t.type "/script cancel-ok"
t.keys "C-c C-c"
state("working")
local next_name = "proposal: other.txt (proj/codex)"
local function queue_pair()
  first = t.api.send(caller, "review.propose", { path = target, text = "first\n" })
  t.ok(t.api.wait_screen("Proposal  task.txt", 5000), t.screen())
  second = t.api.send(another, "review.propose", { path = next_file, text = "second\n" })
  for _ = 1, 100 do
    t.settle()
    if (t.buffer(next_name) or ""):find("+second", 1, true) then break end
  end
  t.ok((t.buffer(next_name) or ""):find("+second", 1, true), "the second proposal is ready")
  t.ok(t.screen():find("Proposal  task.txt", 1, true), "the first proposal stays visible")
  select "proposal: task.txt (proj/codex)"
end
for _, scheme in ipairs { "emacs", "ned-adv360" } do
  t.scheme(scheme)
  for _, withdraw in ipairs { false, true } do
    queue_pair()
    if withdraw then
      t.api.cancel(first)
      t.ok(t.api.wait_screen("Proposal  other.txt", 5000), t.screen())
    else
      t.keys "C-c C-k C-c C-k"
      t.expect_echo "New proposal: other.txt"
      t.eq(t.api.wait(first).result.outcome, "rejected")
    end
    t.eq(t.lua "return ned.buffer.current().name", next_name)
    for _, key in ipairs { "s", "S", "k", "K", "u", "C-c C-c", "C-c C-k" } do
      t.keys(key)
      t.expect_echo "New proposal: other.txt"
    end
    t.eq(counts(next_name), "1 pending, 0 kept, 0 rejected")
    t.eq(t.api.poll(second), nil)
    t.advance(500)
    t.keys "C-c C-k"
    t.eq(t.api.wait(second).result.outcome, "rejected")
    t.eq(read(target), "before\n")
    t.eq(read(next_file), "other\n")
  end
end
queue_pair()
t.keys "S C-c C-c"
t.eq(t.api.wait(first).result.outcome, "accepted")
t.eq(t.lua "return ned.buffer.current().name", next_name)
t.keys "C-c C-c"
t.expect_echo "New proposal: other.txt"
t.eq(t.api.poll(second), nil)
t.eq(read(next_file), "other\n")
t.advance(500)
t.keys "S C-c C-c"
t.eq(t.api.wait(second).result.outcome, "accepted")
t.eq(read(next_file), "second\n")
select "proj/codex"
t.keys "M-x agents.cancel RET"
state("done")

-- A correction and a partial acceptance both return an edited result to ACP.
t.keys "M-x agents.ask RET"
t.type("/script fs-write " .. target)
t.keys "C-c C-c"
t.ok(t.api.wait_screen("Proposal  task.txt", 5000), t.screen())
select "proposal: task.txt (proj/codex)"
t.keys "M-a"
t.settle()
t.lua [[
  local b = ned.buffer.current()
  b:insert(assert(b:text():find("+written", 1, true)), "partly ")
]]
t.keys "C-c C-c"
t.settle()
t.keys "C-c C-c"
state("done")
t.settle()
t.eq(read(target), "partly written by ned-test-acp\n")
local reply = t.buffer("proj/codex"):gsub("%s+", " ")
t.ok(reply:find("error -32603", 1, true) and reply:find("read it again", 1, true), reply)

-- A clean visit supplies the encoding even when the bytes on disk have changed.
local wide = t.file("proj/utf16.txt", "\255\254a\0\n\0")
t.api.call(user, "file.open", { path = wide, focus = false })
t.expect_text("utf16.txt", "a\n")
local updated = assert(io.open(wide, "wb"))
updated:write("\255\254n\0e\0w\0e\0r\0\n\0")
updated:close()
local requests = ('[{"path":"%s"}]'):format(wide:gsub("\\", "\\\\"))
t.api.call(user, "agent.prompt", { session = session, text = "/script fs-read " .. requests, wait = true })
t.settle()
t.ok(t.buffer("proj/codex"):find("newer", 1, true), "the agent read the new UTF-16 text")
updated = assert(io.open(wide, "wb"))
updated:write("odd\n")
updated:close()
t.expect_text("utf16.txt", "a\n")
t.api.call(user, "agent.prompt", { session = session, text = "/script fs-read " .. requests, wait = true })
t.settle()
t.ok(t.buffer("proj/codex"):gsub("%s+", " "):find(": odd", 1, true), "an unmarked UTF-8 replacement loses the old BOM decoder")

local formatted = t.file("proj/format-me.txt", "old\n")
t.api.call(user, "file.open", { path = formatted, focus = false })
ok, why = t.config [[
  ned.on("buffer.pre_save", function(ev)
    if ev.buffer.name == "format-me.txt" then ev.buffer:insert(0, "formatted ") end
  end)
]]
t.ok(ok, why)
local function changed_replies()
  local _, n = t.buffer("proj/codex"):gsub("%s+", " "):gsub("read it again", "")
  return n
end
local before_format = changed_replies()
local writing = t.api.send(user, "agent.prompt", { session = session, text = "/script fs-write " .. formatted, wait = true })
t.ok(t.api.wait_screen("Proposal  format-me.txt", 5000), t.screen())
accept "proposal: format-me.txt (proj/codex)"
t.ok(t.api.wait(writing).result)
t.eq(read(formatted), "formatted written by ned-test-acp\n")
t.eq(changed_replies(), before_format + 1)
t.lua [[ ned.spawn(function() ned.agents.get("proj/codex"):kill() end) ]]
