-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- An ordinary rebase and cherry-pick day.
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
t.scheme "emacs"
r.git("switch", "-q", "-c", "topic")
local first = r.commit("First", { first = "first\n" })
local middle = r.commit("Middle", { ["a.txt"] = "topic\n" })
local last = r.commit("Last", { last = "last\n" })
local later = r.commit("Later", { ["a.txt"] = "later\n" })
r.git("switch", "-q", "main")
local main = r.commit("Main", { ["a.txt"] = "main\n" })
r.open()
r.run "git.status_dwim"
r.idle()

local function refresh()
  t.keys "g"
  r.idle()
end

local function run(keys)
  refresh()
  t.keys(keys)
  r.idle()
end

local function stage(file, text)
  r.write(file, text .. "\n")
  run "M-2"
  local row = (file == "a.txt" and "unmerged   " or "modified   ") .. file
  local at = assert(t.buffer("repo"):find(row, 1, true))
  t.lua(("ned.view.current():set_selections({%d})"):format(at - 1))
  t.keys "s"
  r.idle()
  t.eq(r.git("show", ":" .. file), text)
end

local function check_resolution()
  t.eq(r.git("show", "HEAD^:a.txt"), "resolved")
  t.eq(r.git("show", "HEAD^:b.txt"), "build fix")
  t.eq(r.git("show", "HEAD^^:b.txt"), "b")
  t.eq(r.git("status", "--porcelain"), "")
end

r.git("switch", "-q", "-c", "work", last)
t.eq(t.git.git(r.dir, "rebase", "main").code, 1)
stage("a.txt", "resolved")
stage("b.txt", "build fix")
run "r r"
t.eq(r.git("symbolic-ref", "--short", "HEAD"), "work")
t.eq(r.git("log", "-1", "--format=%s"), "Last")
check_resolution()

for _, action in ipairs { "continue", "extend", "commit" } do
  r.git("switch", "-q", "-C", "work", last)
  local editor = ([[sequence.editor=edit() { printf 'edit %s\npick %s\n' > "$1"; }; edit]]):format(middle, last)
  r.git("-c", editor, "rebase", "-i", first)
  t.eq(r.git("rev-parse", "REBASE_HEAD"), middle)
  stage("b.txt", "edited")
  if action == "extend" then
    run "c e"
    t.eq(r.git("show", "HEAD:b.txt"), "edited")
  elseif action == "commit" then
    refresh()
    t.keys "c c"
    r.eventually(function() return t.lua("return ned.buffer.current().name") == "COMMIT_EDITMSG" end, "message")
    t.type "Build"
    t.keys "C-c C-c"
    r.idle()
    t.eq(r.git("rev-parse", "HEAD^"), middle)
  end
  run "r r"
  t.eq(r.git("symbolic-ref", "--short", "HEAD"), "work")
  t.eq(r.git("show", "HEAD^:b.txt"), "edited")
  t.eq(r.git("log", "-2", "--format=%s"), action == "commit" and "Last\nBuild" or "Last\nMiddle")
  t.eq(r.git("status", "--porcelain"), "")
end

for _, command in ipairs { "cherry-pick", "revert" } do
  local pick = command == "cherry-pick"
  local head, menu = pick and main or later, pick and "A " or "V "
  local commits = pick and { first, middle, last } or { last, middle, first }
  for _, action in ipairs { "fix", "continue", "skip", "abort" } do
    r.git("switch", "-q", "-C", "work", head)
    if action ~= "fix" then r.write("b.txt", "in progress\n") end
    t.eq(t.git.git(r.dir, command, "--no-edit", table.unpack(commits)).code, 1)
    t.eq(r.git("diff", "--name-only", "--diff-filter=U"), "a.txt")
    if action == "skip" then
      run(menu .. "s")
      t.eq(r.git("show", "HEAD:a.txt"), pick and "main" or "later")
    elseif action == "abort" then
      run(menu .. "a")
      t.ok(not (t.buffer("Minibuf-1") or ""):find("Abort this", 1, true))
      t.eq(r.git("rev-parse", "HEAD"), head)
    else
      stage("a.txt", "resolved")
      if action == "fix" then stage("b.txt", "build fix") end
      run(menu .. (pick and "A" or "V"))
      t.eq(r.git("show", "HEAD^:a.txt"), "resolved")
      if action == "fix" then check_resolution() end
    end
    t.eq(r.read(".git/sequencer/todo"), nil, command .. " " .. action)
    if action ~= "abort" then
      t.eq(r.git("log", "-1", "--format=%s"), pick and "Last" or 'Revert "First"')
    end
    if action ~= "fix" then
      t.eq(r.read("b.txt"), "in progress\n")
      t.eq(r.git("show", ":b.txt"), "b")
      t.eq(r.git("status", "--porcelain"), " M b.txt")
      r.git("restore", "b.txt")
    end
  end
end
