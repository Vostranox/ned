-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/ssh-host.lua")
if not g then return end

-- Give the host a private Git command directory. Never open a real window.
local program = t.proc.script(t.file("host-tools/test-git", [[#!/bin/sh
case " $* " in
  *" gui "*) : > "$0.started"; exit 0 ;;
  *" --list-cmds="*)
    git=$(command -v git) || exit 1
    GIT_EXEC_PATH=${0%/*} PATH=${0%/*} exec "$git" "$@" ;;
esac
exec git "$@"
]]))
t.lua(("ned.opt.git.program = %q"):format(program))
t.open(g.host .. "/README")
g.visits("README")
g.command("git.run_git_gui")
g.wait(function() return (t.echo() or ""):find("Cannot find git-gui", 1, true) end, "the missing host tool")
t.eq(io.open(program .. ".started"), nil, "no detached launch")

t.proc.script(t.file("host-tools/git-gui", "#!/bin/sh\nexit 0\n"))
g.command("git.run_git_gui")
g.wait(function()
  local started = io.open(program .. ".started")
  if started then return started:close() end
end, "git gui started on the host")
