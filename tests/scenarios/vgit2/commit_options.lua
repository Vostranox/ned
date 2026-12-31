-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local original = "#384 Base\n\n# keep this line\nBody  \n"
r.git("commit", "--amend", "-qm", original, "--cleanup=verbatim")
r.git("config", "commit.cleanup", "strip")
t.lua [[ ned.menus.edit("git.commit", {}, {detail = 7}) ]]
r.open()
t.keys "C-x g"
r.idle()
local function press(keys)
  t.keys(keys)
  r.idle()
end
local function option(key, text)
  press(key)
  t.type(text)
  press "M-RET"
end
local function args()
  return t.lua [[ return table.concat(ned.menu.args(), " ") ]]
end

press "l - g - r"
t.ok(args():find("--reverse", 1, true) and not args():find("--graph", 1, true))
press "C-g"
press "c - R"
option("- A", "Test User <test@example.org>")
t.ok(args():find("--author=", 1, true) and not args():find("--reset-author", 1, true))
option("- C", "HEAD")
option("- c", "HEAD")
t.ok(args():find("--reedit-message=", 1, true) and not args():find("--reuse-message=", 1, true))
press "C-g"

r.write("a.txt", "changed\n")
r.git("add", "a.txt")
r.hook("pre-rebase", "exit 1\n")
press "g"
press "c - h + s F"
r.shows "Base"
press "."
t.eq(r.git("rev-list", "--count", "HEAD"), "1")
t.eq(r.git("show", "HEAD:a.txt"), "changed")
local who = assert(r.git("var", "GIT_COMMITTER_IDENT"):match("(.-) %d+ [%+%-]%d+$"))
local raw = t.git.git(r.dir, "cat-file", "commit", "HEAD").stdout
t.eq(raw:match("\n\n(.*)$"), original .. "\nSigned-off-by: " .. who .. "\n")

r.git("switch", "--orphan", "fresh")
r.write("first.txt", "first\n")
r.git("add", "first.txt")
press "g"
press "c"
t.ok(not t.buffer("menu"):find("Amend", 1, true))
press "f"
r.answer("Target commit", "main")
r.idle()
t.eq(r.git("log", "-1", "--format=%s"), "fixup! #384 Base")
