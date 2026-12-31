-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

local t = ned.test
t.lua [[ ned.opt.language.cc_program = "no-grammar-compiler" ]]
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
t.lua(("ned.opt.project.trusted_dirs = { %q }"):format(r.dir))
t.lua [[
  local menus = require("ned.git.menus")
  menus["git.rebase"].detail = 7
  menus["git.cherry_pick"].detail = 7
]]
-- Record the signing key in the signature so the test needs no keyring.
r.hook("signer", [[
cat >/dev/null
for key do :; done
printf '%s\n' "-----BEGIN PGP SIGNATURE-----" "$key" "-----END PGP SIGNATURE-----"
echo '[GNUPG:] SIG_CREATED D 1 10 00 0 TEST' >&2
]])
r.git("config", "gpg.program", r.dir .. "/.git/hooks/signer")
r.git("config", "user.signingkey", "configured")
r.git("switch", "-qc", "topic")
local middle = r.commit("Selected", { selected = "move\n" })
r.commit("Later", { later = "stay\n" })
r.git("switch", "-q", "main")
r.commit("Mine", { mine = "mine\n" })
r.open()
r.run "git.status_dwim"
r.idle()

local function signed(branch, key)
  local commit = r.git("cat-file", "-p", branch)
  t.ok(commit:find("gpgsig ", 1, true) and commit:find("\n " .. key .. "\n", 1, true), commit)
end

t.keys "A - S"
r.answer("Sign using gpg", "key ü")
t.keys "h"
r.answer("Harvest cherry", middle)
r.idle()
signed("main", "key ü")
signed("topic", "key ü")

local function dates()
  t.keys "t"
  r.eventually(function() return t.lua("return ned.buffer.current().name"):find("^git%-log%-select") end, "log")
  r.shows "Selected"
  t.keys "."
  r.answer("Date for first commit", "")
  r.idle()
end
r.git("config", "commit.gpgSign", "true")
t.git.refresh(t.git.open(r.dir))
r.idle()
t.keys "r"
dates()
signed("main", "configured")
t.keys "r - S"
r.answer("Sign using gpg", "explicit ü")
dates()
signed("main", "explicit ü")
