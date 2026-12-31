-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 100x30
-- ext: git, proc
-- A staging failure adds the error header and restores the untracked row.

local t = ned.test
local program = t.proc.script(t.file("scene-git", [[
case " $* " in
  *" add "*) echo 'fatal: staging is disabled' >&2; exit 1 ;;
esac
]]), "before_git")
t.lua(("ned.opt.git.program = %q"):format(program))
dofile(t.root() .. "/tests/scenes/git-pending/untracked.lua")
t.keys "s"
t.ok(t.git.wait(20000))
t.lua("ned.view.current():scroll(-2)")
t.settle()
local err = "staging is disabled"
local screen = t.screen()
t.ok(screen:find("GitError! " .. err, 1, true), screen)
t.ok(screen:find("⊕ src/new.rs", 1, true), screen)
t.eq(t.echo(), "Git error: " .. err .. "  [Type $ for details]")
