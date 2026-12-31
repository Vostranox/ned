-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The commit editor folds the verbose diff and keeps cancelled messages for reuse.
-- ext: api, git

local t = ned.test
t.scheme "ned-adv360"
-- Leave room for the scissors line and the first line below it when the diff unfolds.
t.resize(80, 25)
local server = t.api.start()
t.ok(server.edit, "the ned-edit helper exists (cargo build -p ned)")
local dir = t.git.fixture("staging")
t.open(dir .. "/a.txt")
t.keys "M-x git.status_dwim RET"
t.git.wait(20000)
t.eq(t.lua "return ned.buffer.current().name", "staging", "the status shows")

t.keys "c"
t.ok(t.screen():find("Commit", 1, true), "the commit menu shows")
t.eq(t.lua "return #ned.menu.args()", 0, "Git decides whether to show a diff")
t.keys "- v"
t.keys "c"
t.eq(t.api.wait_session(20000), "COMMIT_EDITMSG", "the message opens in the selected window")
t.settle()
t.eq(t.lua "return ned.mode.current()", "git-commit-message", "in the commit-message mode")
t.eq(t.lua "return ned.modal.current()", "normal", "in normal state")
local text = t.buffer("COMMIT_EDITMSG")
t.ok(text:find("# ------------------------ >8 ------------------------", 1, true), "commit --verbose")
t.ok(text:find("diff --git a/b.py b/b.py", 1, true), "the message includes the staged diff")
local below = "Do·not·modify·or·remove·the·line·above"
t.ok(t.screen():find(">8", 1, true), "the scissors line shows")
t.ok(not t.screen():find(below, 1, true), "the verbose diff starts folded")
local head = "return ned.view.current():selections()[1].head"
local point = t.lua(head)
t.keys "C-c d"
t.ok(t.screen():find(below, 1, true), "C-c d shows the diff:\n" .. t.screen())
t.eq(t.lua(head), point, "C-c d leaves point where it was")
t.keys "C-c d"
t.ok(not t.screen():find(below, 1, true), "a second C-c d folds it again")
t.eq(t.lua(head), point, "and point stays")
t.lua [[
  ned.buffer.current():insert(0, "Fix the frobnicator\n\nKeep the Japanese translation of ファイルを開く when loading settings #123")
  ned.view.current():set_selections({22})
]]
t.keys "M-x edit.fill_paragraph RET"
t.settle()
t.ok(t.buffer("COMMIT_EDITMSG"):find("\nsettings #123", 1, true), "wrap before the word preceding the issue")
t.keys "C-c C-c"
local done = false
for _ = 1, 200 do
  t.git.wait(200)
  if t.git.git(dir, "log", "-1", "--format=%s").stdout == "Fix the frobnicator\n" then
    done = true
    break
  end
end
t.ok(done, "git committed the message")
t.ok(t.git.git(dir, "log", "-1", "--format=%b").stdout:find("settings #123", 1, true), "Git kept the issue")
t.eq(t.git.git(dir, "diff", "--cached", "--name-only").stdout, "", "nothing is staged any more")
t.eq(#t.api.sessions(), 0, "the session ended")

t.git.git(dir, "add", "a.txt")
t.keys "M-x git.status_dwim RET"
t.git.wait(20000)
t.keys "c c"
t.eq(t.api.wait_session(20000), "COMMIT_EDITMSG", "a second message opens")
t.keys "M-p"
t.settle()
t.ok(t.buffer("COMMIT_EDITMSG"):find("settings #123", 1, true), "the recalled draft kept the issue")
t.keys "M-x git.commit_next_message RET"
t.settle()
t.lua [[ ned.buffer.current():insert(0, "Keep this message") ]]
t.keys "C-c C-k"
t.git.wait(20000)
t.eq(t.git.git(dir, "log", "-1", "--format=%s").stdout, "Fix the frobnicator\n", "the cancelled commit made none")
t.keys "M-x git.status_dwim RET"
t.git.wait(20000)
t.keys "c c"
t.eq(t.api.wait_session(20000), "COMMIT_EDITMSG", "a third message opens")
t.keys "M-p"
t.settle()
t.ok(t.buffer("COMMIT_EDITMSG"):find("^Keep this message"), "M-p brings the cancelled message back")
t.keys "C-c C-k"
t.git.wait(20000)
