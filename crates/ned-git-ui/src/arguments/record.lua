-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Text answers are literal picker input. A leading ! gives a key instead.
local answers = {
  am_apply_maildir = {"a.txt"}, am_apply_patches = {"a.txt"}, patch_apply = {"a.txt"}, patch_create = {"HEAD"},
  bisect_start = {"main", "v1.0"}, bisect_run = {"main", "v1.0", "true"},
  checkout = {"feature/x"}, branch_checkout = {"feature/x"}, branch_and_checkout = {"main", "new"},
  branch_orphan = {"main", "new"}, branch_create = {"main", "new"}, branch_spinout = {"new"},
  checkout_remote_ref = {"origin", "refs/heads/feature/x"}, branch_spinoff = {"new"},
  cherry_copy = {"feature/x"}, cherry_apply = {"feature/x"}, cherry_harvest = {"feature/x", "feature/x"},
  cherry_donate = {"main", "feature/x"}, revert_and_commit = {"main"}, revert_no_commit = {"main"},
  commit_absorb_modules = {"HEAD^"},
  diff_toggle_file_filter = {"a.txt"}, diff_range = {"v1.0..main"}, diff_paths = {"a.txt", "b.py"},
  diff_worktree_revision = {"main"}, show_commit = {"main"}, stash_show = {"!RET"},
  fetch_elsewhere = {"origin"}, fetch_branch = {"origin", "main"}, fetch_refspec = {"origin", "main"},
  log_other = {"main"}, log_matching_tags = {"v*"}, log_matching_branches = {"m*"},
  log_merged = {"HEAD", "main"}, reflog_other = {"main"},
  merge_plain = {"feature/x"}, merge_absorb = {"feature/x"}, merge_editmsg = {"feature/x"},
  merge_nocommit = {"feature/x"}, merge_squash = {"feature/x"}, merge_dissolve = {"feature/x"},
  mergetool = {"a.txt"}, notes_edit = {"HEAD"}, notes_merge = {"test"}, notes_remove = {"HEAD"},
  pull_elsewhere = {"origin/main"}, push_other = {"main", "origin/main"}, push_elsewhere = {"origin/main"},
  push_refspecs = {"origin", "main"}, push_matching = {"origin"}, push_tag = {"v1.0", "origin"},
  push_tags = {"origin"}, push_notes = {"commits", "origin"},
  rebase_branch = {"feature/x"}, rebase_subset = {"feature/x"}, remote_add = {"example", "../origin.git", "!n"},
  shortlog_since = {"v1.0"}, shortlog_range = {"main"}, show_refs_other = {"main"}, refs_commit_count = {"all"},
  sparse_checkout_set = {"src"}, sparse_checkout_add = {"src"},
  submodule_add = {"../other", "!RET"}, submodule_foreach = {"true"}, submodule_populate = {"empty"},
  submodule_update = {"sub"}, submodule_synchronize = {"sub"}, submodule_unpopulate = {"sub"},
  submodule_remove = {"sub"}, subtree_push = {"origin", "main"}, subtree_split = {"HEAD"},
  subtree_add = {"origin", "main"}, subtree_add_commit = {"HEAD"}, subtree_merge = {"HEAD"},
  subtree_pull = {"origin", "main"}, tag_create = {"v2.0", "HEAD", "message"}, tag_release = {"!RET", "message"},
  tag_delete = {"v1.0"}, worktree_add_sparse = {"feature/x", "!RET", "src"},
  worktree_checkout = {"feature/x", "!RET"}, worktree_branch = {"topic", "main", "!RET"},
}

local function respond(menu, name, i, editor)
  local inputs = answers[name] or {}
  if menu == "submodule" and editor == "--all" then
    inputs = {"!y"}
  elseif name == "cherry_spinout" or name == "cherry_spinoff" then
    inputs = {"main", "new" .. i, "feature/x"}
  elseif menu == "clone" then
    inputs = {"!p", dir, "../new", "!n"}
    if name:match("since") or name:match("exclude") then table.insert(inputs, 1, "v1.0") end
  end
  for _, value in ipairs(inputs) do
    if not prompt() then break end
    answer(value)
  end
  if mode() == "git-log-select" then
    if name == "commit_absorb_modules" then
      t.lua [[ ned.view.current():set_selections({ ned.buffer.current():text():find("Add helper", 1, true) - 1 }) ]]
    end
    press "."
  end
  if name == "reshelve_since" and prompt() then
    press "RET"
  end
  if prompt() and t.screen():find("(y or n)", 1, true) then press "y" end
end

-- The Rust test supplies cases from the unfiltered editing templates. Keep the real
-- command and controls, with a single key so even conditional entries can be exercised.
local function invoke(menu, name, args)
  local command = name:match("^blame%.") and name or "git." .. name
  local value = args:gsub("%S+", function(word) return ("%q,"):format(word) end)
  local ok, err = t.config(([[
    ned.menu.define {
      name = "git.%s", title = "Test", %s value = {%s},
      groups = {{title = "Test", {"x", "Action", command = %q}}}
    }
  ]]):format(menu, controls[menu], value, command))
  assert(ok, err)
  t.file(action, name .. "\n")
  t.file(log, "")
  t.lua(('ned.menu.open("git.%s")'):format(menu))
  press "x"
  return t.lua(('return table.concat(ned.menu.args("git.%s"), " ")'):format(menu))
end

-- These pairs must be refused even if Git itself would accept the last word.
table.insert(refusals, {"merge", "merge_plain", "--ff-only --no-ff", "Choose either --ff-only or --no-ff"})
table.insert(refusals, {"push", "push_upstream", "--force-with-lease --force",
  "Choose either --force-with-lease or --force"})
table.insert(refusals, {"stash_push", "stash_push", "--keep-index --no-keep-index",
  "Choose either --keep-index or --no-keep-index"})
table.insert(refusals, {"revert", "revert_and_commit", "--edit --no-edit", "Choose either --edit or --no-edit"})
table.insert(refusals, {"cherry_pick", "cherry_copy", "--ff -x", "Choose either --ff or -x"})
table.insert(refusals, {"am", "am_apply_patches", "-p-1", "-p needs a non-negative number"})
table.insert(refusals, {"fetch", "fetch_elsewhere", "--jobs=x", "--jobs= needs a non-negative number"})
table.insert(refusals, {"log_menu", "log_current", "--graph-lane-limit=2", "Enable --graph or clear --graph-lane-limit"})
table.insert(refusals, {"log_refresh", "log_refresh_buffer", "--graph-lane-limit=2", "Enable --graph or clear --graph-lane-limit"})
for _, case in ipairs(refusals) do
  local menu, name, flag, message = table.unpack(case)
  invoke(menu, name, flag)
  t.expect_messages("^" .. message:gsub("(%W)", "%%%1") .. "$")
  t.eq(t.lua("return table.concat(ned.menu.args(), ' ')"), flag, "Refusal must leave the menu unchanged")
  t.lua "ned.menu.close()"
end

local modules = false
for i, case in ipairs(cases) do
  local menu, name, flags, editor, unrelated = table.unpack(case)
  -- Distinguish these queries in the model cache, even when revisions coincide.
  flags = flags:gsub("%-%-unified=5", "--unified=" .. i):gsub("%-%-max%-count=17", "--max-count=" .. i)
  flags = flags:gsub("%-Stest", "-Stest" .. i)
  status()
  local spread = name == "commit_absorb" or name == "commit_autofixup" or name == "branch_spinout"
  if spread then
    t.file(dir .. "/a.txt", "change\n")
    setup(dir, "add", "a.txt")
  elseif name == "commit_absorb_modules" then
    local function gitlink()
      return "160000," .. t.git.git(dir, "rev-parse", "HEAD").stdout:gsub("%s+$", "") .. ",vendor"
    end
    setup(dir, "switch", "-qc", "module-test")
    setup(dir, "update-index", "--add", "--cacheinfo", gitlink())
    setup(dir, "commit", "-qm", "Add module")
    setup(dir, "update-index", "--cacheinfo", gitlink())
    press "M-x git.refresh RET"
  elseif name == "branch_delete" then
    setup(dir, "switch", "-q", "feature/x")
    press "M-x git.refresh RET"
  elseif menu == "submodule" and not modules then
    setup(dir, "-c", "protocol.file.allow=always", "submodule", "add", "-q", "../other", "sub")
    local head = t.git.git(dir, "rev-parse", "HEAD").stdout:gsub("%s+$", "")
    setup(dir, "update-index", "--add", "--cacheinfo", "160000," .. head .. ",empty")
    modules = true
  elseif menu == "blame_menu" then
    t.open(dir .. (name == "blame.copy_hash" and "/src/lib.rs" or "/a.txt"))
    if name == "blame.copy_hash" then invoke(menu, "blame_toggle", "") end
    if name == "blame_reverse" or name == "blame_removal" then
      local rev = name == "blame_reverse" and "main" or "v1.0"
      press "M-x git.find_file RET"
      wait_for(prompt, "revision picker")
      answer(rev)
      wait_for(prompt, "file picker")
      answer("a.txt")
      wait_for(function()
        return t.lua("return ned.buffer.current().name") == "a.txt @ " .. rev
      end, "historical file")
    end
  elseif menu == "diff_refresh" then
    press "M-x git.diff_range RET"
    answer("v1.0..main")
  elseif menu == "log_refresh" then
    if flags:find("--follow", 1, true) then
      t.open(dir .. "/a.txt")
      press "M-x git.log_buffer_file RET"
    else
      press "M-x git.log_current RET"
    end
  end

  if menu == "log_menu" and name:match("^log_") and flags:find("-- a.txt", 1, true) then
    -- Follow becomes applicable once a single file is selected.
    unrelated = unrelated:gsub("%-%-follow", "")
    flags = "--follow " .. flags
  end
  local selected = invoke(menu, name, unrelated .. " " .. editor .. " " .. flags)
  for word in editor:gmatch("%S+") do
    t.ok((" " .. selected .. " "):find(" " .. word .. " ", 1, true), name .. " needs " .. word)
  end
  if name == "branch_delete" then
    -- The recorder stops each switch before HEAD changes, so both choices are available.
    local function leave(key, destination)
      wait_for(prompt, "Delete branch")
      answer("refs/heads/feature/x")
      wait_for(function() return t.screen():find("Branch feature/x is checked out", 1, true) end,
        "choice for the current branch")
      press(key)
      if key == "c" then
        wait_for(function() return t.screen():find("Delete unmerged branch feature/x?", 1, true) end,
          "confirm deletion before switching to main")
        press "y"
      end
      t.ok(matches(recorded(), name, "switch " .. flags .. " " .. destination, unrelated), t.screen())
    end
    leave("d", "--detach")
    invoke(menu, name, unrelated .. " " .. flags)
    leave("c", "main")
  else
    respond(menu, name, i, editor)
  end
  if menu == "clone" then
    -- The destination has no repository handle. Wait for the process to start before
    -- waiting for it to exit, otherwise an idle pool may mean it hasn't started yet.
    wait_for(function() return recorded():find("\30clone\31", 1, true) end, "clone did not start")
    t.ok(t.proc.wait_idle(20000), "clone did not exit")
    t.settle()
  end
  local data = recorded()
  if name == "diff_toggle_file_filter" and flags:find("-- a.txt", 1, true) then
    -- Toggling an active filter shows the full diff again.
    flags = flags:gsub("%-%- a%.txt", "")
    unrelated = unrelated .. " a.txt"
  end
  if name:match("^commit_instant_") then
    -- The recorder stops at the temporary commit. Only the rebase signs.
    flags = flags:gsub("%-%-gpg%-sign=test", "--no-gpg-sign")
    unrelated = unrelated .. " --gpg-sign=test"
  end
  t.ok(matches(data, name, flags, unrelated), menu .. " " .. name .. " expected " .. flags .. "\n" ..
    data:gsub("\31", " "):gsub("\30", "\n") .. "\n" .. t.screen())

  if name == "commit_absorb_modules" then
    setup(dir, "restore", "--staged", "--", "vendor")
    setup(dir, "switch", "-q", "main")
    press "M-x git.refresh RET"
  elseif name == "branch_delete" or name == "merge_dissolve" or name:match("^cherry_spin") or name == "cherry_donate" then
    setup(dir, "switch", "-q", "main")
    press "M-x git.refresh RET"
  elseif spread then
    setup(dir, "restore", "--staged", "--worktree", "--", "a.txt")
  end
end

-- Reach the write even when the settings control the editor or a different action.
local targets = {
  tag_delete = "tag --delete",
  worktree_checkout = "worktree add feature/x", worktree_branch = "worktree add -b topic",
  submodule_register = "submodule init sub empty",
}
for i, case in ipairs(no_git) do
  local menu, name, editor, unrelated = table.unpack(case)
  status()
  local selected = invoke(menu, name, unrelated .. " " .. editor)
  t.eq(selected, editor, name .. " editor settings")
  local target = targets[name]
  if target then respond(menu, name, i, editor) end
  local data = recorded()
  if target then
    t.ok(matches(data, name, target, ""), name .. " did not reach " .. target .. "\n" .. t.screen())
  elseif menu == "stash" and editor ~= "" then
    if editor == "--all" then
      t.ok(matches(data, name, "ls-files --others", "--exclude-standard"), name .. " must collect ignored files")
    else
      t.ok(matches(data, name, "ls-files --others --exclude-standard", ""), name .. " must skip ignored files")
    end
  end
  for word in (unrelated .. " " .. editor):gmatch("%S+") do
    for arg in data:gmatch("[^\30\31]+") do
      t.ok(arg ~= word, name .. " sent " .. word)
    end
  end
  if prompt() then press "C-g" end
  t.lua "ned.menu.close()"
end
