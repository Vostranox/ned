-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Start with persisted settings and no open menus. A removed switch in the store
-- must not reach Git even on the first automatic lookup.
local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, out.stderr)
  return (out.stdout:gsub("%s+$", ""))
end

local function expect_call(words, absent)
  wait_for(function() return matches(recorded(), "", words, absent or "") end, words)
end

t.lua "ned.opt.git.blame_line = true"
t.open(dir .. "/a.txt")
expect_call("blame --first-parent", "-w --obsolete")
t.lua "ned.opt.git.blame_line = false"

press "M-x git.log_current RET"
wait_for(function() return mode() == "git-log" end, "initial log")
press "M-x git.log_refresh_buffer RET"
expect_call("log --grep=helper", "--obsolete")

status()
local before = git("rev-parse", "HEAD")
t.file(log, "")
press "M-x git.merge_dissolve RET"
wait_for(prompt, "Dissolve uses the last saved fast-forward policy")
press "C-g"
press "M-x git.merge RET"
t.eq(t.lua("return table.concat(ned.menu.args())"), "--no-ff", "only the last saved policy applies")
press "C-q"
t.eq(git("symbolic-ref", "HEAD"), "refs/heads/main")
t.eq(git("rev-parse", "HEAD"), before)
t.ok(not matches(recorded(), "", "switch", "") and not matches(recorded(), "", "checkout", ""))

-- A real push to this local upstream would fast-forward it.
local origin = "../origin.git"
setup(dir, "-C", origin, "branch", "publish", "main^")
setup(dir, "config", "branch.main.merge", "refs/heads/publish")
local published = git("-C", origin, "rev-parse", "publish")
t.ok(published ~= before)
local ok, err = t.config [[
  ned.menu.define {
    name = "user.publish", title = "Publish",
    groups = {{title = "Push", {"p", "Upstream", command = "git.push_upstream"}}}
  }
]]
t.ok(ok, err)
t.lua 'ned.menu.open("user.publish")'
press "p"
expect_call("push --dry-run origin refs/heads/main:refs/heads/publish")
t.eq(git("-C", origin, "rev-parse", "publish"), published)

-- The file's line belongs to HEAD. An edit rebase can stop there with no prompt.
t.file(dir .. "/topic.txt", "topic\n")
setup(dir, "add", "topic.txt")
setup(dir, "commit", "-qm", "Release version 2.0")
setup(dir, "config", "rebase.autoStash", "false")
t.file(dir .. "/b.py", "unrelated\n")
t.open(dir .. "/topic.txt")
for _, file_menu in ipairs {true, false} do
  t.file(log, "")
  if file_menu then
    press "M-x git.file_dispatch RET"
    press "e"
    expect_call("rebase -i --autostash", "--keep-empty")
  else
    press "M-x git.edit_line_commit RET"
    expect_call("rebase -i --autostash --keep-empty")
  end
  wait_for(function() return t.git.git(dir, "rev-parse", "--verify", "REBASE_HEAD").code == 0 end,
    "Edit stopped on the line's commit")
  setup(dir, "rebase", "--abort")
  t.eq(git("diff", "--name-only"), "b.py", "autostash restored the unrelated edit")
end

-- The tag menu's switches and saved Show refs filters must both stay out of
-- the follow-up view, even when the tag command was started directly.
status()
local function check_release(tag)
  expect_call("tag --annotate -- " .. tag .. " " .. git("rev-parse", "HEAD"))
  t.eq(git("cat-file", "-t", tag), "tag")
  wait_for(function()
    return mode() == "git-refs" and (t.buffer("refs: demo") or ""):find(tag, 1, true)
  end, "refs show " .. tag)
  t.ok(not matches(recorded(), "", "for-each-ref --annotate", ""))
  t.ok(not matches(recorded(), "", "for-each-ref --no-merged", ""))
  t.ok(not matches(recorded(), "", "for-each-ref --no-merged=HEAD", ""))
end
t.file(log, "")
press "M-x git.tag RET"
press "r"
check_release("v2.0")
status()
setup(dir, "commit", "--allow-empty", "-qm", "Release version 3.0")
t.file(log, "")
press "M-x git.tag_release RET"
check_release("v3.0")

-- Use the generated menus, including their initial switches.
status()
local function selection()
  return t.lua "return table.concat(ned.menu.args(), ' ')"
end
t.lua [[ require("ned.git.menus")["git.clone"].detail = 7 ]]
press "M-x git.clone RET"
t.eq(selection(), "--no-local", "a saved clone stays independent of its source")
press "- s"
t.eq(selection(), "--shared")
press "C-x p"
t.eq(selection(), "--no-local", "history restores the same policy")
press "C p"
answer("../origin.git")
answer("../independent")
wait_for(function() return t.screen():find("pushDefault", 1, true) end, "the push remote prompt")
press "n"
wait_for(function() return t.lua("return ned.buffer.current().name") == "independent" end, "clone opened")
expect_call("clone --no-local", "--shared")
t.eq(git("-C", "../independent", "rev-parse", "HEAD"), git("-C", origin, "rev-parse", "HEAD"))
t.ok(not io.open(dir .. "/../independent/.git/objects/info/alternates", "rb"), "no shared object store")
press "q"
status()

t.file(action, "patch_apply\n")
t.file(log, "")
press "w - 3 - R a"
t.ok((t.buffer("menu") or ""):find("--reject", 1, true), t.screen())
press "C-h a"
wait_for(function() return (t.buffer("Help") or ""):find("apply --reject", 1, true) end, "Apply help")
press "q"
t.ok((t.buffer("menu") or ""):find("--reject", 1, true), t.screen())
press "a"
answer("a.txt")
expect_call("apply --reject", "--3way")
t.file(action, "")

press "M-x git.revert RET"
t.eq(selection(), "--edit")
press "- E"
t.eq(selection(), "--no-edit")
press "- e"
t.eq(selection(), "--edit")
t.lua "ned.menu.close()"
press "M-x git.cherry_pick RET"
t.eq(selection(), "--ff")
press "- x"
t.eq(selection(), "-x")
press "- e"
t.eq(selection(), "-x --edit")
press "- F"
t.eq(selection(), "--ff")
press "- e"
t.eq(selection(), "--edit")
press "- F - x"
t.eq(selection(), "-x")
press "A"
wait_for(prompt, "Cherry-pick picker")
answer("feature/x")
expect_call("cherry-pick -x", "--ff")
