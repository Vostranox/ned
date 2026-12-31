-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Another Git client changes the repository during a prompt or inside a Git operation.

local t = ned.test
t.scheme "ned-adv360"
t.resize(180, 40)
local r = {}
r.top = t.file("confirmed/README", "fixture\n"):match("^(.*)/README$")
r.dir = r.top .. "/repo"

function r.git_in(dir, ...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, table.concat({ ... }, " ") .. ": " .. out.stderr)
  return (out.stdout:gsub("%s+$", ""))
end

function r.git(...)
  return r.git_in(r.dir, ...)
end

function r.has(rev)
  return t.git.git(r.dir, "rev-parse", "--verify", "--quiet", rev).code == 0
end

function r.write(name, bytes, dir)
  local path = (dir or r.dir) .. "/" .. name
  local file = io.open(path, "wb")
  if not file then
    t.file((path:gsub("^.*/confirmed/", "confirmed/")), "")
    file = assert(io.open(path, "wb"))
  end
  assert(file:write(bytes))
  file:close()
end

function r.read(name, dir)
  local file = io.open((dir or r.dir) .. "/" .. name, "rb")
  if not file then
    return nil
  end
  local bytes = file:read("a")
  file:close()
  return bytes
end

function r.commit(message, files, dir)
  for name, bytes in pairs(files or {}) do
    r.write(name, bytes, dir)
  end
  r.git_in(dir or r.dir, "add", "-A")
  r.git_in(dir or r.dir, "commit", "-q", "-m", message)
  return r.git_in(dir or r.dir, "rev-parse", "HEAD")
end

function r.hook(name, body)
  r.write(".git/hooks/" .. name, "#!/bin/sh\n" .. body)
  if not t.windows then
    t.eq(t.proc.run("chmod", "+x", r.dir .. "/.git/hooks/" .. name).code, 0)
  end
end

function r.unhook(name)
  assert(os.remove(r.dir .. "/.git/hooks/" .. name))
end

-- The wrapper may intervene only while $0.armed exists.
function r.wrap(body)
  local script = t.file("wrapped-git", body)
  t.lua(("ned.opt.git.program = %q"):format(t.proc.script(script, "before_git")))
  return script
end

function r.eventually(check, what)
  for _ = 1, 150 do
    if check() then
      return
    end
    t.git.wait(100)
    t.advance(100)
    t.settle()
  end
  t.ok(check(), (type(what) == "function" and what() or what) .. "\n" .. t.screen())
end

function r.shows(text)
  r.eventually(function()
    return t.screen():find(text, 1, true) ~= nil
  end, "the screen shows: " .. text)
end

function r.echoes(text)
  r.eventually(function()
    return tostring(t.echo()):find(text, 1, true) ~= nil
  end, function()
    return "the echo area says " .. text .. ", not " .. tostring(t.echo())
  end)
end

function r.idle()
  t.ok(t.git.wait(20000), "git settles")
end

function r.run(command)
  t.keys "M-x"
  t.type(command)
  t.keys "RET"
end

function r.answer(prompt, text)
  r.shows(prompt)
  if text ~= "" then
    t.type(text)
    t.settle()
  end
  t.keys "RET"
end

function r.move_worktree(from, to)
  -- The second prompt can show the full checkout path twice.
  t.resize(300, 40)
  r.run "git.worktree_move"
  r.answer("Move worktree", from)
  r.answer(from:match("[^/]+$") .. " to", to)
end

t.git.git(r.top, "init", "-q", "-b", "main", "repo")
r.commit("Base", { ["a.txt"] = "a\n", ["b.txt"] = "b\n", ["README"] = "readme\n" })

-- Status refuses new commands during a slow job, so start from a file.
function r.open()
  t.git.open(r.dir)
  t.open(r.dir .. "/README")
  r.idle()
end

return r
