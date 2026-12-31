-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- Hold the first group of revisions while lower-priority results are available.
local t = ned.test
t.scheme "ned-adv360"
t.resize(180, 40)
local file = t.file("waiting/one.txt", "one\n")
local dir = file:match("^(.*)/one%.txt$")
local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, out.stderr)
end
git("init", "-q", "-b", "main")
git("add", ".")
git("commit", "-qm", "Fix main build")
git("commit", "--allow-empty", "-qm", "Reflog subject")
git("update-ref", "ORIG_HEAD", "HEAD~1")
local script = t.file("tools/held-git", [[
case " $* " in
  *" cat-file --batch-check="*) sleep 0.35 ;;
  *" for-each-ref "*" refs/heads refs/remotes refs/tags "*)
    if test -f .git/hold; then
      : > .git/entered
      while test -f .git/hold; do sleep 0.05; done
    fi ;;
esac
if test -f .git/fail; then
  case " $* " in
    *" cat-file "*|*" reflog "*|*" log "*|*" for-each-ref "*) exit 1 ;;
  esac
fi
]])
t.lua(("ned.opt.git.program = %q"):format(t.proc.script(script, "before_git")))
t.lua [[ ned.opt.prompt.inline_reveal = "always" ]]
t.git.open(dir)
t.open(file)
t.keys "M-x git.status_dwim RET"
t.ok(t.git.wait(20000))
t.lua [[ ned.view.current():set_selections({ 0 }) ]]
local function press(keys)
  t.keys(keys)
  t.settle()
end
local function marker(name)
  return dir .. "/.git/" .. name
end
local function current()
  return t.lua "local s = ned.picker.session() return s and s.current"
end
press "c"
t.record_screens()
press "- C"
t.ok((current() or ""):find(" Fix main build", 1, true), "ORIG_HEAD wins over the reflog\n" .. t.screen())
for _, screen in ipairs(t.screens()) do
  if screen:find("main Reflog subject", 1, true) then
    t.ok(screen:find(" Fix main build", 1, true), "no flash of lower-priority rows\n" .. screen)
  end
end
press "C-g"
t.ok((t.buffer("menu") or ""):find("Reuse commit message", 1, true), t.screen())
local function hold_refs()
  assert(io.open(marker("hold"), "w")):close()
  t.keys "- C"
  for _ = 1, 100 do
    t.advance(10)
    local entered = io.open(marker("entered"), "r")
    if entered then entered:close(); break end
    t.proc.run("sleep", "0.01")
  end
  assert(io.open(marker("entered"), "r")):close()
  assert(os.remove(marker("entered")))
end
hold_refs()
t.advance(500)
t.ok((t.buffer("Messages") or ""):find("Listing Git revisions", 1, true), t.screen())
press "C-g"
t.ok(t.git.wait(2000), "cancellation stops Git even while held")
assert(os.remove(marker("hold")))
t.settle()
t.eq(t.lua "return ned.picker.session()", nil, "no late results after cancelling")
hold_refs()
t.type "main"
t.advance(100)
t.ok((current() or ""):find(" Fix main build", 1, true), t.screen())
t.keys "TAB"
t.advance(500)
t.settle()
assert(os.remove(marker("hold")))
t.ok(t.git.wait(20000))
t.settle()
t.eq(t.lua "return ned.picker.session().input", "main", "TAB inserted the branch, not a hash")
press "C-g"

assert(io.open(marker("fail"), "w")):close()
press "- C"
t.type "HEAD^"
press "RET"
t.ok(t.git.wait(20000))
t.eq(t.lua [[return table.concat(ned.menu.args(), "|")]], "--reuse-message=HEAD^")
