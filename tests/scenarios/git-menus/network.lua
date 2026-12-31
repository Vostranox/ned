-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Fetch, pull and push use the selected remotes and handle cancellation during SSH prompts.
-- ext: api, git

local t = ned.test
local setup = t.git.fixture_step
t.scheme "ned-adv360"
t.ok(t.api.start().askpass, "the server installed ned's askpass helper")
local base = t.file("net/README", "fixture\n"):match("^(.*)/README$")
local work, other = base .. "/work", base .. "/other"
-- The fixture's own configuration names programs, which run only in a trusted project.
t.lua(("ned.opt.project.trusted_dirs = { %q }"):format(base))

local function git(dir, ...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, table.concat({ ... }, " ") .. ": " .. out.stderr)
  return out.stdout
end

local function settle()
  t.ok(t.git.wait(20000), "the repositories and the git buffers settle")
end

local function press(keys)
  t.keys(keys)
  settle()
end

local function eventually(check, what)
  for _ = 1, 100 do
    if check() then
      return
    end
    t.ok(t.git.wait(20000), "the repository settles")
    t.settle()
  end
  t.ok(check(), what)
end

local function log()
  press "$"
  local text = t.buffer("process: work") or ""
  press "q"
  return text
end

setup(base, "init", "-q", "--bare", "-b", "main", "origin.git")
setup(base, "init", "-q", "-b", "main", "work")
t.file("net/work/a.txt", "one\n")
setup(work, "add", "a.txt")
setup(work, "commit", "-q", "-m", "First")
setup(work, "remote", "add", "origin", "../origin.git")
setup(work, "push", "-q", "-u", "origin", "main")
setup(base, "clone", "-q", "origin.git", "other")
t.file("net/other/b.txt", "two\n")
setup(other, "add", "b.txt")
setup(other, "commit", "-q", "-m", "Second")
setup(other, "push", "-q")

t.git.open(work)
t.open(work .. "/a.txt")
press "M-x git.status_dwim RET"

press "f"
press "u"
t.eq(git(work, "rev-parse", "origin/main"), git(other, "rev-parse", "HEAD"), "f u fetched origin")
t.ok(log():find("fetch --progress origin", 1, true), "f u runs git fetch --progress origin")

press "F"
press "u"
t.ok(io.open(work .. "/b.txt"), "F u pulled b.txt")
t.ok(log():find("pull --progress origin refs/heads/main", 1, true), "F u pulls the upstream's merge ref")

t.file("net/work/c.txt", "three\n")
setup(work, "add", "c.txt")
setup(work, "commit", "-q", "-m", "Third")
press "P"
press "p"
t.ok(t.screen():find("Set branch.main.pushRemote and push there (default origin)", 1, true), t.screen())
press "RET"
eventually(function()
  return t.git.git(base .. "/origin.git", "rev-parse", "main").stdout == git(work, "rev-parse", "HEAD")
end, "P p pushed")
t.eq(git(work, "config", "branch.main.pushRemote"), "origin\n", "the push remote is saved")
t.eq(git(base .. "/origin.git", "rev-parse", "main"), git(work, "rev-parse", "HEAD"), "P p pushed")
t.ok(log():find("push -v --progress origin refs/heads/main:refs/heads/main", 1, true), "P p's refspec")

setup(other, "checkout", "-q", "-b", "topic")
t.file("net/other/t.txt", "topic\n")
setup(other, "add", "t.txt")
setup(other, "commit", "-q", "-m", "Topic")
setup(other, "push", "-q", "origin", "topic")
setup(other, "checkout", "-q", "main")
press "f"
press "o"
press "RET"
t.type "topic"
settle()
press "RET"
eventually(function()
  return t.git.git(work, "rev-parse", "--verify", "-q", "origin/topic").stdout == git(other, "rev-parse", "topic")
end, "f o fetched topic")
t.ok(log():find("fetch --progress origin refs/heads/topic", 1, true), "a first fetch asks for the branch")
press "f"
press "r"
press "RET"
t.type "refs/heads/topic:refs/remotes/origin/other"
settle()
press "RET"
eventually(function()
  return t.git.git(work, "rev-parse", "--verify", "-q", "origin/other").stdout == git(other, "rev-parse", "topic")
end, "f r fetched the refspec")
t.ok(
  log():find("fetch --progress origin refs/heads/topic:refs/remotes/origin/other", 1, true),
  "f r runs git fetch --progress origin REFSPEC"
)

press "f"
press "- p"
press "u"
t.ok(log():find("fetch --progress --prune origin", 1, true), "the pressed switch reaches git")
press "M-x"
t.type "git.fetch_upstream"
settle()
press "RET"
local fetches = {}
for line in log():gmatch("[^\n]*fetch %-%-progress[^\n]*") do
  fetches[#fetches + 1] = line
end
local plain = "fetch --progress origin"
t.eq(fetches[#fetches]:sub(-#plain), plain, "M-x git.fetch_upstream: " .. fetches[#fetches])

setup(other, "pull", "-q")
t.file("net/other/d.txt", "four\n")
setup(other, "add", "d.txt")
setup(other, "commit", "-q", "-m", "Fourth")
setup(other, "push", "-q")
t.keys "F"
t.advance(300)
t.keys "u"
settle()
eventually(function()
  return io.open(work .. "/d.txt") ~= nil
end, "F u pulled d.txt")
t.ok(not (t.buffer("Messages") or ""):find("Nothing to unstage", 1, true), "u never reached the buffer")

local ssh = t.file("net/fake-ssh.sh", table.concat({
  "host=$1",
  "for last; do :; done",
  "if [ \"$host\" = slow ]; then trap '' INT; sleep 30; fi",
  "if [ \"$host\" = pause ]; then sleep 2; fi",
  "if [ \"$host\" = module ]; then",
  "  echo ask >> \"$0.log\"",
  "  \"$SSH_ASKPASS\" \"module's password: \" </dev/null",
  "  sleep 30; exit 1",
  "fi",
  "if [ \"$host\" = fake ]; then",
  "  n=0; ok=",
  "  while [ $n -lt 3 ]; do",
  "    n=$((n+1)); echo ask >> \"$0.log\"",
  "    \"$SSH_ASKPASS\" \"fake's password: \" > \"$0.pw\" </dev/null",
  "    if [ \"$(cat \"$0.pw\")\" = secret ]; then ok=1; break; fi",
  "    echo 'Permission denied, please try again.' >&2",
  "  done",
  "  rm -f \"$0.pw\"",
  "  [ -n \"$ok\" ] || { echo 'fake: Permission denied (password).' >&2; exit 255; }",
  "fi",
  "exec sh -c \"$last\"",
}, "\n") .. "\n")
setup(work, "config", "core.sshCommand", "sh " .. ssh)
setup(work, "config", "ssh.variant", "simple")
setup(work, "remote", "add", "secure", "fake:" .. base .. "/origin.git")
setup(work, "remote", "add", "slow", "slow:" .. base .. "/origin.git")
setup(work, "remote", "add", "pause", "pause:" .. base .. "/origin.git")

-- The 200 ms delay before backgrounding must start when the remote is submitted.
local function fetch_remote(remote)
  press "f"
  t.keys "e"
  t.ok(t.api.wait_screen("Fetch remote", 20000), "the remote prompt opens")
  t.type(remote)
  t.keys "RET"
end

-- Redisplay before the gate and Git both announce the job at 200 ms.
fetch_remote "secure"
t.advance(100)
t.ok(t.api.wait_screen("fake's password", 20000), "the askpass prompt opens in the editor")
t.advance(200)
t.ok(t.screen():find("fake's password", 1, true), "the prompt stays visible as the fetch goes into the background")
t.advance(31000)
t.ok(t.screen():find("fake's password", 1, true), "the silence warning leaves the prompt visible")
t.type "secret"
t.ok(t.screen():find("******", 1, true), "one star per character")
t.ok(not t.screen():find("secret", 1, true), "the password is masked while typing")
press "RET"
t.ok(not t.screen():find("secret", 1, true), "the password is never shown")
t.eq(git(work, "rev-parse", "secure/main"), git(work, "rev-parse", "origin/main"), "fetched through ssh")
t.ok(log():find("fetch --progress secure", 1, true))

local function asks()
  local f = io.open(ssh .. ".log")
  local text = f and f:read("a") or ""
  if f then
    f:close()
  end
  return select(2, text:gsub("ask\n", ""))
end
setup(work, "update-ref", "-d", "refs/remotes/secure/main")
fetch_remote "secure"
t.advance(300)
t.ok(t.api.wait_screen("fake's password", 20000), "the askpass prompt opens again")
t.keys "C-g"
settle()
eventually(function()
  local entry
  for line in log():gmatch("[^\n]*fetch %-%-progress secure[^\n]*") do
    entry = line
  end
  return entry ~= nil and not entry:match("^%s*run ")
end, "the refused fetch ends")
t.ok(not t.screen():find("fake's password", 1, true), "no second prompt: " .. t.screen())
t.ok(log():find("fetch stopped", 1, true), "the refusal stopped git")
t.ok(t.git.git(work, "rev-parse", "--verify", "-q", "secure/main").code ~= 0, "the refused fetch failed")

fetch_remote "slow"
t.keys "C-g"
settle()
local text = log()
local entry = text:match("[^\n]*fetch %-%-progress slow[^\n]*")
t.ok(entry and not entry:match("^%s*0 "), "the cancelled fetch failed: " .. tostring(entry))
t.ok(not entry:match("^%s*run "), "it no longer runs")

fetch_remote "pause"
t.settle()
t.advance(1000)
t.settle()
t.keys "C-g"
t.settle()
settle()
t.eq(git(work, "rev-parse", "pause/main"), git(work, "rev-parse", "origin/main"), "the fetch ran to its end")
local paused = log():match("[^\n]*fetch %-%-progress pause[^\n]*")
t.ok(paused and paused:match("^%s*0 "), "and succeeded: " .. tostring(paused))


local oid = git(work, "rev-parse", "HEAD"):match("%S+")
for _, path in ipairs({ "one", "two", "three" }) do
  setup(work, "config", "-f", ".gitmodules", "submodule." .. path .. ".path", path)
  setup(work, "config", "-f", ".gitmodules", "submodule." .. path .. ".url", "module:" .. base .. "/origin.git")
  setup(work, "update-index", "--add", "--cacheinfo", "160000", oid, path)
end
setup(work, "add", ".gitmodules")
t.lua(('ned.env.set("GIT_SSH_COMMAND", %q); ned.env.set("GIT_SSH_VARIANT", "simple")'):format("sh " .. ssh))
press "g"
press "'"
local before = asks()
t.keys "U"
t.advance(300)
t.ok(t.api.wait_screen("module's password", 20000), "a module asks through ned")
t.keys "C-g"
settle()
t.ok(log():find("submodule update stopped", 1, true), "the refusal stopped the update")
t.ok(not t.screen():find("module's password", 1, true), "no new prompt")
t.eq(asks() - before, 1, "no second round of module clones")

-- The module entries are already staged, so staging all tracked changes needs confirmation.
t.file("net/work/a.txt", "changed after refusal\n")
press "g"
t.keys "S"
eventually(function() return t.screen():find("Stage all changes? (y or n)", 1, true) end, "the stage confirmation")
press "y"
t.eq(git(work, "diff", "--cached", "--name-only", "--", "a.txt"), "a.txt\n")
