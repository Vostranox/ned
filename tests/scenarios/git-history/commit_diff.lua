-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: api, git

-- HEAD added helper. Only the first of the two edits in b.py is staged.
local t = ned.test
t.resize(132, 42)
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("changes")
local dir = g.dir
local head = g.git("rev-parse", "HEAD")

local function windows()
  return t.lua [[
    local names = {}
    for _, w in ipairs(ned.window.list()) do names[#names + 1] = w.buffer.name end
    return table.concat(names, "|")
  ]]
end

local function point()
  t.eq(t.lua("return ned.buffer.current().name"), "COMMIT_EDITMSG")
  return t.lua "return ned.view.current():selections()[1].head"
end

local function show(changed)
  local before = point()
  t.keys "C-c d"
  -- The commit process itself stays busy until the message is closed.
  local diff
  g.wait(function()
    diff = t.lua [[
      for _, w in ipairs(ned.window.list()) do
        if w.buffer.mode == "git-diff" then return w.buffer:text() end
      end
    ]]
    return diff and diff:find(changed, 1, true)
  end, "Missing " .. changed)
  t.eq(point(), before, "showing the diff keeps point in the message")
  return diff
end

local function cancel(before)
  t.keys "C-c C-k"
  t.ok(t.git.wait(20000))
  t.eq(windows(), before, "cancel restores the original windows")
  t.eq(t.lua("return ned.buffer.current().name"), "changes")
  t.eq(g.git("rev-parse", "HEAD"), head)
end

for _, scheme in ipairs { "emacs", "ned-adv360" } do
  -- Exercise the sleeping editor first, then ned-edit.
  if scheme == "ned-adv360" then t.ok(t.api.start().edit) end
  t.scheme(scheme)
  t.open(dir .. "/a.txt")
  t.keys "M-x git.status_dwim RET"
  t.ok(t.git.wait(20000))
  local before = windows()
  t.keys "c c"
  t.eq(t.api.wait_session(20000), "COMMIT_EDITMSG")
  t.eq(windows(), "COMMIT_EDITMSG", "no automatic split")
  t.ok(not t.buffer("COMMIT_EDITMSG"):find("diff --git", 1, true))
  local diff = show("+    return 10")
  t.ok(diff:find("Staged changes", 1, true), diff)
  t.ok(not diff:find("return 20", 1, true) and not diff:find("helper", 1, true), diff)
  if scheme == "ned-adv360" then t.keys "t" end
  t.type "Draft"
  local after = point()
  t.keys "C-c d"
  t.eq(windows(), "COMMIT_EDITMSG", "the second press closes the split")
  t.eq(point(), after)
  t.ok(t.buffer("COMMIT_EDITMSG"):find("^Draft"))
  cancel(before)

  t.lua [[ ned.window.current():split("right"):set_buffer(ned.buffer.get("a.txt")) ]]
  before = windows()
  t.keys "c a"
  t.eq(t.api.wait_session(20000), "COMMIT_EDITMSG")
  local editing = windows()
  t.ok(editing:find("a.txt", 1, true), editing)
  -- The second press can arrive while Git is still reading the parent.
  t.keys "C-c d C-c d"
  t.eq(windows(), editing)
  diff = show("+fn helper() {}")
  t.ok(diff:find("+    return 10", 1, true) and not diff:find("return 20", 1, true), diff)
  t.keys "C-c d"
  t.eq(windows(), editing, "the second press gives the other window back")
  show("+fn helper() {}")
  cancel(before)

  t.keys "c w"
  t.eq(t.api.wait_session(20000), "COMMIT_EDITMSG")
  diff = show("+fn helper() {}")
  t.ok(not diff:find("b.py", 1, true), "reword ignores staged edits")
  cancel(before)

  for _, key in ipairs { "c", "a" } do
    t.keys("c - a " .. key)
    t.eq(t.api.wait_session(20000), "COMMIT_EDITMSG")
    t.file(dir .. "/b.py", "saved after opening\n")
    diff = show(key == "a" and "+fn helper() {}" or "+    return 20")
    t.ok(diff:find("+    return 20", 1, true) and diff:find("+line 3 changed", 1, true), diff)
    t.ok(not diff:find("new.txt", 1, true) and not diff:find("saved after opening", 1, true), diff)
    cancel(before)
    t.file(dir .. "/b.py", "def f():\n    return 10\n\n\ndef g():\n    return 20\n")
  end
  t.lua "ned.window.delete_others()"
end

-- Lock a range in another tab before the preview becomes the only unlocked diff.
t.lua [[ ned.tab.new { buffer = ned.buffer.current() } ]]
g.command("git.diff_range")
g.wait(function() return t.screen():find("Diff for range", 1, true) end, "the range prompt")
t.type "main~1..main"
t.keys "RET"
g.point("diff: changes", "+fn helper() {}")
g.command("git.toggle_buffer_lock")
t.lua [[ _G.range_buffer = ned.buffer.current(); ned.tab.select(1) ]]

-- Saved filters must not hide a whitespace-only change from the pending commit.
t.keys "d - w C-x C-s C-q d"
t.ok(t.lua [[ return table.concat(ned.menu.args()):find("--ignore-all-space", 1, true) ~= nil ]])
t.keys "C-q"
t.file(dir .. "/README.md", "#   Demo\n")
g.git("add", "README.md")
local before = windows()
t.keys "c c"
t.eq(t.api.wait_session(20000), "COMMIT_EDITMSG")
t.lua [[ ned.buffer.current():insert(0, "Change f") ]]
g.git("add", "a.txt")
local diff = show("+    return 10")
t.ok(diff:find("+#   Demo", 1, true) and not diff:find("a.txt", 1, true), diff)
t.lua "ned.tab.select(2)"
g.command("git.toggle_buffer_lock")
t.ok(t.lua "return ned.buffer.current() == range_buffer", "unlock keeps the range")
t.lua "ned.tab.select(1)"
t.keys "C-c C-c"
t.ok(t.git.wait(20000))
t.eq(windows(), before)
t.eq(g.git("log", "-1", "--format=%s"), "Change f")
t.eq(g.git("diff", "--name-only", "HEAD^", "HEAD"), "README.md\nb.py")
t.eq(g.git("diff", "--cached", "--name-only"), "a.txt")
t.lua "ned.tab.select(2)"
t.ok(t.lua "return ned.buffer.current() == range_buffer", "the range survives finishing")
t.lua "ned.tab.close(2)"

-- The second client owns the tab even when the first disconnects with a draft.
local first, second = t.api.client(), t.api.client()
t.api.send(first, "editor.wait", { path = dir .. "/.git/COMMIT_EDITMSG" })
t.eq(t.api.wait_session(20000), "COMMIT_EDITMSG")
t.lua [[ ned.buffer.current():insert(0, "Unsaved draft\n") ]]
local fallback = show("+line 3 changed")
t.ok(fallback:find("pending commit unavailable", 1, true), fallback)
local next_edit = t.api.send(second, "editor.wait", { path = t.file("next.txt", "Next edit\n") })
g.wait(function() return #t.api.sessions() == 2 end, "both clients are waiting")
t.eq(t.lua("return ned.buffer.current().name"), "next.txt")
t.api.close(first)
g.wait(function() return #t.api.sessions() == 1 end, "the first client disconnected")
t.eq(windows(), "next.txt", "only the preview window closes")
t.ok(t.buffer("COMMIT_EDITMSG"):find("Unsaved draft", 1, true))
t.keys "C-c C-k"
t.api.wait(next_edit, 20000)
t.eq(windows(), before)
