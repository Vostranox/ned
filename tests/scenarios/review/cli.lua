-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The CLI manages checkpoints and waits for the user's decision on proposals and reviews.
-- ext: api, git

local t = ned.test
t.scheme "ned-adv360"
local server = t.api.start()
t.ok(server.cli, "the thin client exists (cargo build -p ned)")
local dir = t.git.fixture("demo")

local function read(name)
  local f = io.open(dir .. "/" .. name, "rb")
  if not f then
    return nil
  end
  local s = f:read("a")
  f:close()
  return s
end

local function write(name, text)
  local f = assert(io.open(dir .. "/" .. name, "wb"))
  f:write(text)
  f:close()
end

local function start(...)
  return t.api.spawn({ server.cli, ... }, { dir = dir, as = "terminal" })
end

local function ned_cli(...)
  return t.api.wait_process(start(...), 20000)
end

local function select(name)
  t.lua(([[
    for _, v in ipairs(ned.view.list()) do
      if v.buffer.name == %q then
        v:select()
        return
      end
    end
    error("no window shows " .. %q)
  ]]):format(name, name))
end

local created = ned_cli("checkpoint", "create", "--label", "before the turn")
t.eq(created.code, 0, created.stderr)
t.ok(created.stdout:find('"label":"before the turn"', 1, true), created.stdout)
t.ok(created.stdout:find('"session":"user"', 1, true), "a plain shell's checkpoints are the user's: " .. created.stdout)

write("README.md", read("README.md") .. "a new line\n")
local listed = ned_cli("checkpoint", "list")
t.eq(listed.code, 0, listed.stderr)
t.ok(listed.stdout:find('"n":1', 1, true), listed.stdout)
local diffed = ned_cli("checkpoint", "diff")
t.eq(diffed.code, 0, diffed.stderr)
t.ok(diffed.stdout:find('{"added":1,"path":"README.md","removed":0,"status":"modified"}', 1, true), diffed.stdout)
local patch = ned_cli("checkpoint", "diff", "--patch")
t.ok(patch.stdout:find("+a new line\n", 1, true), patch.stdout)

local proposed = t.file("proposed.txt", "fn main() {\n    println!(\"proposed\");\n}\nfn helper() {}\n")
local proposing = start("propose", "src/lib.rs", "--from", proposed, "--title", "say proposed")
t.ok(t.api.wait_screen("Proposal  lib.rs", 10000), t.screen())
t.eq(read("src/lib.rs"), "fn main() {\n    println!(\"hi\");\n}\nfn helper() {}\n", "nothing is written before the review")
select "proposal: lib.rs"
t.keys "S"
t.keys "C-c C-c"
local done = t.api.wait_process(proposing, 20000)
t.eq(done.code, 0, done.stderr)
t.eq(done.stdout, '{"outcome":"accepted"}\n')
t.eq(read("src/lib.rs"), "fn main() {\n    println!(\"proposed\");\n}\nfn helper() {}\n")

local other = t.file("other.txt", "nothing like it\n")
local rejecting = start("propose", "src/lib.rs", "--from", other)
t.ok(t.api.wait_screen("Proposal  lib.rs", 10000), t.screen())
select "proposal: lib.rs"
t.keys "C-c C-k"
local refused = t.api.wait_process(rejecting, 20000)
t.eq(refused.code, 1, refused.stderr)
t.eq(refused.stdout, '{"outcome":"rejected"}\n')
t.eq(read("src/lib.rs"), "fn main() {\n    println!(\"proposed\");\n}\nfn helper() {}\n")

local reviewing = start("review", "--wait")
t.ok(t.api.wait_screen("Review  user/1", 10000), t.screen())
t.keys "C-c C-k"
local reviewed = t.api.wait_process(reviewing, 20000)
t.eq(reviewed.code, 1, reviewed.stdout .. reviewed.stderr)
t.ok(reviewed.stdout:find('"finished":false', 1, true), reviewed.stdout)
t.eq(read("README.md"):sub(-11), "a new line\n", "an aborted review changes nothing")

local missing = ned_cli("review", "99", "--session", "user", "--wait")
t.ok(missing.code ~= 0, missing.stdout)
t.ok(missing.stderr:find("is gone", 1, true), missing.stderr)
