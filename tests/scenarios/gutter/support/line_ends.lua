-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Compare gutter hunks with Git's diff and the result of applying a patch to a copy of the index.

local t = ned.test
local M = {}

function M.numbered(ending, edits)
  local out = {}
  for n = 1, 40 do
    local line = edits and edits[n] or ("line " .. n)
    out[n] = line:sub(-1) == "\n" and line or line .. ending
  end
  return table.concat(out)
end

function M.write(path, bytes)
  local file = assert(io.open(path, "wb"))
  file:write(bytes)
  file:close()
end

function M.read(path)
  local file = assert(io.open(path, "rb"))
  local bytes = file:read("a")
  file:close()
  return bytes
end

function M.repository(name, blob)
  local path = t.file(name .. "/f.txt", "")
  local dir = path:match("^(.*)/f%.txt$")
  M.write(path, blob)
  M.git(dir, "init", "-q", "-b", "main")
  M.git(dir, "add", "f.txt")
  M.git(dir, "commit", "-q", "-m", "File")
  return dir, path
end

function M.git(dir, ...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, table.concat({ ... }, " ") .. ": " .. out.stderr)
  return out.stdout
end

function M.same(actual, expected, what)
  if actual == expected then return end
  local function lines(text)
    local out = {}
    for line in (text or ""):gmatch("[^\n]*\n?") do out[#out + 1] = line end
    return out
  end
  local got, want = lines(actual), lines(expected)
  for n = 1, math.max(#got, #want) do
    if got[n] ~= want[n] then
      error(("%s: line %d is %q, not %q"):format(what, n, got[n] or "", want[n] or ""), 2)
    end
  end
end

-- A distinct timestamp forces Git to read past its stat cache.
function M.edit(path, bytes)
  M.write(path, bytes)
  M.fresh(path)
end

function M.fresh(path)
  t.touch(path, os.time() + 2)
end

-- A deletion counts at the line following it.
local function lines_of_git(dir, all, rev)
  local args = { "diff", "-U0", "--text" }
  args[#args + 1] = rev
  args[#args + 1] = "--"
  args[#args + 1] = "f.txt"
  local out = {}
  for start, count in M.git(dir, table.unpack(args)):gmatch("\n@@ %-[%d,]+ %+(%d+),?(%d*) @@") do
    local first, n = tonumber(start), tonumber(count) or 1
    if n == 0 then
      out[#out + 1] = first + 1
    else
      for i = 0, all and n - 1 or 0 do
        out[#out + 1] = first + i
      end
    end
  end
  return out
end

function M.bars_of_git(dir)
  local unstaged = {}
  for _, line in ipairs(lines_of_git(dir, true)) do
    unstaged[line] = true
  end
  local out = {}
  for _, line in ipairs(lines_of_git(dir, true, "HEAD")) do
    out[#out + 1] = line .. (unstaged[line] and "" or "s")
  end
  return table.concat(out, " ")
end

function M.bars()
  return t.lua [[
    local b = ned.buffer.current()
    local out = {}
    for _, d in ipairs(ned.decor.namespace("git-gutter"):get(b)) do
      local staged = (d.face or ""):find("^git%-gutter%-staged%-") and "s" or ""
      out[#out + 1] = b:line_col(d.from).line .. staged
    end
    return table.concat(out, " ")
  ]]
end

M.every = (function()
  local out = {}
  for n = 1, 40 do out[n] = n end
  return table.concat(out, " ")
end)()

-- A short git poll can expire in the watcher's flush, before the manual clock reaches the gutter's timer.
function M.wait_until(done)
  for _ = 1, 400 do
    if done() then return end
    if not t.git.wait(25) then t.settle() end
  end
end

function M.expect_bars(dir, expected, what, unsaved)
  M.wait_until(function() return M.bars() == expected end)
  t.eq(M.bars(), expected, what .. "\n" .. (t.buffer("Messages") or ""))
  if not unsaved then
    t.eq(M.bars_of_git(dir), expected, what .. ", as git diff")
  end
end

function M.go(n)
  t.lua(("local b = ned.buffer.current(); ned.view.current():set_selections({ b:pos({ line = %d }) })"):format(n))
end

function M.says(message)
  M.wait_until(function() return (t.echo() or ""):find(message, 1, true) == 1 end)
  t.eq((t.echo() or ""):sub(1, #message), message, "the echo area\n" .. (t.buffer("Messages") or ""))
end

function M.asks(question)
  M.wait_until(function() return t.screen():find(question .. " (y or n)", 1, true) end)
  t.ok(t.screen():find(question .. " (y or n)", 1, true), "asks " .. question .. ": " .. t.screen())
end

function M.index(dir)
  return M.git(dir, "rev-parse", ":f.txt")
end

function M.applied(dir, line)
  local diff = M.git(dir, "diff", "-U0", "--text", "--", "f.txt")
  local header = diff:match("^(.-\n)@@")
  local hunks, current = {}, nil
  for l in diff:sub(#header + 1):gmatch("[^\n]*\n") do
    if l:sub(1, 3) == "@@ " then
      current = { l }
      hunks[#hunks + 1] = current
    else
      current[#current + 1] = l
    end
  end
  local patch
  for _, hunk in ipairs(hunks) do
    local start, count = hunk[1]:match("%+(%d+),?(%d*) @@")
    local first, n = tonumber(start), tonumber(count) or 1
    if first <= line and line < first + math.max(n, 1) then
      patch = header .. table.concat(hunk)
    end
  end
  assert(patch, "git diff has no hunk at line " .. line .. ":\n" .. diff)
  local git_dir = dir .. "/.git/"
  M.write(git_dir .. "reference-index", M.read(git_dir .. "index"))
  M.write(git_dir .. "reference-patch", patch)
  local out = t.proc.run("sh", "-c", [[
    cd "$1" && GIT_INDEX_FILE=.git/reference-index && export GIT_INDEX_FILE &&
    git apply --cached --unidiff-zero .git/reference-patch && git rev-parse :f.txt
  ]], "sh", dir)
  t.eq(out.code, 0, "git apply --cached: " .. out.stderr .. "\n" .. patch)
  return out.stdout
end

function M.stage(dir, line, what)
  local expected = M.applied(dir, line)
  M.go(line)
  t.keys "C-x v S"
  M.says "Hunk staged"
  t.ok(t.git.wait(20000), "the stage settles")
  t.eq(M.index(dir), expected, what .. ": the index holds what git apply --cached makes")
end

function M.unstage(line)
  M.go(line)
  t.keys "C-x v u"
  M.says "Hunk unstaged"
  t.ok(t.git.wait(20000), "the unstage settles")
end

function M.revert(line, path)
  M.go(line)
  t.keys "C-x v n"
  M.asks "Revert current hunk in f.txt?"
  t.keys "y"
  M.says "Hunk reverted"
  t.ok(t.git.wait(20000), "the revert settles")
  M.fresh(path)
end

return M
