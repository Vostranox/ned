-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The branch log loads in batches and keeps the selected commit when more rows arrive.
-- ext: git, pointer

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")
-- A tag with the same short name must not hide the branch's newest commit.
t.eq(t.git.git(dir, "tag", "main", "HEAD~1").code, 0)
local repo = t.git.open(dir)
t.open(dir .. "/a.txt")
t.git.wait(20000)

local function current()
  return t.lua "return ned.buffer.current().name"
end

local function point_line()
  return t.lua [[
    local b, v = ned.buffer.current(), ned.view.current()
    return b:line(b:line_col(v:selections()[1].head).line)
  ]]
end

t.keys "M-x"
t.type "git.log_current"
t.keys "RET"
-- Freeze the editor clock so no timer runs between Git's first batch and the first frame.
local log = ""
for _ = 1, 200 do
  t.git.wait_idle(repo, 100)
  t.settle()
  log = t.buffer("log: demo") or ""
  if log:find("Initial commit", 1, true) then
    break
  end
end
t.eq(current(), "log: demo", "the log shows in the selected window")
t.ok(log:find("^Commits in main\n\n%x%x%x%x%x%x%x Add helper +Research Bot"), "newest first:\n" .. log)
t.ok(log:find("\n%x+ Update readme [^\n]*\n%x+ Initial commit "),
  "down to the first commit:\n" .. log)
t.ok(not log:find(" * ", 1, true), "no graph before opening the menu")
t.ok(not log:find("Type + to show more history", 1, true), "below the limit")
t.ok(t.screen():find("Add helper", 1, true), "on screen")
t.ok(point_line():find(" Add helper ", 1, true), "point starts on the newest commit")
t.eq(t.lua [[ return ned.option.get("ui.truncate_lines") ]], true, "the log truncates its lines")
t.ok(not t.screen():find("\n%d%d\n", 1), "no date's tail wrapped onto a row of its own:\n" .. t.screen())

t.keys(("- "):rep(10))
for _ = 1, 150 do
  t.git.wait(100)
  t.settle()
  log = t.buffer("log: demo")
  if log:find("Type + to show more history", 1, true) and not log:find("Update readme", 1, true) then
    break
  end
end
t.ok(log:find("Type + to show more history", 1, true), "the short log: " .. log)
t.ok(not log:find("Update readme", 1, true), "only the newest commit is shown")
-- The footer follows the title, blank line and first commit.
t.eq(t.pointer { kind = "move", row = 3, col = 5 }, "hand", "the history hint is clickable")
t.click { row = 3, col = 5 }
t.git.wait(20000)
log = t.buffer("log: demo")
t.ok(log:find("Update readme", 1, true), "clicking the hint doubles the limit")
t.click { row = 3, col = 5, clicks = 2 }
t.ok(t.git.wait(20000))
t.eq(current(), "log: demo", "a double-click cannot visit the commit that replaced the hint")
t.ok(point_line():find("Add helper", 1, true), "clicking the hint keeps the selected commit")
t.ok(not log:find("Initial commit", 1, true), "the oldest commit is outside the short log")
local s = "\n" .. log
local at = s:find("\n%x%x%x%x%x%x%x Update readme")
t.lua(("ned.view.current():set_selections({%d})"):format(at - 1))
t.keys "+"
t.git.wait(20000)
t.ok(t.buffer("log: demo"):find("Initial commit", 1, true), "Show More appended the oldest commit")
local selected = t.lua "return ned.view.current():selections()[1].head"
local selected_line = t.buffer("log: demo"):sub(selected + 1):match("^[^\n]*")
t.ok(selected_line:find("Update readme", 1, true), "Show More keeps the selected commit: " .. selected_line)
t.keys "RET"
t.git.wait(20000)
local revision = t.buffer("revision: demo")
local oid = t.git.git(dir, "rev-parse", "HEAD~1").stdout:gsub("%s+$", "")
t.ok(revision and oid ~= "" and revision:find(oid, 1, true), "the full hash:\n" .. tostring(revision))
for _, part in ipairs {
  "Author:     Research Bot <research@example.invalid>\n", "CommitDate:", "Parent:     ",
  "\nUpdate readme [docs]\n", "modified   README.md\n@@ -1 +1,2 @@\n # Demo\n+more\n",
} do
  t.ok(revision:find(part, 1, true), "missing " .. part .. " in\n" .. revision)
end

t.keys "M-x"
t.type "git.log_current"
t.keys "RET"
t.git.wait(20000)
t.eq(current(), "log: demo")
t.keys "="
t.git.wait(20000)
t.ok(not t.buffer("log: demo"):find("Type + to show more history", 1, true), "256 is more than the demo holds")

t.keys "L -n -n 3 RET g"
t.git.wait(20000)
log = t.buffer("log: demo")
t.ok(log:find("Initial commit", 1, true) and not log:find("show more history", 1, true), "exactly one page")

t.keys "M-x"
t.type "git.reflog_head"
t.keys "RET"
t.git.wait(20000)
local reflog = t.buffer("reflog: demo")
t.ok(reflog:find("^Reflog for HEAD\n\n"), reflog)
t.ok(point_line():find("^%x%x%x%x%x%x%x 0 "), "point starts on the newest move")
t.ok(reflog:find("checkout", 1, true), reflog)
t.ok(reflog:find(" 1  commit           Add helper", 1, true), "moves with their actions:\n" .. reflog)

local want = t.git.git(dir, "rev-parse", "HEAD@{3}").stdout:gsub("%s+$", "")
local move = assert(reflog:find("Add feature file", 1, true))
t.lua(("ned.view.current():set_selections({%d})"):format(move - 1))
t.keys "M-w"
t.git.wait(20000)
t.eq(t.lua "return ned.kill.get()", want, "two moves in the same second have different commits")
t.keys "L"
t.settle()
local menu = t.buffer("menu")
t.ok(menu:find("Log refresh", 1, true), menu)
for _, arg in ipairs { "--graph", "--decorate", "--simplify-by-decoration", "Order commits by", "Margin" } do
  t.ok(not menu:find(arg, 1, true), menu)
end
t.keys "-F"
t.type "feature"
t.keys "RET g"
t.git.wait(20000)
local entry = t.buffer("reflog: demo"):find(want:sub(1, 7) .. " 3 ", 1, true)
t.ok(entry, "filtering keeps Git's selector")
local xy = t.lua(("return { ned.window.current():xy_of(%d) }"):format(entry - 1))
t.click { row = xy[2], col = xy[1] }
t.click { row = xy[2], col = xy[1], clicks = 2 }
t.ok(t.git.wait(20000))
t.eq(current(), "revision: demo", "double-clicking a reflog entry opens its revision")
t.ok(t.buffer("revision: demo"):find(want, 1, true), "the clicked commit is shown")
