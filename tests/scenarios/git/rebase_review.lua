-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

-- Interactive autosquash waits for the user's plan even with a pending fixup.
local t = ned.test
t.scheme "ned-adv360"
t.resize(160, 44)
local dir = t.git.fixture("reshelve-autosquash") .. "/squash"
local head = t.git.git(dir, "rev-parse", "HEAD").stdout
t.open(dir .. "/f.txt")
t.keys "M-x git.status_dwim RET"
t.ok(t.git.wait(20000))
t.lua [[ ned.view.current():set_selections({ 0 }) ]]
t.record_screens()
t.keys "r - i f"
t.ok(t.api.wait_screen("select commit at point", 20000), t.screen())
t.ok(t.git.wait(20000))
t.ok((t.buffer("git-log-select: squash") or ""):find("fixup! x", 1, true), t.screen())
for _, screen in ipairs(t.screens()) do
  if screen:find("select commit at point", 1, true) then
    t.ok(screen:find("fixup! x", 1, true), screen)
  end
end
t.keys "n ."
t.ok(t.api.wait_screen("git-rebase-todo", 20000), t.screen())
t.ok((t.buffer("git-rebase-todo") or ""):find("\nfixup ", 1, true), t.screen())
t.keys "C-c C-k"
t.ok(t.git.wait(20000))
t.eq(t.git.git(dir, "rev-parse", "HEAD").stdout, head)
