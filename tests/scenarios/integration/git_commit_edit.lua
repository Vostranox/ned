-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: api, git, term

-- A terminal's git commit opens the message through ned-edit and updates repository status.

local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then
  print("integration/git_commit_edit: this build has no terminal engine")
  return
end
local server = t.api.start()
t.ok(server.edit, "the ned-edit helper exists (cargo build -p ned)")
local dir = t.git.fixture("demo")
t.open(dir .. "/a.txt")
t.lua [[ ned.buffer.current():insert(0, "staged line\n") ]]
t.keys "C-x C-s"
t.eq(t.git.git(dir, "add", "a.txt").code, 0)
t.keys "M-x git.status_dwim RET"
t.git.wait(20000)
t.eq(t.lua "return ned.buffer.current().name", "demo", "the status shows")
t.ok(t.screen():find("Staged changes", 1, true), "the staged change: " .. t.screen())

local function commit(flag)
  local terminal = t.lua(([[
    return ned.terminal.open {
      cmd = %s, cwd = %q, name = "commit", placement = "hidden",
    }:buffer().name
  ]]):format(t.source({ "git", "commit", flag }), dir))
  local name = t.api.wait_session(20000)
  t.eq(name, "COMMIT_EDITMSG")
  t.eq(t.lua(("return ned.buffer.get(%q).mode"):format(name)), "git-commit-message")
  t.lua([[
    local b = ned.buffer.get("COMMIT_EDITMSG")
    for _, v in ipairs(ned.view.list()) do
      if v.buffer == b then v:select() return end
    end
    ned.view.current():set_buffer(b)
  ]])
  return terminal
end

commit()
t.lua [[ ned.buffer.current():insert(0, "Commit from the terminal") ]]
t.keys "C-c C-c"
local done = false
for _ = 1, 200 do
  t.git.wait(200)
  if t.git.git(dir, "log", "-1", "--format=%s").stdout == "Commit from the terminal\n" then
    done = true
    break
  end
end
t.ok(done, "git committed the message")
t.eq(#t.api.sessions(), 0, "the session ended")

t.lua [[
  for _, v in ipairs(ned.view.list()) do
    if v.buffer.name == "demo" then v:select() return end
  end
  ned.view.current():set_buffer(ned.buffer.get("demo"))
]]
t.keys "g"
t.git.wait(20000)
t.ok(not t.screen():find("Staged changes", 1, true), "nothing is staged any more: " .. t.screen())
t.ok(t.screen():find("Commit from the terminal", 1, true), "the recent commit shows: " .. t.screen())

local function check_preview(terminal, heading, expected)
  t.keys "C-c d"
  t.ok(t.api.wait_screen(heading, 20000), t.screen())
  t.ok(t.git.wait(20000))
  t.eq(t.lua("return ned.buffer.current().name"), "COMMIT_EDITMSG")
  local diff = t.buffer("diff: demo") or ""
  t.ok(diff:find(expected, 1, true) and not diff:find("later edit", 1, true), diff)
  t.keys "C-c C-k"
  t.ok(t.term.wait_exit(terminal, 20000))
end

-- Amending a clean index shows the last commit. --all sees the file as Git prepared it.
check_preview(commit("--amend"), "Changes in amended commit", "+staged line")
t.file(dir .. "/README.md", "tracked edit\n")
local terminal = commit("--all")
t.file(dir .. "/README.md", "later edit\n")
check_preview(terminal, "Staged changes", "+tracked edit")
