-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A failed package install can be retried in the same session against the current lockfile.
-- ext: git, proc

local t = ned.test
t.scheme "ned-adv360"

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.wait_idle(20)
  end
  error(("timed out waiting for %s\n%s\n%s"):format(what, t.buffer("Messages") or "", t.buffer("ned-packages") or ""))
end

local function state(name)
  return t.lua(("local p = ned.pkg.info(%q) return p and p.state"):format(name))
end

local base = t.lua "return ned.dirs.config"
local dir = base:gsub("/[^/]+$", "") .. "/remote/ned-hello"
t.config(([[
  changes = {}
  ned.on("pkg.changed", function(ev) changes[#changes + 1] = ev.data.kind end)
  deliveries = 0
  ned.pkg.add { %q, config = function()
    local version = require("hello").version
    ned.command.define("hello.show", { doc = "Show the loaded version.", run = function() shown = version end })
    ned.on("hello.ping", function() deliveries = deliveries + 1 end)
  end }
]]):format(dir))
wait_for(function() return state("hello") == "failed" end, "the failed install")

local module = dir .. "/lua/hello/init.lua"
t.file(module, "return { version = 1 }\n")
local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, table.concat({ ... }, " ") .. ": " .. tostring(out.stderr))
  return out.stdout:gsub("%s+$", "")
end
local deep = "one.two.three.four.five.six.seven.eight.nine"
local removed = dir .. "/lua/" .. deep:gsub("%.", "/") .. ".lua"
t.file(removed, "return 42")
git("init", "-q", "-b", "main")
git("add", ".")
git("commit", "-q", "-m", "first")
local first = git("rev-parse", "HEAD")
t.keys "M-x pkg.install RET"
wait_for(function() return state("hello") == "loaded" end, "the retried install")
t.eq(t.lua "return require('hello').version", 1)
local checkout = t.lua "return ned.dirs.data" .. "/packages/hello"
t.eq(t.git.git(checkout, "config", "--local", "--get", "remote.origin.promisor").code, 1,
  "a local clone must not mark its origin as a partial clone provider")

t.file(module, "return { version = 2 }\n")
t.eq(t.lua(("return require(%q)"):format(deep)), 42)
assert(os.remove(removed))
git("commit", "-q", "-am", "second")
t.keys "M-x pkg.update RET"
wait_for(function() return t.buffer("ned-packages: update") ~= nil end, "the update review")
t.keys "M-x pkg.update_apply RET"
wait_for(function() return t.buffer("ned-packages: update") == nil end, "the update")
t.eq(t.lua(("return package.loaded[%q] == nil"):format(deep)), true, "removed modules leave the cache")
local lock = base .. "/ned-lock.toml"
local second = git("rev-parse", "HEAD")
local file = assert(io.open(lock, "rb"))
local text = file:read("a"):gsub(second, first)
file:close()
file = assert(io.open(lock, "wb"))
file:write(text)
file:close()
t.keys "M-x pkg.sync RET"
wait_for(function()
  return (t.buffer("Messages") or ""):find("[ned] pkg.sync: 1 package(s) done", 1, true) ~= nil
end, "the requested sync")

wait_for(function() return state("hello") == "loaded" end, "the synced package")
t.eq(t.git.git(checkout, "rev-parse", "HEAD").stdout:gsub("%s+$", ""), first, "the checkout follows the lock")
t.eq(t.lua "return table.concat(changes, ' ')", "install update sync", "pkg.changed names each job")

t.file(module, "return { version = 3 }\n")
git("commit", "-q", "-am", "third")
local third = git("rev-parse", "HEAD")
local function sync_to(rev)
  local f = assert(io.open(lock, "wb"))
  f:write((text:gsub(first, rev)))
  f:close()
  t.keys "M-x pkg.sync RET"
end

local hook = t.file("edit-during-fetch", ([[
case " $* " in
  *" fetch "*) if test -f "$0.swap"; then mv "$0.swap" %q; fi ;;
esac
]]):format(lock))
t.file(hook .. ".swap", text)
t.lua(("ned.opt.git.program = %q"):format(t.proc.script(hook, "before_git")))
sync_to(third)
wait_for(function() return t.buffer("ned-packages"):find("lockfile changed during checkout", 1, true) end,
  "the target changed during fetch")
t.eq(t.git.git(checkout, "rev-parse", "HEAD").stdout:gsub("%s+$", ""), first)
t.eq(t.proc.run("cat", lock).stdout, text)
sync_to(third)
wait_for(function() return t.lua "return ned.pkg.info('hello').rev" == third end, "the previously unseen revision")
wait_for(function() return t.lua "return #changes" == 4 end, "the new lock")
t.eq(t.lua "return require('hello').version", 3)

sync_to(("f"):rep(40))
wait_for(function() return t.lua [[ return ned.pkg.info("hello").error ~= nil ]] end, "failed fetch")
t.eq(state("hello"), "loaded")
t.keys "M-x hello.show RET"
t.eq(t.lua [[ return shown ]], 3)
sync_to(first)
wait_for(function() return t.lua "return #changes" == 5 end, "retried sync")
t.keys "M-x hello.show RET"
t.eq(t.lua [[ return shown ]], 1)
t.lua [[ ned.emit("hello.ping") ]]
t.eq(t.lua [[ return deliveries ]], 1, "only the new hook runs")

local function manifest(body)
  t.file(dir .. "/ned-plugin.toml", "name = 'hello'\n" .. body)
  git("add", "ned-plugin.toml")
  git("commit", "-q", "-m", "change manifest")
  return git("rev-parse", "HEAD")
end
sync_to(manifest("ned = '^99'\n"))
wait_for(function() return t.lua "return #changes" == 6 end, "refused revision")
t.eq(state("hello"), "failed")
t.eq(t.lua [[ return ned.command.describe("hello.show") == nil ]], true)
t.expect_messages("1 failed to load")
sync_to(manifest("[lazy]\ncommands = ['hello.old']\n"))
wait_for(function() return state("hello") == "lazy" end, "new lazy manifest")
t.ok(t.lua [[ return ned.command.describe("hello.old") ~= nil ]])
manifest("[lazy]\ncommands = ['hello.show']\n")
t.keys "M-x pkg.update RET"
wait_for(function() return t.buffer("ned-packages: update") ~= nil end, "replacement lazy manifest")
t.keys "M-x pkg.update_apply RET"
wait_for(function() return t.buffer("ned-packages: update") == nil end, "applied lazy manifest")
t.eq(t.lua [[ return ned.command.describe("hello.old") == nil ]], true)
t.eq(state("hello"), "lazy")
t.keys "M-x hello.show RET"
t.eq(t.lua [[ return shown ]], 3)
sync_to(third)
wait_for(function() return t.lua "return #changes" == 9 end, "back to the installed revision")
t.lua(([[ ned.pkg.add { %q } ]]):format(dir))
wait_for(function() return state("hello") == "loaded" end, "the installed checkout")
t.eq(t.lua "return ned.pkg.info('hello').rev", third, "startup remembers the installed revision")

local original = t.proc.run("cat", lock).stdout
local other = dir:gsub("/remote/", "/other/")
local changed = ([[ ned.pkg.add { %q, config = function() wrong_source = true end } ]]):format(other)
t.lua(changed)
wait_for(function() return state("hello") == "failed" end, "a conflicting lock source")
t.ok(t.lua [[ return ned.pkg.info("hello").error ]]:find("lockfile", 1, true))
t.keys "M-x pkg.update RET"
wait_for(function()
  return t.buffer("Messages"):find("1 package check(s) failed", 1, true)
end, "a refused update from the old source")
t.eq(t.buffer("ned-packages: update"), nil)
t.eq(t.proc.run("cat", lock).stdout, original)
t.file(lock, "format = 1\n")
t.lua(changed)
wait_for(function() return state("hello") == "failed" end, "a conflicting origin without a lock")
t.ok(t.lua [[ return ned.pkg.info("hello").error ]]:find("origin", 1, true))
t.eq(t.lua "return wrong_source", nil)
t.file(lock, original)

local function library(name)
  local root = dir:gsub("ned%-hello$", "ned-" .. name)
  t.file(root .. "/lua/" .. name .. ".lua", "return 42\n")
  t.eq(t.git.git(root, "init", "-q", "-b", "main").code, 0)
  t.eq(t.git.git(root, "add", ".").code, 0)
  t.eq(t.git.git(root, "commit", "-q", "-m", "library").code, 0)
  return root
end
local function parent(dependency, module_name)
  local ok, err = t.config(([[
    starts = 0
    answer = nil
    ned.pkg.add { %q, deps = { %q }, config = function()
      starts = starts + 1
      answer = require(%q)
      ned.command.define("hello.answer", { doc = "Show the answer.", run = function() ned.message("ok") end })
    end }
  ]]):format(dir, dependency, module_name))
  t.ok(ok, err)
end
parent(library("extra"), "extra")
wait_for(function() return state("hello") == "loaded" end, "a new dependency installed at startup")
t.eq(t.lua "return answer", 42)
t.eq(t.lua "return starts", 1)
parent(dir:gsub("ned%-hello$", "ned-needed"), "needed")
wait_for(function() return state("needed") == "failed" and state("hello") == "failed" end, "failed dependency")
t.ok(t.lua [[ return ned.pkg.info("hello").error ]]:find("dependency needed", 1, true))
t.eq(t.lua "return starts", 0)
library("needed")
t.keys "M-x pkg.install RET"
wait_for(function() return state("hello") == "loaded" end, "the dependent after retry")
t.eq(t.lua "return answer", 42)
t.eq(t.lua "return starts", 1)
t.file(base .. "/init.lua", "")
t.keys "M-x settings.reload RET"
wait_for(function() return state("hello") == nil end, "the removed git package")
t.eq(state("needed"), nil)
t.eq(t.lua [[ return ned.command.describe("hello.answer") == nil and package.loaded.needed == nil ]], true)

t.file(dir .. "/build.sh", "git rev-parse HEAD > .ned-rev\nexit 1\n")
git("add", "build.sh")
local broken = manifest("")
local add = ([[
  ned.pkg.add { %q, name = "retry", build = { "sh", "build.sh" }, config = function() ran = true end }
]]):format(dir)
t.lua(add)
wait_for(function() return state("retry") == "failed" end, "a failed first build")
local worktree = t.lua "return ned.dirs.data" .. "/packages/retry"
t.eq(t.proc.run("cat", worktree .. "/.ned-rev").stdout:gsub("%s+$", ""), broken)
t.lua("ned.opt.pkg.auto_install = false\n" .. add)
wait_for(function() return state("retry") == "not installed" end, "the unbuilt checkout after reload")
t.eq(t.lua "return ran", nil)
t.file(dir .. "/build.sh", "exit 0\n")
git("commit", "-q", "-am", "fix the build")
local fixed = git("rev-parse", "HEAD")
t.keys "M-x pkg.install RET"
wait_for(function() return state("retry") == "loaded" end, "the fixed default branch")
t.eq(t.lua "return ned.pkg.info('retry').rev", fixed)
t.eq(t.lua "return ran", true)
t.eq(t.proc.run("cat", worktree .. "/.ned-rev").stdout:gsub("%s+$", ""), broken, "worktree files stay put")
