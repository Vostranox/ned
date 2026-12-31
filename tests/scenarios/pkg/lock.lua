-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Installation protects unreadable locks and recovers the locked revision after interrupted builds.
-- ext: git, proc

local t = ned.test
t.scheme "ned-adv360"

local function wait_for(ready, what)
  for _ = 1, 500 do
    -- Advance the editor clock independently of the real build.
    t.advance(1)
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s\n%s"):format(what, t.buffer("Messages") or "", t.buffer("ned-packages") or ""))
end

local function state(name)
  return t.lua(("local p = ned.pkg.info(%q) return p and p.state"):format(name))
end

local function cat(path)
  return t.proc.run("cat", path).stdout
end

local file = t.file("src/ned-hello/lua/hello/init.lua", "return { version = 1 }\n")
t.file("src/ned-hello/build.sh", [[
if test -f .revoked; then echo ran > .restarted; fi
if test -f .fail-restore; then echo "restore build refused" >&2; exit 1; fi
if test -f .stall-restore; then
  echo restoring > .restoring
  while test -f .stall-restore; do sleep .02; done
fi
exit 0
]])
local dir = file:match("^(.*)/lua/[^/]+/init%.lua$")
local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, table.concat({ ... }, " ") .. ": " .. tostring(out.stderr))
  return out.stdout
end
git("init", "-q", "-b", "main")
git("add", ".")
git("commit", "-q", "-m", "first release")
git("tag", "v1.0.0")
local first = git("rev-parse", "HEAD"):gsub("%s+$", "")

git("switch", "-qc", "pending")
git("commit", "-q", "--allow-empty", "-m", "Same tree")
git("switch", "-q", "main")

local config = t.lua "return ned.dirs.config"
local lock = config .. "/ned-lock.toml"
local other = '[packages.other]\nsource = "https://example.org/other"\nrev = "' .. ("0123456789"):rep(4) .. '"\n'
t.proc.run("mkdir", "-p", config)
t.proc.run("sh", "-c", ("printf '%%s' 'format = 2\n\n%s' > '%s'"):format(other, lock))
local newer = cat(lock)

local trace_git = t.file("trace-git", [[
printf '%s\n' "$*" >> "$0.args"
]])
local config_text = ([[
  ned.opt.git.program = %q
  ned.pkg.add { %q, version = "^1", build = { "sh", "build.sh" } }
]]):format(t.proc.script(trace_git, "before_git"), dir)
t.config(config_text)
wait_for(function() return state("hello") == "not installed" end, "the package looked at")
t.expect_messages("ned%-lock%.toml: format 2 is newer than this ned reads %(1%): no package is installed until it is fixed")
t.keys "M-x pkg.install RET"
wait_for(function()
  return (t.buffer("Messages") or ""):find("pkg.install: nothing done, the lockfile cannot be read", 1, true) ~= nil
end, "the refused install")
t.eq(cat(lock), newer, "the lock it could not read stays as it was")
t.eq(state("hello"), "not installed")

t.proc.run("sh", "-c", ("printf '%%s' 'format = 1\n\n%s' > '%s'"):format(other, lock))
t.keys "M-x pkg.install RET"
wait_for(function()
  return (t.buffer("Messages") or ""):find("pkg.install: 1 package(s) done", 1, true)
end, "the install")
t.eq(state("hello"), "loaded")
local checkout = t.lua "return ned.dirs.data" .. "/packages/hello"
local receipt = t.lua "return ned.dirs.data" .. "/package-receipts/hello"
local function built()
  return cat(receipt):match('rev = "(%x+)"')
end
t.eq(t.git.git(checkout, "symbolic-ref", "-q", "HEAD").code, 1, "a fresh install detaches HEAD")
local locked = cat(lock)
t.ok(locked:find("%[packages%.other%]"), "the other package keeps its entry:\n" .. locked)
t.ok(locked:find('%[packages%.hello%].-rev = "' .. first .. '"'), locked)

local function review()
  t.keys "M-x pkg.update RET"
  wait_for(function() return t.buffer("ned-packages: update") ~= nil end, "the update review")
end

local function apply_and_check_rollback(failure)
  local before = #t.buffer("ned-packages")
  t.keys "M-x pkg.update_apply RET"
  wait_for(function() return t.buffer("ned-packages: update") == nil end, "the update")
  local log = t.buffer("ned-packages"):sub(before + 1)
  t.ok(log:find(failure, 1, true), log)
  t.eq(t.git.git(checkout, "rev-parse", "HEAD").stdout:gsub("%s+$", ""), first, "the checkout went back")
  t.eq(built(), first, "the receipt names the commit on disk")
  t.eq(cat(lock), locked, "the lock did not move")
  t.eq(cat(checkout .. "/lua/hello/init.lua"), "return { version = 1 }\n", "the files are the first release's")
  t.eq(t.git.git(checkout, "rev-parse", "--verify", "--quiet", "MERGE_HEAD").code, 1, "no merge remains")
end

t.file("src/ned-hello/build.sh", "exit 1\n")
t.file("src/ned-hello/lua/hello/init.lua", "return { version = 2 }\n")
git("commit", "-q", "-am", "second release")
git("tag", "v1.1.0")
local second = git("rev-parse", "HEAD"):gsub("%s+$", "")
review()
apply_and_check_rollback("hello: pkg: sh build.sh failed (")

t.file("src/ned-hello/build.sh", [[
git merge --no-ff --no-commit origin/pending >/dev/null 2>&1 || exit 2
git rev-parse --verify MERGE_HEAD >/dev/null || exit 2
echo 'build failed during merge' >&2
exit 1
]])
git("commit", "-q", "-am", "third release")
git("tag", "v1.2.0")
local third = git("rev-parse", "HEAD"):gsub("%s+$", "")
local merge_failure = "hello: pkg: sh build.sh: build failed during merge"
review()
apply_and_check_rollback(merge_failure)

review()
local merge = t.git.git(checkout, "merge", "--no-ff", "--no-commit", "origin/pending")
t.eq(merge.code, 0, merge.stderr)
t.eq(t.git.git(checkout, "rev-parse", "--verify", "MERGE_HEAD").code, 0)
t.eq(t.git.git(checkout, "diff", "--cached", "--name-only").stdout, "", "the unfinished merge has a clean index")
apply_and_check_rollback(merge_failure)

assert(os.remove(receipt))
t.eq(t.proc.run("mv", dir, dir .. "-away").code, 0)
t.lua(config_text)
wait_for(function() return state("hello") == "loaded" end, "the reinstall")
t.eq(built(), first, "reinstalled at the locked commit")
t.eq(t.proc.run("mv", dir .. "-away", dir).code, 0)

local commands = {}
for command, rev in cat(trace_git .. ".args"):gmatch(" (%a+) %-%-quiet %-%-detach (%x+)\n") do
  commands[#commands + 1] = command .. " " .. rev
end
t.eq(table.concat(commands, "\n"), table.concat({
  "switch " .. first,
  "switch " .. second, "switch " .. first,
  "switch " .. third, "checkout " .. first,
  "checkout " .. third, "checkout " .. first,
  "switch " .. first,
}, "\n"), "each install, update and rollback uses the current operation state")

t.file("src/ned-hello/build.sh", "echo building > .building\nexec sleep 30\n")
git("commit", "-q", "-am", "slow build")
git("tag", "v1.3.0")
review()
local before_build = cat(lock)
local hold = t.file(checkout .. "/.stall-restore", "")
t.keys "M-x pkg.update_apply RET"
wait_for(function() return t.proc.run("test", "-f", checkout .. "/.building").code == 0 end, "build started")
t.expect_messages("pkg%.update_apply %(.* to stop%)")
t.ok(t.lua([[ return ned.modeline.format() ]]):find("pkg.update_apply", 1, true), t.screen())
t.keys "C-g"
wait_for(function() return t.proc.run("test", "-f", checkout .. "/.restoring").code == 0 end, "slow restore")
t.advance(60001)
assert(os.remove(hold))
assert(os.remove(checkout .. "/.restoring"))
wait_for(function() return t.buffer("ned-packages: update") == nil end, "cancelled build recovery")
t.eq(t.git.git(checkout, "rev-parse", "HEAD").stdout:gsub("%s+$", ""), first)
t.eq(built(), first)
t.eq(cat(lock), before_build, "cancellation left the reinstalled lock intact")

-- Both revisions can block in the same build command. A second quit stops recovery.
local slow = git("rev-parse", "HEAD"):gsub("%s+$", "")
local function write_lock(text)
  local file = assert(io.open(lock, "wb"))
  file:write(text)
  file:close()
end
for _, how in ipairs { "quit", "fail" } do
  assert(os.remove(checkout .. "/.building"))
  local marker = t.file(checkout .. (how == "fail" and "/.fail-restore" or "/.stall-restore"), "")
  write_lock((before_build:gsub(first, slow)))
  t.keys "M-x pkg.sync RET"
  wait_for(function() return t.proc.run("test", "-f", checkout .. "/.building").code == 0 end, "sync build")
  local prior = #t.buffer("ned-packages")
  t.keys "C-g"
  if how == "quit" then
    wait_for(function() return t.proc.run("test", "-f", checkout .. "/.restoring").code == 0 end, "restoring")
    t.expect_messages("Restoring package hello %(.* to stop%)")
    t.ok(t.lua [[ return ned.modeline.format() ]]:find("Restoring package hello", 1, true), t.screen())
    t.keys "C-g"
    assert(os.remove(checkout .. "/.restoring"))
  end
  wait_for(function() return state("hello") == "failed" end, "failed recovery")
  local failure = t.buffer("ned-packages"):sub(prior + 1)
  t.ok(failure:find("going back to " .. first .. " failed too", 1, true), failure)
  if how == "fail" then t.ok(failure:find("restore build refused", 1, true), failure) end
  t.expect_messages("going back to " .. first .. " failed too")
  t.expect_echo_match("going back to " .. first .. " failed too")
  t.eq(t.lua [[ return ned.pkg.info("hello").rev == nil ]], true)
  t.eq(t.proc.run("test", "-e", receipt).code, 1)
  assert(os.remove(marker))
  write_lock(before_build)
  t.keys "M-x pkg.sync RET"
  wait_for(function() return state("hello") == "loaded" end, "the next sync")
  t.eq(built(), first)
end

assert(os.remove(checkout .. "/.building"))
t.file(checkout .. "/.revoked", "")
write_lock((before_build:gsub(first, slow)))
t.config(config_text)
wait_for(function() return t.proc.run("test", "-f", checkout .. "/.building").code == 0 end, "automatic sync")
t.file(config .. "/init.lua", "")
t.keys "M-x settings.reload RET"
wait_for(function() return state("hello") == nil end, "the removed build command")
local before = #t.buffer("Messages")
t.keys "M-x pkg.install RET"
wait_for(function()
  return t.buffer("Messages"):find("Every package is installed", before + 1, true)
end, "the end of recovery")
t.eq(t.git.git(checkout, "rev-parse", "HEAD").stdout:gsub("%s+$", ""), first)
t.eq(t.proc.run("test", "-e", checkout .. "/.restarted").code, 1)
t.eq(t.proc.run("test", "-e", receipt).code, 1)
