-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
t.scheme "emacs"
t.lua [[ ned.opt.git.gutter = false ]]
local script = r.wrap [[
case " $* " in
  *" --version "*) part=open ;;
  *" stash list "*) part=list ;;
  *) exit 0 ;;
esac
if test -f "$0.$part"; then
  mv "$0.$part" "$0.held"
  while test -f "$0.held"; do sleep .02; done
  if test "$part" = list; then echo "stash list failed" >&2; exit 1; fi
fi
]]
for _, text in ipairs { "older", "newer" } do
  r.write("a.txt", text .. "\n")
  r.git("stash", "push", "-q", "-m", text)
end
local keep = r.git("rev-parse", "stash@{0}")
local function early_answer(part)
  t.file(script .. "." .. part, "")
  r.run "git.stash_drop"
  r.eventually(function() return r.read("../wrapped-git.held", r.top) end, part)
  t.advance(500)
  t.type "stash@{1}"
  assert(os.remove(script .. ".held"))
end

-- The first open from a file checks the Git version before listing stashes.
t.open(r.dir .. "/README")
early_answer("open")
r.shows "Drop stash"
t.keys "RET"
r.idle()
t.eq(r.git("stash", "list", "--format=%H"), keep)
t.eq(t.buffer("README"), "readme\n")

-- If no picker opens, the first 's' must not stage the whole section.
r.write("a.txt", "unstaged\n")
r.run "git.status_dwim"
r.idle()
local pos = assert(t.buffer("repo"):find("Unstaged changes", 1, true)) - 1
t.lua(("ned.view.current():set_selections({%d})"):format(pos))
local index = r.git("write-tree")
early_answer("list")
r.echoes "stash list failed"
r.idle()
t.eq(r.git("write-tree"), index)
t.eq(r.git("rev-parse", "refs/stash"), keep)
