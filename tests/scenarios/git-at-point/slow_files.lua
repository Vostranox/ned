-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc
-- Slow Git file prompts accept defaults immediately and wait for completions of partial names.

local t = ned.test
local script = t.file("git-list-files", [[
case " $* " in
  *" ls-files -z --cached --deduplicate --full-name "*|*" diff-index -z --name-only "*)
    : > "$0.entered"
    while test -f "$0.hold"; do sleep .05; done
    if test -f "$0.fail"; then echo "cannot read fixture index" >&2; exit 1; fi ;;
esac
]])
local program = t.proc.script(script, "before_git")
t.lua(("ned.opt.git.program = %q"):format(program))
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
local function listing_started()
  local entered = io.open(script .. ".entered", "rb")
  if entered then entered:close(); return true end
end

t.file(script .. ".hold", "")
t.record_screens()
g.command("git.file_checkout")
g.selected("a.txt")
g.wait(listing_started, "Git started listing files")
t.advance(500)
t.settle()
t.ok((t.buffer("Messages") or ""):find("Listing tracked files (git ls-files)", 1, true), "Announced the slow listing")
t.keys "C-g"
t.ok(t.git.wait(2000), "Cancelling the prompt stopped Git while the listing was held")
t.eq(t.lua "return ned.picker.session()", nil, "The picker closed")
local frames = table.concat(t.screens(), "\n")
t.ok(frames:find("Checkout file (default a.txt)", 1, true), "The file was offered while Git was held")
g.command("git.file_checkout")
g.selected("a.txt")
t.keys "RET"
g.wait(function() return t.screen():find("Checkout a.txt from revision", 1, true) end,
  "The untouched default opened the revision prompt while the listing was held")
t.keys "C-g"

g.command("git.file_checkout")
g.selected("a.txt")
t.type "README"
t.keys "RET"
t.advance(500)
t.settle()
t.ok(t.screen():find("Checkout file", 1, true), "Return waits for a possible completion")
assert(os.remove(script .. ".hold"))
g.wait(function() return t.screen():find("Checkout README.md from revision", 1, true) end,
  "The pending Return selected the listed file")
t.keys "C-g"

t.file(script .. ".fail", "")
g.command("git.file_checkout")
g.wait(function() return (t.buffer("Messages") or ""):find("cannot read fixture index", 1, true) end,
  "Reported the failed listing")
g.selected("a.txt")
t.keys "C-g"
t.ok(g.git("diff", "--", "a.txt") ~= "", "Cancelling left the working copy intact")

assert(os.remove(script .. ".fail"))
t.file(script .. ".hold", "")
local backup = "README.md.bak"
t.file(g.dir .. "/" .. backup, "backup\n")
g.git("add", backup)
-- A path-limited stash also records the entire staged index. Start with both paths unstaged.
g.git("commit", "-qm", "Track backup")
t.file(g.dir .. "/" .. backup, "keep this edit\n")
t.open(g.dir .. "/" .. backup)
g.command("git.file_checkout")
g.selected(backup)
t.type(backup)
t.keys "RET"
g.wait(function() return t.screen():find("Checkout README.md.bak from revision", 1, true) end,
  "An exact match works while the listing is held")
t.keys "C-g"
g.command("git.file_checkout")
g.selected(backup)
t.type "README.md"
t.keys "RET"
t.advance(500)
t.settle()
t.ok(t.screen():find("Checkout file", 1, true), "An automatic partial match waits for the listing")
assert(os.remove(script .. ".hold"))
g.wait(function() return t.screen():find("Checkout README.md from revision", 1, true) end,
  "The exact filename won over the backup")
t.keys "C-g"

local previous = g.git("rev-parse", "stash")
t.file(g.dir .. "/README.md", "stash this edit\n")
t.file(script .. ".hold", "")
t.file(g.dir .. "/new-note", "untracked\n")
assert(os.remove(script .. ".entered"))
g.command("git.stash_push")
t.keys "- u - -"
g.selected(backup)
g.wait(listing_started, "the tracked file listing started")
t.type "new-note"
g.selected("new-note")
t.keys "RET"
g.wait(function()
  return t.lua "return table.concat(ned.menu.args(), ' ')" == "--include-untracked -- new-note"
end, "the untracked path completed while tracked files were held")
t.keys "C-q"
t.ok(t.git.wait(2000), "accepting the exact path cancels the held listing")

g.command("git.stash_push")
t.keys "- -"
g.selected(backup)
t.type "README.md"
t.keys "RET"
t.advance(500)
t.settle()
assert(os.remove(script .. ".hold"))
g.wait(function() return t.lua "return ned.picker.session() == nil" end, "The path list finished")
t.keys "P"
g.wait(function() return g.git("rev-parse", "stash") ~= previous end, "Stash pushed")
t.eq(g.git("stash", "show", "--name-only"), "README.md", "Stashed the exact path, leaving the backup")
