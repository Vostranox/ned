-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Recovering a commit message preserves the text on both sides of an embedded comment.
-- ext: git

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("staging")

local function commit()
  g.command("git.commit_create")
  g.wait(function() return t.lua "return ned.buffer.current().name" == "COMMIT_EDITMSG" end, "the message opens")
end
local function text()
  return t.buffer("COMMIT_EDITMSG")
end

-- Give the macro a conditional slot without replacing the scheme's compile shortcut.
t.file(t.lua("return ned.dirs.config") .. "/init.lua", [[
  ned.keymap.set("global", "<f7>", "git.commit_next_message")
  ned.keymap.set("global-override", "<f7>", {
    cmd = ned.cmd.compile.project,
    when = function(ctx) return ctx.mode ~= "git-commit-message" end,
  })
]])
g.command("settings.reload")
t.settle()
t.eq(t.lua [[ return ned.keymap.lookup("<f7>").cmd ]], "compile.project")
t.keys "<f3> <right> <f4> C-x C-k b step RET <f7> y"
t.eq(t.lua [[ return ned.keymap.lookup("<f7>").cmd ]], "macro.step")
g.command("macro.save")
t.settle()
g.command("settings.reload")
t.settle()
t.eq(t.lua [[ return ned.keymap.lookup("<f7>").cmd ]], "macro.step")

commit()
local empty = text()
for _, state in ipairs { "normal", "insert" } do
  t.lua(("ned.modal.enter(%q)"):format(state))
  t.eq(t.lua [[ return ned.keymap.lookup("<f7>").cmd ]], "git.commit_next_message", state)
  t.eq(t.lua [[ return ned.keymap.lookup("M-n").cmd ]], "compile.project", state)
  t.eq(t.lua [[ return ned.keymap.lookup("M-N").cmd ]], "compile.project", state)
end
g.command("git.commit_next_message")
t.eq(text(), empty, "there is no newer message")
t.lua [[ ned.buffer.current():insert(0, "Subject\n\n# a note\nBody below the note\n\nLast paragraph\n") ]]
t.keys "C-c C-k"
t.ok(t.git.wait(20000))

commit()
local own = "Another subject\n\n# another note\nAnother body  \n"
t.lua(("ned.buffer.current():insert(0, %q)"):format(own))
local whole = text()
local footer = whole:sub(#own + 1)
t.ok(footer:find("# Please enter the commit message", 1, true), whole)
t.keys "M-p"
t.eq(text(), "Subject\n\nBody below the note\n\nLast paragraph\n" .. footer, "the older message in place of the whole text")
g.command("git.commit_next_message")
t.eq(text(), whole, "the buffer's own text back")
t.keys "M-p"
t.keys "C-c C-c"
g.wait(function() return g.git("log", "-1", "--format=%s") == "Subject" end, "the commit is made")
t.eq(g.git("log", "-1", "--format=%B"), "Subject\n\nBody below the note\n\nLast paragraph")

-- A soft reset saves the raw subject, including the new template's comment marker.
t.ok(t.git.wait(20000))
g.git("commit", "--amend", "-qm", "#384 investigate", "--cleanup=verbatim")
g.command("git.reset_soft")
g.wait(function() return t.screen():find("Soft reset main to", 1, true) end, "the reset target")
t.type "HEAD~"
t.keys "RET"
t.ok(t.git.wait(20000))
commit()
local fresh = text()
for _ = 1, 2 do
  t.keys "M-p"
  t.eq(text(), "#384 investigate\n" .. fresh)
  g.command("git.commit_next_message")
  t.eq(text(), fresh, "no recalled comment left behind")
end
t.lua [[ ned.buffer.current():insert(0, ";subject\n") ]]
t.keys "C-c C-k"
t.ok(t.git.wait(20000))
g.git("config", "core.commentChar", ";")
commit()
fresh = text()
t.keys "M-p"
t.eq(text(), ";subject\n" .. fresh)
t.lua [[ ned.buffer.current():insert(1, "edited ") ]]
g.command("git.commit_next_message")
t.eq(text(), fresh, "the boundary follows edits across comment prefixes")
t.keys "C-c C-k"
t.ok(t.git.wait(20000))

g.git("config", "commit.status", "false")
commit()
t.lua [[ ned.buffer.current():insert(0, "#127 preserve") ]]
g.command("file.save")
g.wait(function() return not t.lua("return ned.buffer.current().modified") end, "the draft is saved")
t.lua [[ ned.buffer.current():insert(#"#127 preserve", "d") ]]
t.keys "C-c C-k"
t.ok(t.git.wait(20000))
commit()
t.keys "M-p"
t.eq(text(), "#127 preserved\n")
t.lua [[ ned.buffer.current():insert(#"#127 preserved\n", "; instructions\n") ]]
t.keys "C-c C-s"
g.wait(function() return text():find("Signed-off-by:", 1, true) end, "the sign-off")
t.ok(text():find("#127 preserved\n\nSigned-off-by:", 1, true), text())
t.ok(text():find("\n; instructions\n", 1, true), text())
t.keys "C-c C-k"
t.ok(t.git.wait(20000))
