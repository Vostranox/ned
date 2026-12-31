-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
local press = h.press
t.lua [[ ned.opt.prompt.layout = "list" ]]
h.git("commit", "--allow-empty", "--author=Müller, Eva [QA] <eva@work.test>", "-qm", "Chosen")
h.git("commit", "--allow-empty", "--author=Müller Hans <hans@work.test>", "-qm", "Unrelated")
h.status()
press "l -A"
h.answer("Eva")
press "l"
local log = t.buffer("log: demo")
t.ok(log:find("Chosen", 1, true) and not log:find("Unrelated", 1, true), log)
press "L -A"
h.answer(",Hans")
press "g"
log = t.buffer("log: demo")
t.ok(log:find("Chosen", 1, true) and log:find("Unrelated", 1, true), log)
press "l -A"
t.type "^Müller.*Hans"
press "M-RET l"
log = t.buffer("log: demo")
t.ok(log:find("Unrelated", 1, true) and not log:find("Chosen", 1, true), log)

press "l -r -g =m =M"
local args = t.lua [[ return table.concat(ned.menu.args(), " ") ]]
t.ok(args:find("--graph", 1, true) and not args:find("--reverse", 1, true), args)
t.ok(args:find("--merges", 1, true) and not args:find("--no-merges", 1, true), args)
press "C-g"
press "l l"
press "L -n -n 1 RET d C-q"
log = t.buffer("log: demo")
t.ok(log:find("Unrelated", 1, true) and not log:find("Chosen", 1, true), log)

press "l -n -n 1 RET s r"
h.answer("HEAD")
local expected = h.git("shortlog", "--numbered", "--summary", "--max-count=1", "HEAD", "--")
t.eq(t.buffer("*git-shortlog*"):gsub("\n$", ""), expected)
press "M-x window.quit RET"
h.status()
press "l l"
log = t.buffer("log: demo")
local at = assert(log:find("Update readme", 1, true))
t.lua(("ned.view.current():set_selections({%d})"):format(utf8.len(log:sub(1, at - 1))))
press "l -n -n 1 RET O"
press "RET"
local entries = t.buffer("reflog: demo")
t.ok(entries:find(h.git("rev-parse", "--short", "HEAD"), 1, true), entries)
t.ok(not entries:find("Chosen", 1, true), entries)

-- A high-detail search stays editable when Refresh is at its usual detail.
h.status()
t.lua [[ ned.menus.edit("git.log_menu", {}, { detail = 7 }) ]]
press "l -i -F"
h.answer "update README"
press "=s"
h.answer "1990-01-01"
press "=u"
h.answer "2090-01-01"
press "- -"
h.answer "README.md"
press "-p -s l"
log = t.buffer("log: demo")
t.ok(log:find("Update readme", 1, true) and not log:find("Initial commit", 1, true), log)
t.ok(log:find("1 file changed", 1, true) and log:find("@@ ", 1, true), log)
press "L"
local selected = t.lua [[ return table.concat(ned.menu.args(), " ") ]]
for _, flag in ipairs { "--follow", "--regexp-ignore-case", "--since=1990-01-01", "--until=2090-01-01",
                        "--patch", "--stat", "-- README.md" } do
  t.ok(selected:find(flag, 1, true), flag .. " missing from " .. selected)
end
press "-p -F g"
log = t.buffer("log: demo")
t.ok(log:find("Initial commit", 1, true) and not log:find("Unrelated", 1, true), log)
t.ok(log:find("1 file changed", 1, true) and not log:find("@@ ", 1, true), log)
press "l -L"
h.answer "1,1:README.md"
press "l"
log = t.buffer("log: demo")
t.ok(log:find("@@ ", 1, true) and not log:find("Unrelated", 1, true), log)

local file = h.dir .. "/README.md"
t.open(file)
press "SPC m f l"
press "L -g -n -n 1 RET w"
t.open(file)
press "SPC m f l"
local history = t.lua "return ned.buffer.current():text()"
t.ok(history:find(" * Update readme", 1, true) and not history:find("Initial commit", 1, true), history)
