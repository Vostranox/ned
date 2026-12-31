-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Package jobs serialize installs and recheck the active configuration before publishing results.
-- ext: git, proc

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
  error(("timed out waiting for %s\n%s\n%s"):format(what, t.buffer("Messages") or "", t.buffer("ned-packages") or ""))
end

local function log()
  return t.buffer("ned-packages") or ""
end

local file = t.file("src/ned-hello/lua/hello/init.lua", "return { version = 1 }\n")
local dir = file:match("^(.*)/lua/[^/]+/init%.lua$")
for _, args in ipairs { { "init", "-q", "-b", "main" }, { "add", "." }, { "commit", "-q", "-m", "first" } } do
  t.eq(t.git.git(dir, (table.unpack or unpack)(args)).code, 0)
end

local function waits()
  local _, count = log():gsub("pkg%.install: waits for the package job that runs", "")
  return count
end

local lock = t.lua "return ned.dirs.config" .. "/ned-lock.toml"
t.file(lock, "format = 1\n")
local gate = t.file("build", [[
echo building > "$0.started"
while test -f "$0.hold"; do sleep .02; done
]])
t.file(gate .. ".hold", "")
t.config(([[ ned.pkg.add { %q, build = { "sh", %q } } ]]):format(dir, gate))
wait_for(function() return t.proc.run("test", "-f", gate .. ".started").code == 0 end, "the build")
t.keys "M-x settings.reload RET"
wait_for(function()
  return t.lua [[ local p = ned.pkg.info("hello") return p and p.state == "pending" ]]
end, "the same spec reloaded during the build")
t.keys "M-x pkg.install RET"
wait_for(function() return waits() == 1 end, "the command waiting")
t.expect_messages "pkg%.install %(.* to stop%)"
local activity = t.lua "return ned.modeline.format()"
t.ok(activity:find("pkg.install", 1, true), t.screen())
t.keys "C-g"
t.expect_echo "Cancelled"
t.lua(([[
  ned.pkg.add { %q, config = function() activations = (activations or 0) + 1 end }
  ned.pkg.add { "file:" .. %q, name = "localdev", config = function() ready = true end }
]]):format(dir, dir))
t.settle()
local ready = t.lua "return ready"
local waiting = t.lua "return ned.pkg.info('hello').state"
t.keys "M-x pkg.install RET"
wait_for(function() return waits() == 2 end, "the retry waiting")
assert(os.remove(gate .. ".hold"))
t.eq(ready, true, "the local package loaded during the build")
t.eq(waiting, "pending", "the loader did not inspect an incomplete checkout")
wait_for(function()
  return (t.buffer("Messages") or ""):find("Every package is installed", 1, true) ~= nil
end, "the command after the job")
wait_for(function() return t.lua "return ned.pkg.info('hello').state" == "loaded" end, "the replacement")
t.eq(t.lua "return activations", 1)
local _, completed = t.buffer("Messages"):gsub("Every package is installed", "")
t.eq(completed, 1, "only the retry reached the package list")
local _, clones = log():gsub("hello: install from", "")
t.eq(clones, 1, "one install:\n" .. log())
t.ok(not log():find("failed", 1, true), log())

local function locked() return t.proc.run("cat", lock).stdout end
t.ok(locked():find('%[packages%.hello%].-rev = "' .. t.lua("return ned.pkg.info('hello').rev") .. '"'),
  "a compatible replacement keeps the first lock entry")

local stall = t.file("stall", [[
if ! test -f "$0.started"; then
  echo building > "$0.started"
  exec sleep 30
fi
]])
t.lua(([[ ned.pkg.add { %q, name="stall", build={ "sh", %q } } ]]):format(dir, stall))
wait_for(function() return t.proc.run("test", "-f", stall .. ".started").code == 0 end, "stalled build")
t.keys "C-g"
t.keys "M-x pkg.install RET"
wait_for(function() return t.lua [[ return ned.pkg.info("stall").state == "loaded" ]] end, "retry after quit")
t.ok(locked():find("[packages.stall]", 1, true))
t.lua(([[ ned.pkg.add { %q, name="stall", enabled=false } ]]):format(dir))

assert(os.remove(stall .. ".started"))
t.config(([[ ned.pkg.add { %q, name="removed", build={ "sh", %q } } ]]):format(dir, stall))
wait_for(function() return t.proc.run("test", "-f", stall .. ".started").code == 0 end, "build before reload")
t.file(t.lua("return ned.dirs.config") .. "/init.lua", "")
t.keys "M-x settings.reload RET"
wait_for(function() return t.lua [[ return ned.pkg.info("removed") == nil ]] end, "package rollback")
local before_retry = #t.buffer("Messages")
t.keys "M-x pkg.install RET"
wait_for(function()
  return t.buffer("Messages"):find("Every package is installed", before_retry + 1, true)
end, "the writer released by rollback")
t.ok(not locked():find("[packages.removed]", 1, true))

local build = t.file("edit-lock", [[
if test -f "$1.swap"; then
  mv "$1.swap" "$1"
else
  printf '\n[packages.other]\nsource = "other"\nrev = "%040d"\n' 1 >> "$1"
fi
]])
t.lua(([[
  ned.pkg.add { %q, name="one", build={ "sh", %q, %q } }
  ned.pkg.add { %q, name="two" }
]]):format(dir, build, lock, dir))
wait_for(function() return t.lua [[ return ned.pkg.info("two").state == "loaded" ]] end, "both installs")
t.ok(locked():find("[packages.other]", 1, true), "the entry added during the build survives")
local first = t.lua [[ return ned.pkg.info("two").rev ]]
t.eq(t.git.git(dir, "commit", "-q", "--allow-empty", "-m", "next").code, 0)
t.keys "M-x pkg.update RET"
wait_for(function() return t.buffer("ned-packages: update") ~= nil end, "review both updates")
local different = ("a"):rep(40)
local replacement = locked():gsub("(%[packages%.one%].-rev = \")%x+", "%1" .. different)
replacement = replacement:gsub("(%[packages%.two%].-rev = \")%x+", "%1" .. different)
t.file(lock .. ".swap", replacement)
t.keys "M-x pkg.update_apply RET"
wait_for(function() return t.buffer("ned-packages: update") == nil end, "conflicting updates")
t.eq(locked(), replacement, "neither obsolete entry was published")
t.eq(t.lua [[ return ned.pkg.info("two").rev ]], first, "skip the changed target before checkout")
t.ok(log():find("one: lockfile changed during checkout", 1, true), log())
t.ok(log():find("two: package changed since review", 1, true), log())

local before = #(t.buffer("Messages") or "")
t.lua(([[
  ned.pkg.add { %q, name="another", build={
    "sh", "-c", 'mv "$1" "$1.bak" && mkdir "$1"', "build", %q
  } }
]]):format(dir, lock))
wait_for(function()
  return (t.buffer("Messages") or ""):find("lockfile not saved", before + 1, true)
end, "an incomplete install")
t.eq(t.lua "return ned.pkg.info('another').state", "loaded")

t.eq(t.proc.run("rmdir", lock).code, 0)
t.eq(t.proc.run("mv", lock .. ".bak", lock).code, 0)
local missing = locked()
local built = t.lua "return ned.pkg.info('another').rev"
local function published()
  return locked():find('%[packages%.another%].-rev = "' .. built .. '"')
end
t.keys "M-x pkg.install RET"
wait_for(published, "retry of the first lock write")
t.eq(t.proc.run("test", "-f", lock .. ".bak").code, 1)

t.file(lock, missing)
t.lua(([[
  for _, name in ipairs { "hello", "one", "two" } do
    ned.pkg.add { %q, name=name, enabled=false }
  end
  ned.pkg.add { %q, name="another", build={ "sh", "-c", "exit 1" } }
]]):format(dir, dir))
wait_for(function() return t.lua [[ return ned.pkg.info("another").state == "loaded" ]] end, "the receipt")
t.keys "M-x pkg.sync RET"
wait_for(published, "sync of the missing lock entry")
