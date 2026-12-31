-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "emacs"
local dir = t.git.fixture("demo", "clean")
local setup = t.git.fixture_step
setup(dir, "config", "branch.main.pushRemote", "origin")
setup(dir, "notes", "add", "-m", "example", "HEAD")

-- Without a target action, run the whole operation in the private fixture. For the
-- matrix, stop its target write to keep the same history for the next action.
-- Unit and record separators preserve argument boundaries even in filter scripts.
local log = t.file("record", "")
local action = t.file("action", "")
local tools = t.file("tools/empty", ""):match("(.+)/empty$")
for _, exe in ipairs { "git-absorb", "git-autofixup", "git-when-merged" } do
  t.proc.script(t.file("tools/" .. exe, "#!/bin/sh\nexit 76\n"))
end
local script = t.file("bin/record-git", ([=[#!/bin/sh
(
while [ "$#" -gt 0 ]; do
  case "$1" in
    -c|-C|--git-dir|--work-tree) shift 2 ;;
    --exec-path) echo %q; exit 77 ;;
    -*) shift ;;
    *) break ;;
  esac
done
read -r action < %q || :
(IFS=$(printf '\037'); printf '\036%%s\036' "$*" >> %q)
[ -n "$action" ] || exit 0
case "$1" in
  merge|rebase|pull|push|cherry-pick|revert|commit|am|apply|clone|format-patch|subtree|absorb|autofixup|filter-branch|mergetool|rm) exit 76 ;;
  fetch) if [ "$action" = checkout_remote_ref ]; then exit 77; fi; exit 76 ;;
  switch|checkout) case "$action" in cherry_*|merge_dissolve) ;; *) exit 76 ;; esac ;;
  branch) case "$2" in --recurse-submodules) exit 76 ;; esac ;;
  worktree) if [ "$2" = add ]; then
      if [ "$action" = worktree_add_sparse ]; then exit 77; fi
      exit 76
    fi ;;
  stash) case "$2" in push) exit 76 ;; esac ;;
  tag) case " $* " in *" --force "*|*" --delete "*) exit 76 ;; esac ;;
  remote) case "$2" in add) exit 76 ;; esac ;;
  notes) case " $* " in *" remove "*|*" merge "*|*" prune "*|*" edit "*|*" add "*) exit 76 ;; esac ;;
  bisect) case "$2" in start) exit 76 ;; esac ;;
  submodule|sparse-checkout) case "$2" in absorbgitdirs) exit 77 ;; list|status) ;; *) exit 76 ;; esac ;;
  diff) case " $* " in *" --diff-filter=U "*) printf 'a.txt\0'; exit 77 ;; esac ;;
  when-merged) echo HEAD; exit 77 ;;
esac
) || { code=$?; if [ "$code" = 77 ]; then exit 0; fi; exit "$code"; }
exec git "$@"
]=]):format(tools, action, log))
t.lua(([[
  ned.opt.git.program = %q
  ned.opt.git.gutter = false
  ned.opt.prompt.inline_reveal = "always"
]]):format(t.proc.script(script)))

local function press(keys)
  t.keys(keys)
  t.ok(t.git.wait(20000), keys .. " did not settle")
end
-- A file visit and a clone can still be pending when the repository is idle.
local function wait_for(ready, what)
  for _ = 1, 150 do
    if ready() then return end
    t.git.wait(100)
    t.settle()
  end
  t.ok(ready(), what .. "\n" .. t.screen())
end
local function prompt()
  return t.lua [[return ned.buffer.current().name:match("^Minibuf") ~= nil]]
end
local function mode()
  return t.lua "return ned.mode.current()"
end
local function answer(value)
  if value:sub(1, 1) == "!" then
    press(value:sub(2))
  else
    t.type(value)
    press "M-RET"
  end
end

local function recorded()
  local file = assert(io.open(log, "rb"))
  local data = file:read("a")
  file:close()
  return data
end

local function matches(data, name, flags, unrelated)
  if name == "fetch_modules" then
    -- Foreach always recurses and fetch always visits all remotes. Neither switch may be forwarded again.
    local expected = "submodule foreach --recursive git fetch --all --progress --no-recurse-submodules " .. flags
    return data:find("\30" .. expected:gsub(" ", "\31") .. "\30", 1, true) ~= nil
  end
  for call in data:gmatch("[^\30]+") do
    local argv = {}
    for word in call:gmatch("[^\31]+") do argv[word] = true end
    if name == "rebase_interactive" and argv["-i"] then argv["--interactive"] = true end
    if name == "reshelve_since" and argv['git commit-tree --gpg-sign=test "$@";'] then
      argv["--gpg-sign=test"] = true
    end
    local found = name ~= "notes_edit" or (argv.notes and argv.edit)
    for flag in flags:gmatch("%S+") do
      local word = flag:gsub("^%-%-max%-count=", "-n")
      if name:match("^show_refs_") or name == "refs_commit_count" then
        if word == "--merged" or word == "--no-merged" then
          if argv[word] then found = false end
          word = word .. "=HEAD"
        end
      end
      if not argv[word] then found = false end
    end
    for word in unrelated:gmatch("%S+") do
      if argv[word] then found = false end
    end
    if found then return true end
  end
end

local function status()
  if mode() ~= "git-status" then
    t.open(dir .. "/a.txt")
    press "C-x g"
  end
end

t.git.open(dir)
