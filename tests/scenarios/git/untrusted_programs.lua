-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Browsing an untrusted repository must never run programs named in its Git configuration.
-- ext: git, proc

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.prompt.inline_reveal = "always" ]]
local dir = t.git.fixture("demo"):gsub("\\", "/")
t.resize(#dir + 100, 24)

local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, table.concat({ ... }, " ") .. ": " .. out.stderr)
  return out.stdout
end

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.git.wait(20)
    t.settle()
    if ready() then return end
  end
  error(("timed out waiting for %s\n%s\n%s"):format(what, t.screen(), t.buffer("Messages") or ""))
end

local function ran(name)
  local marker = io.open(dir .. "/.git/ran-" .. name, "rb")
  if marker then marker:close() end
  return marker ~= nil
end

local function forget()
  for _, name in ipairs { "smudge", "clean", "monitor" } do os.remove(dir .. "/.git/ran-" .. name) end
end

local function messages() return t.buffer("Messages") or "" end

t.file(dir .. "/.git/info/attributes", "a.txt filter=own\n")
git("config", "filter.own.clean", "echo ran > .git/ran-clean; cat")
git("config", "filter.own.smudge", "echo ran > .git/ran-smudge; cat")
git("config", "core.fsmonitor", "echo ran > .git/ran-monitor; false")
forget()

t.open(dir .. "/a.txt")
local notice = "git runs without core.fsmonitor, filter.own.clean, filter.own.smudge, which only the repository itself names"
wait_for(function() return messages():find(notice, 1, true) end, "the notice")
t.ok(not messages():find("\\[project", 1, true), "the notice names the key")
wait_for(function() return messages():find("The git gutter cannot read a.txt", 1, true) end, "the gutter's line")
t.ok(messages():find("(project.review_trust)", 1, true), messages())

t.keys "M-x project.find_file RET"
wait_for(function() return t.screen():find("b.py", 1, true) end, "the project's files")
t.keys "C-g"
t.keys "M-x git.status_dwim RET"
wait_for(function() return (t.buffer("demo") or ""):find("Blocked:  core.fsmonitor", 1, true) end, "the status line")
t.ok(t.git.wait(20000))
for _, line in ipairs { "git runs without", "The git gutter cannot read a.txt" } do
  local _, said = messages():gsub(line, "")
  t.eq(said, 1, line .. ": said once")
end

t.open(dir .. "/a.txt")
t.keys "M-x git.file_stage RET"
wait_for(function() return messages():find("not run without trust: filter.own.clean", 1, true) end, "the refusal")
t.ok(t.git.wait(20000))
t.ok(not (ran "smudge" or ran "clean" or ran "monitor"), "nothing of the repository's ran")

t.keys "M-x project.review_trust RET"
wait_for(function() return t.buffer("project trust: demo") end, "the review")
local review = t.buffer("project trust: demo")
t.ok(review:find("filter.own.smudge = echo ran > .git/ran-smudge; cat\n", 1, true), review)
t.keys "M-x project.trust RET"
wait_for(function() return ran "smudge" end, "the gutter's base through the trusted filter")
t.keys "M-x git.status_dwim RET"
wait_for(function() return ran "monitor" and not t.buffer("demo"):find("Blocked:", 1, true) end, "the trusted status")

t.keys "M-x project.revoke_trust RET"
wait_for(function() return t.buffer("demo"):find("Blocked:", 1, true) end, "the status after revoking")
t.ok(t.git.wait(20000))
forget()
t.keys "M-x git.refresh RET"
t.ok(t.git.wait(20000))
t.settle()
t.ok(not (ran "smudge" or ran "clean" or ran "monitor"), "revoked, nothing runs again")
