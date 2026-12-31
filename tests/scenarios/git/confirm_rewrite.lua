-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Rewriting history or discarding work requires confirmation before Git changes the repository.
-- ext: git

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")
local function git(...)
  local r = t.git.git(dir, ...)
  t.eq(r.code, 0, table.concat({ ... }, " ") .. ": " .. tostring(r.stderr))
  return (r.stdout:gsub("%s+$", ""))
end
local first, second, head = git("rev-parse", "HEAD~2"), git("rev-parse", "HEAD~1"), git("rev-parse", "HEAD")
local function short(rev)
  return git("rev-parse", "--short", rev)
end

local function state()
  return table.concat({
    git("rev-parse", "HEAD"),
    git("status", "--porcelain"),
    git("diff", "--cached"),
    git("diff"),
    git("stash", "list"),
  }, "\n")
end

local function shows(text)
  for _ = 1, 100 do
    t.git.wait(100)
    t.settle()
    local shown = t.screen() .. (t.buffer("menu") or "") .. (t.buffer("Minibuf-1") or "")
    if shown:find(text, 1, true) then
      return true
    end
  end
  return false
end

local function on_commit(rev)
  local hash = short(rev)
  t.ok(shows(hash), "the log lists " .. hash .. ":\n" .. t.screen())
  t.lua(([[
    local b = ned.buffer.current()
    local at = b:text(0, b:len()):find(%q, 1, true) - 1
    ned.view.current():set_selections({ at })
  ]]):format(hash))
end

local function refused(rev, keys, prompts, question)
  local before = state()
  on_commit(rev)
  for _, key in ipairs(keys) do
    t.keys(key)
  end
  for _, prompt in ipairs(prompts) do
    t.ok(shows(prompt), keys[1] .. " " .. keys[2] .. " reads the commit:\n" .. t.screen())
    t.keys "RET"
  end
  t.ok(shows(question .. " (y or n)"), keys[1] .. " " .. keys[2] .. " asks " .. question .. ":\n" .. t.screen())
  t.keys "n"
  t.git.wait(20000)
  t.settle()
  t.eq(state(), before, keys[1] .. " " .. keys[2] .. ": `n` changes nothing")
end

t.open(dir .. "/b.py")
local before = state()
t.keys "M-x"
t.type "git.file_dispatch"
t.keys "RET"
t.settle()
t.keys ", c"
t.ok(shows("Checkout file (default b.py)"), t.screen())
t.keys "RET"
t.ok(shows("Checkout b.py from revision"), "`, c` reads the revision:\n" .. t.screen())
t.keys "RET"
local checkout =
  ("Check out b.py from %s \"Add helper\", discarding uncommitted changes in it?"):format(short(head))
t.ok(shows(checkout .. " (y or n)"), "`, c` asks " .. checkout .. ":\n" .. t.screen())
t.keys "n"
t.git.wait(20000)
t.settle()
t.eq(state(), before, "`, c`: `n` changes nothing")

t.keys "M-x git.status_dwim RET"
t.git.wait(20000)
t.keys "l"
t.keys "l"
t.git.wait(20000)

refused(first, { "r", "m" }, { "Edit commit" },
  ("Rebase to edit %s \"Initial commit\", rewriting 2 commits after it?"):format(short(first)))
refused(second, { "c", "F" }, { "Target commit" },
  ("Fix up %s \"Update readme [docs]\", rewriting 1 commit after it?"):format(short(second)))
refused(second, { "X", "k" }, { "Reset main to" },
  ("Reset main to %s \"Update readme [docs]\", dropping 1 commit?"):format(short(second)))
refused(head, { "X", "h" }, { "Hard reset main to" },
  ("Reset main hard to %s \"Add helper\", discarding uncommitted changes in 2 files?"):format(short(head)))

on_commit(second)
t.keys "r s"
t.ok(shows("Rebase subset onto"), t.screen())
t.type "main"
t.keys "RET"
t.ok(shows("starting at"), t.screen())
t.type "no-such-start-commit"
t.keys "RET"
t.git.wait(20000)
t.expect_echo "no-such-start-commit names no commit"
t.eq(state(), before, "invalid start leaves the repository unchanged")

t.lua [[ ned.opt.git.confirm_rewrite = false ]]
on_commit(second)
t.keys "X"
t.keys "k"
t.ok(shows("Reset main to"), "`X k` reads the commit:\n" .. t.screen())
t.keys "RET"
local moved = false
for _ = 1, 100 do
  t.git.wait(200)
  t.settle()
  if git("rev-parse", "HEAD") == second then
    moved = true
    break
  end
end
t.ok(moved, "with the option off `X k` resets at once:\n" .. t.screen())
t.ok(not t.screen():find("(y or n)", 1, true), "and asks nothing:\n" .. t.screen())
refused(second, { "X", "h" }, { "Hard reset main to" }, "Uncommitted changes will be lost.  Proceed?")
