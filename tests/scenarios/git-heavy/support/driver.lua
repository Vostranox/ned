-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "ned-adv360"
t.resize(110, 34)
local h = { root = t.git.fixture("heavy"):gsub("\\", "/"), name = "Zoë Test" }
h.dir = h.root .. "/" .. h.name
-- The fixture's own configuration names programs, which run only in a trusted project.
t.lua(("ned.opt.project.trusted_dirs = { %q }"):format(h.root))

t.lua [[
  ned.env.set("GIT_CONFIG_COUNT", "3")
  ned.env.set("GIT_CONFIG_KEY_0", "protocol.file.allow")
  ned.env.set("GIT_CONFIG_VALUE_0", "always")
  ned.env.set("GIT_CONFIG_KEY_1", "core.longpaths")
  ned.env.set("GIT_CONFIG_VALUE_1", "true")
  ned.env.set("GIT_CONFIG_KEY_2", "protocol.allow")
  ned.env.set("GIT_CONFIG_VALUE_2", "never")
]]
t.settle()

local function run(dir, ...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, table.concat({ ... }, " ") .. " in " .. dir .. "\n" .. out.stderr)
  return (out.stdout:gsub("\r?\n$", ""))
end

function h.git(...)
  return run(h.dir, ...)
end

-- Lua's C runtime can lose Unicode paths on Windows. Git reads the original bytes by object ID.
function h.bytes(path)
  local oid = h.git("hash-object", "-w", "--no-filters", "--", path)
  local out = t.git.git(h.dir, "cat-file", "blob", oid)
  t.eq(out.code, 0, out.stderr)
  return out.stdout
end

-- A custom update runs in the module, with only Git and shell builtins available.
function h.update_blob(contents)
  t.file(h.dir .. "/.git/update-data", contents)
  return run(h.dir .. "/lib space", "hash-object", "-w", "--no-filters", "--", "../.git/update-data")
end

function h.wait(check, why)
  for _ = 1, 200 do
    t.settle()
    if check() then return end
    t.git.wait(100)
  end
  error(why .. "\n" .. t.screen() .. "\n" .. (t.buffer("Messages") or ""):sub(-1000))
end

function h.press(keys)
  t.keys(keys)
  t.ok(t.git.wait(30000), "Git did not settle after " .. keys .. "\n" .. t.screen())
end

function h.shows(text)
  h.wait(function()
    return (t.screen() .. (t.buffer("Minibuf-1") or "")):find(text, 1, true)
  end, "Expected " .. text)
end

function h.answer(text)
  if text and text ~= "" then t.type(text) end
  h.press "RET"
end

function h.status()
  t.open(h.dir .. "/lines.txt")
  h.press "M-x git.status_dwim RET"
  h.wait(function()
    return t.lua("return ned.buffer.current().name") == h.name and (t.buffer(h.name) or ""):find("Modules (8)", 1, true)
  end, "Expected all module rows on opening status")
end

function h.log()
  h.press "$"
  local log = t.buffer("process: " .. h.name) or ""
  h.press "q"
  return log
end

function h.rev(ref)
  return h.git("rev-parse", "--verify", ref)
end

function h.clean()
  h.press "g"
  t.eq(h.git("status", "--porcelain=v2"), "", "clean repository")
  local status = t.buffer(h.name) or ""
  t.ok(not status:find("staged changes") and not status:find("Staged changes")
    and not status:find("Untracked files") and not status:find("GitError!"), status)
end

return h
