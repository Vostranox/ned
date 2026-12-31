-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Trust review shows each file once with inline changes since its last trusted version.
-- ext: proc

local t = ned.test
t.scheme "ned-adv360"

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s\n%s"):format(what, t.screen(), t.buffer("Messages") or ""))
end

local function tasks(dir)
  return t.lua(("local p = ned.project.info(%q) return p and #p.tasks"):format(dir))
end

t.file("test/.project", "")
t.file("test/.ned/project.toml", '[[tasks]]\nname = "run"\ncmd = "make && ./exe"\n')
local main = t.file("test/main.c", "int main(void) { return 0; }\n")
local src = main:match("^(.*)/main%.c$")
t.open(main)
wait_for(function() return t.screen():find("Trust .ned/project.toml of test? (M-y, M-n, M-v view)", 1, true) end,
  "the question")
t.keys "M-y"
wait_for(function() return tasks(src) == 1 end, "the trusted task")

t.file("test/.ned/project.toml", '[[tasks]]\nname = "run"\ncmd = "make && ./exe "\n')
t.open(t.file("test/util.c", "int util;\n"))
wait_for(function() return tasks(src) == 0 end, "the changed task held back")
t.keys "M-x project.review_trust RET"
wait_for(function() return t.buffer("project trust: test") ~= nil end, "the review")

local review = t.buffer("project trust: test")
t.ok(not review:find("(project.trust)", 1, true), review)
t.ok(review:find('── .ned/project.toml (undecided): tasks ── 1 change since trusted\n[[tasks]]\nname = "run"\n\z
  cmd = "make && ./exe "\n', 1, true), review)
t.ok(not review:find("sha256", 1, true) and not review:find("Changes since", 1, true), "no unified diff: " .. review)
t.eq(select(2, review:gsub("cmd =", "")), 1, "the file once")

local look = t.lua [[
  local b = ned.buffer.get("project trust: test")
  local seen = {}
  for _, d in ipairs(ned.decor.namespace("project-trust"):get(b)) do
    seen[#seen + 1] = d.kind .. " " .. (d.face or "") .. " " .. (d.text or "")
  end
  table.sort(seen)
  return table.concat(seen, "\n")
]]
t.ok(look:find('virtual_lines  cmd = "make && ./exe"', 1, true), look)
t.ok(look:find("line_face compare-added", 1, true), look)
t.ok(look:find("underlay compare-word-added", 1, true), look)
t.ok(look:find("overlay  \u{2423}", 1, true), look)
t.ok(look:find("highlight syntax-", 1, true), "TOML's colours: " .. look)
t.lua [[ ned.spawn(function() ned.command.run("window.delete_others") end) ]]
t.settle()
local screen = t.screen()
t.ok(screen:find('cmd = "make && ./exe"', 1, true), screen)
t.ok(screen:find('cmd = "make && ./exe\u{2423}"', 1, true), screen)

t.lua [[ ned.keys.set("project-trust", "<f6>", "project.trust") ]]
t.settle()
t.eq(t.buffer("project trust: test"), review, "changing a binding leaves the review intact")
t.keys "<f6>"
t.expect_echo "Trusted the settings of test (tasks)"
t.eq(t.buffer("project trust: test"), nil, "the review closes")
wait_for(function() return tasks(src) == 1 end, "the task trusted as the review showed it")
