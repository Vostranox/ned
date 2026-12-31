-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Creating a branch ends a merge. Unstaging keeps it and also works before the first commit.
-- ext: git

local t = ned.test
local setup = t.git.fixture_step
t.scheme "ned-adv360"
local dir = t.git.fixture("demo", "clean")
setup(dir, "checkout", "-q", "feature/x")
setup(dir, "mv", "b.py", "renamed.py")
setup(dir, "commit", "-qm", "Rename b")
setup(dir, "checkout", "-q", "main")
t.git.open(dir)

local function git_in(where, ...)
  local out = t.git.git(where, ...)
  t.eq(out.code, 0, table.concat({ ... }, " ") .. ": " .. out.stderr)
  return out.stdout:gsub("\n$", "")
end

local function git(...)
  return git_in(dir, ...)
end

local function merging()
  return t.git.git(dir, "rev-parse", "-q", "--verify", "MERGE_HEAD").code == 0
end

local function settle()
  t.ok(t.git.wait(20000), "the repository and the git buffers settle")
end

local function press(keys)
  t.keys(keys)
  settle()
end

local function answer(text)
  if text ~= "" then
    t.type(text)
    settle()
  end
  press "RET"
end

local function run(command)
  press "M-x"
  answer(command)
end

setup(dir, "merge", "-q", "--no-commit", "--no-ff", "feature/x")
t.ok(merging(), "a merge in progress")
t.open(dir .. "/README.md")
press "M-x git.status_dwim RET"

press "<f1> x"
answer "git.branch_and_checkout"
local help = t.buffer "Help" or ""
t.ok(help:find("`git checkout` runs then, with `-b` for `-c`", 1, true), "the help says so: " .. help)
press "q"

local function checkout_input(name)
  press "b"
  press "b"
  t.type(name)
  press "M-RET"
end

local merge_head = git("rev-parse", "MERGE_HEAD")
t.file(dir .. "/README.md", "keep my edits\n")
local edited = git("hash-object", "README.md")
checkout_input("README.md")
t.eq(git("hash-object", "README.md"), edited, "the unstaged edits survive")
t.expect_messages("README%.md.*path")

-- A deleted file is still in the index, but only the final -- protects it.
assert(os.remove(dir .. "/a.txt"))
checkout_input("a.txt")
t.eq(io.open(dir .. "/a.txt"), nil, "the deleted file stays deleted")
t.expect_messages("Git error: .*a%.txt")
t.eq(git("rev-parse", "MERGE_HEAD"), merge_head, "the merge is still in progress")

press "b"
press "c"
answer ""
answer "topic"
t.eq(git("rev-parse", "--abbrev-ref", "HEAD"), "topic", "b c created topic and checked it out")
t.ok(not merging(), "checkout ended the merge, as before")

setup(dir, "reset", "-q", "--hard")
local first_parent = git("rev-parse", "HEAD")
setup(dir, "merge", "-q", "--no-commit", "--no-ff", "feature/x")
t.ok(merging(), "a merge in progress again")
local merged = git("write-tree")
press "g"
press "U"
t.eq(git("diff", "--cached", "--ita-invisible-in-index", "--name-only"), "", "U unstaged everything")
t.eq(git("rev-parse", "MERGE_HEAD"), merge_head, "unstaging keeps the second parent")
t.file(dir .. "/unrelated.txt", "local only\n")
press "S"
t.ok(t.screen():find("Stage all changes?", 1, true), t.screen())
press "y"
setup(dir, "commit", "-qm", "Merge feature")
t.eq(git("show", "-s", "--format=%P"), first_parent .. " " .. merge_head, "both parents")
t.eq(git("rev-parse", "HEAD^{tree}"), merged, "the addition and rename survived, unrelated.txt stayed out")

press "$"
local log = t.buffer("process: demo") or ""
for _, line in ipairs { "checkout a.txt --", "checkout -b topic main --", "reset -N HEAD -- ." } do
  t.ok(log:find(line, 1, true), "$ lists git " .. line .. ":\n" .. log)
end
t.ok(not log:find("switch -c topic", 1, true), "no switch while merging:\n" .. log)

local fresh = t.file("fresh/a.txt", "a\n"):match("^(.*)/a%.txt$")
setup(fresh, "init", "-q", "-b", "main")
setup(fresh, "add", "a.txt")
t.file(fresh .. "/a.txt", "edited after staging\n")
t.git.open(fresh)
t.open(fresh .. "/a.txt")
settle()
run "git.file_unstage"
t.eq(git_in(fresh, "status", "--porcelain"), "?? a.txt", "the file is unstaged: " .. tostring(t.echo()))
t.open(fresh .. "/a.txt")
run "git.process_buffer"
log = t.buffer("process: fresh") or ""
t.ok(log:find("rm --cached --force -- a.txt", 1, true), "$ lists git rm --cached:\n" .. log)

press "q"
t.open(fresh .. "/a.txt")
setup(fresh, "add", "a.txt")
run "git.reset_index"
answer "HEAD"
t.eq(git_in(fresh, "ls-files", "--stage"), "", "reset to unborn HEAD empties the index")
t.eq(git_in(fresh, "status", "--porcelain"), "?? a.txt", "the working copy survives")

setup(fresh, "add", "a.txt")
setup(fresh, "commit", "-qm", "Base")
t.file(fresh .. "/hidden/added", "outside the cone\n")
setup(fresh, "add", "hidden")
setup(fresh, "commit", "-qm", "Add hidden path")
local head = git_in(fresh, "rev-parse", "HEAD")
setup(fresh, "sparse-checkout", "set", "--cone", "--")
t.eq(git_in(fresh, "ls-files", "-t", "hidden"), "S hidden/added")
run "git.reset_index"
answer "HEAD^"
t.eq(git_in(fresh, "write-tree"), git_in(fresh, "rev-parse", "HEAD~1^{tree}"), "the entire index matches the parent")
t.eq(git_in(fresh, "rev-parse", "HEAD"), head, "the branch did not move")
