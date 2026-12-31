-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Checkpoint lists and restores distinguish session IDs that differ only in punctuation.
-- ext: git

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture "demo"
local file = dir .. "/turn.txt"

local function write(text)
  local f = assert(io.open(file, "wb"))
  f:write(text)
  f:close()
end

local function read()
  local f = assert(io.open(file, "rb"))
  local text = f:read "a"
  f:close()
  return text
end

local function task(body)
  t.lua("answer = nil; ned.spawn(function() answer = { pcall(function() " .. body .. " end) } end)")
  for _ = 1, 200 do
    if t.lua "return answer ~= nil" then
      t.ok(t.lua "return answer[1]", t.lua "return tostring(answer[2])")
      return t.lua "return answer[2]"
    end
    t.git.wait(100)
  end
  error("no answer: " .. body)
end

t.lua(([[
  dir = %q
  colon = ned.agents.external { kind = "claude", native_id = "a:b", project = dir }
  underscore = ned.agents.external { kind = "claude", native_id = "a_b", project = dir }
]]):format(dir))

write "state of a:b\n"
local ref = task [[ return ned.checkpoint.create { path = dir, session = colon, label = "one" }.ref ]]
t.ok(ref:find("/a%3Ab/1", 1, true), ref)
write "state of a_b\n"
ref = task [[ return ned.checkpoint.create { path = dir, session = underscore, label = "two" }.ref ]]
t.ok(ref:find("/a_b/1", 1, true), ref)
write "later\n"

local function listed(session)
  return task(([[
    local out = {}
    for _, c in ipairs(ned.checkpoint.list { path = dir, session = %s }.checkpoints) do
      out[#out + 1] = c.session .. " " .. c.n .. " " .. c.label
    end
    return table.concat(out, ", ")
  ]]):format(session))
end
t.eq(listed "colon", "a:b 1 one")
t.eq(listed "underscore", "a_b 1 two")
t.eq(listed [["a:b"]], "a:b 1 one")

task [[ return ned.checkpoint.restore { path = dir, session = colon }.ref ]]
t.eq(read(), "state of a:b\n")
t.eq(listed "colon", "a:b 2 before restore, a:b 1 one")
t.eq(listed "underscore", "a_b 1 two")

-- Both drafts predate the turn. The rule file excludes itself.
t.file(dir .. "/.gitignore", ".gitignore\n*.draft\n")
t.file(dir .. "/minutes.draft", "meeting notes\n")
t.file(dir .. "/private.draft", "personal notes\n")
task [[ ned.checkpoint.create { path = dir, session = "drafts" } ]]
assert(os.rename(dir .. "/minutes.draft", dir .. "/minutes.txt"))
t.file(dir .. "/.gitignore", ".gitignore\n")
t.file(dir .. "/fresh.txt", "added\n")
t.eq(task [[
  local files = ned.checkpoint.diff { path = dir, session = "drafts" }.files
  return #files == 1 and files[1].path
]], "fresh.txt")

-- An addition first seen in a visible tree stays reviewable after being ignored.
t.file(dir .. "/.gitignore", "*.bak\n")
task [[ ned.checkpoint.create { path = dir, session = "visible" } ]]
t.file(dir .. "/worker.py", "work\n")
task [[ ned.checkpoint.create { path = dir, session = "visible" } ]]
t.file(dir .. "/.gitignore", "*.bak\nworker.py\n")
task [[ ned.checkpoint.create { path = dir, session = "visible" } ]]
t.file(dir .. "/.gitignore", "*.bak\n*.old\n")
t.eq(task [[
  local files = ned.checkpoint.diff { path = dir, session = "visible", n = 1 }.files
  return #files == 2 and files[2].path
]], "worker.py")
