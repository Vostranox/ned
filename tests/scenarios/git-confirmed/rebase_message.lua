-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
t.lua [[ ned.opt.language.cc_program = "no-grammar-compiler" ]]
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local tip = r.commit("Subject", { message = "change\n" })
r.open()
r.run "git.rebase_reword_commit"
r.eventually(function() return t.lua("return ned.buffer.current().name"):find("^git%-log%-select") end, "log")
r.shows "Subject"
t.keys "."
r.eventually(function() return t.lua("return ned.buffer.current().name") == "COMMIT_EDITMSG" end, "message")
t.lua [[ ned.buffer.current():insert(0, "New ") ]]
t.keys "C-c C-c"
r.idle()
t.eq(r.git("branch", "--show-current"), "main")
t.eq(r.git("log", "-1", "--format=%s"), "New Subject")
t.eq(r.git("rev-parse", "HEAD^{tree}"), r.git("rev-parse", tip .. "^{tree}"))

-- Git opens the same file twice, first for reword and then for squash.
t.lua [[ ned.opt.git.confirm_rewrite = false ]]
local first = r.git("rev-parse", "--short", "HEAD")
r.commit("Second", { other = "one\n" })
local last = r.commit("squash! Second", { other = "two\n" })
r.run "git.status_dwim"
r.idle()
local function autosquash(review)
  t.keys(review and "M-< r - i - a w" or "M-< r - a w")
  r.eventually(function() return t.lua("return ned.buffer.current().name"):find("^git%-log%-select") end, "log")
  r.shows(first)
  t.lua(([[
    local b = ned.buffer.current()
    local at = b:text(0, b:len()):find(%q, 1, true) - 1
    ned.view.current():set_selections({ at })
  ]]):format(first))
  t.keys "."
  if review then
    r.eventually(function() return t.lua("return ned.buffer.current().name") == "git-rebase-todo" end, "plan")
    t.keys "C-c C-c"
  end
  local function message(text)
    r.eventually(function()
      return t.lua("return ned.buffer.current().name") == "COMMIT_EDITMSG"
        and (t.buffer("COMMIT_EDITMSG") or ""):find(text, 1, true)
    end, text)
  end
  message("New Subject")
  t.lua [[ ned.buffer.current():insert(0, "Edited ") ]]
  t.keys "C-c C-c"
  message("\nSecond\n")
end
autosquash(false)
t.keys "C-c C-k"
r.idle()
t.eq(r.git("rev-parse", "main"), last)
t.ok(r.read(".git/rebase-merge/head-name"))
r.git("rebase", "--abort")
t.keys "g"
r.idle()
autosquash(true)
t.keys "C-c C-c"
r.idle()
t.eq(r.git("branch", "--show-current"), "main")
t.eq(r.git("log", "-2", "--format=%s"), "Second\nEdited New Subject")
t.eq(r.git("rev-parse", "HEAD^{tree}"), r.git("rev-parse", last .. "^{tree}"))
