-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Reviews and checkpoints keep private file contents out of agent responses.
-- ext: api, git

local t = ned.test
t.area_keys()
local dir = t.git.fixture("demo")
local secret = "TOKEN=hunter2\n"

local function write(file, text)
  local f = assert(io.open(dir .. "/" .. file, "wb"))
  f:write(text)
  f:close()
end

local function read(file)
  local f = io.open(dir .. "/" .. file, "rb")
  local s = f and f:read("a")
  if f then
    f:close()
  end
  return s
end

local function file(diff, path)
  for _, f in ipairs(diff.files) do
    if f.path == path then
      return f
    end
  end
  error("no " .. path .. " in the diff")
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

local function buffer_id(user, prefix)
  for _, b in ipairs(t.api.call(user, "buffer.list", {}).buffers) do
    if b.name:find(prefix, 1, true) == 1 then
      return b.buffer
    end
  end
  error("no buffer " .. prefix)
end

t.api.start()
local user = t.api.client()
local agent = t.api.client { class = "agent", session = 7 }
write("old.pem", "a key's text\nin two lines\nand a third\n")
t.api.call(agent, "checkpoint.create", { path = dir, label = "start", session = "turn" })
write(".env", secret)
write("shown.txt", "for everybody\n")
os.remove(dir .. "/old.pem")
write("old.txt", "a key's text\nin two lines\nand a third\n")

local asked = { path = dir, session = "turn", patch = true }
local all = t.api.call(user, "checkpoint.diff", asked)
t.ok(all.patch:find("hunter2", 1, true), all.patch)
t.eq(file(all, ".env").excluded, nil, "the user's answer marks nothing")
local seen = t.api.call(agent, "checkpoint.diff", asked)
t.ok(seen.patch:find("for everybody", 1, true), seen.patch)
t.ok(not seen.patch:find("hunter2", 1, true), "no text of .env: " .. seen.patch)
t.ok(not seen.patch:find("old.pem", 1, true), "nor of a key under a new name: " .. seen.patch)
t.eq(file(seen, ".env").excluded, true, "the agent knows the patch lacks it")
t.eq(file(seen, "old.txt").excluded, true)
t.eq(file(seen, "shown.txt").excluded, nil)

local review = t.api.call(agent, "review.open", { path = dir, session = "turn" }).buffer
t.git.wait(20000)
t.settle()
t.ok(t.api.call(user, "buffer.read", { buffer = review }).text:find("hunter2", 1, true))
t.eq(t.api.try(agent, "buffer.read", { buffer = review }).error.kind, "permission_denied")
t.keys "M-x window.delete_others RET"

local lines = {}
for n = 1, 20 do
  lines[n] = "KEY" .. n .. "=v" .. n
end
write(".env", table.concat(lines, "\n") .. "\n")
lines[1], lines[20] = "KEY1=new", "KEY20=new"
local proposal = { path = dir .. "/.env", text = table.concat(lines, "\n") .. "\n" }
local pending = t.api.send(agent, "review.propose", proposal)
t.ok(t.api.wait_screen("Proposal  .env", 5000), t.screen())
local shown = buffer_id(user, "proposal: .env")
t.eq(t.api.try(agent, "buffer.read", { buffer = shown }).error.kind, "permission_denied")
select "proposal: .env"
t.lua [[
  local text = ned.buffer.current():text()
  ned.view.current():set_selections({ assert(text:find("+KEY1=new", 1, true)) - 1 })
]]
t.keys "M-x review.keep RET M-x review.finish RET"
local answer = t.api.wait(pending).result
t.eq(answer.outcome, "partial")
t.eq(answer.text, nil, "what the user kept holds the rest of the file")
t.ok(read(".env"):find("KEY1=new", 1, true) and read(".env"):find("KEY20=v20", 1, true), read(".env"))

local root = (dir:match("^%a:") or "") .. "/"
for _, method in ipairs { "checkpoint.create", "checkpoint.list", "checkpoint.diff", "review.open" } do
  local outside = t.api.send(agent, method, { path = root })
  t.ok(t.api.wait_screen("wants " .. method .. " " .. root, 5000), t.screen())
  t.keys "M-x notify.act RET deny RET"
  t.eq(t.api.wait(outside).error.kind, "permission_denied", method)
end
