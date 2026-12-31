-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- Project file results account for ignore rules, submodules and sparse checkouts.

local t = ned.test
t.scheme "ned-adv360"
t.lua [[
  ned.opt.prompt.layout = "list"
  -- Initialize the repositories without copying the host's Git templates into each one.
  ned.env.set("GIT_TEMPLATE_DIR", "")
]]

local function git(dir, ...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, "git " .. table.concat({ ... }, " ") .. ": " .. out.stderr)
  return out.stdout
end

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what)
end

local function prompting()
  return t.lua [[ return ned.picker.session() ~= nil ]]
end

local function candidates()
  t.keys "M-a"
  local exported = t.lua [[ return ned.buffer.current():text() ]]
  local out = {}
  for line in (exported or ""):gmatch("[^\n]+") do
    out[#out + 1] = line:match("%s%d+:%d%d%s(.+)$") or line:match("%s%d%d%d%d%s(.+)$")
  end
  table.sort(out)
  return table.concat(out, ",")
end

local function listing(dir, module)
  local files = {}
  for name in git(dir, "ls-files", "-z", "-c", "-o", "--exclude-standard"):gmatch("[^%z]+") do
    if name ~= module then
      files[#files + 1] = name
    end
  end
  if module then
    for name in git(dir .. "/" .. module, "ls-files", "-z", "-c", "-o", "--exclude-standard"):gmatch("[^%z]+") do
      files[#files + 1] = module .. "/" .. name
    end
  end
  table.sort(files)
  return table.concat(files, ",")
end

local inner = t.file("subsrc/inner.txt", "inner\n")
local subsrc = inner:match("^(.*)/inner%.txt$")
git(subsrc, "init", "-q")
git(subsrc, "add", ".")
git(subsrc, "commit", "-q", "-m", "sub")
local readme = t.file("repo/README", "top\n")
local repo = readme:match("^(.*)/README$")
t.file("repo/.gitignore", "target/\n*.log\n")
t.file("repo/src/lib.rs", "\n")
t.file("repo/kept.log", "tracked although ignored\n")
git(repo, "init", "-q")
git(repo, "add", "README", ".gitignore", "src/lib.rs")
git(repo, "add", "-f", "kept.log")
git(repo, "-c", "protocol.file.allow=always", "submodule", "add", "-q", subsrc, "sub")
git(repo, "commit", "-q", "-m", "repo")
t.file("repo/new.txt", "untracked\n")
t.file("repo/target/out.o", "ignored\n")
t.file("repo/debug.log", "ignored\n")

t.open(readme)
t.keys "M-t"
wait_for(prompting, "the project files")
local want = listing(repo, "sub")
t.ok(want:find("kept.log", 1, true) and want:find("sub/inner.txt", 1, true), want)
t.ok(not want:find("debug.log", 1, true) and not want:find("target/", 1, true), want)
t.eq(candidates(), want, "M-t lists what git lists, the submodule merged")

local parent = repo:match("^(.*)/repo$")
git(parent, "clone", "-q", repo, "clone")
local clone = parent .. "/clone"
t.open(clone .. "/README")
t.keys "M-t"
wait_for(prompting, "the clone's files")
local plain = {}
for name in listing(clone):gmatch("[^,]+") do
  if name ~= "sub" then
    plain[#plain + 1] = name
  end
end
t.eq(candidates(), table.concat(plain, ","), "an uninitialized submodule adds nothing")

local x = t.file("sparse/in/deep/x.txt", "x\n")
local sparse = x:match("^(.*)/in/deep/x%.txt$")
t.file("sparse/in/deep/y.txt", "y\n")
t.file("sparse/out/z.txt", "z\n")
git(sparse, "init", "-q")
git(sparse, "add", ".")
git(sparse, "commit", "-q", "-m", "all")
git(sparse, "sparse-checkout", "set", "--cone", "in")
t.open(x)
t.keys "M-t"
wait_for(prompting, "the sparse checkout's files")
-- Read the rows directly because a Dired export omits absent files listed in the index.
local rows = {}
for line in t.buffer("completions"):gmatch("[^\n]+") do
  local row = line:gsub("^%s+", ""):gsub("%s+$", "")
  local name, dir = row:match("^(%S+)  (%S+/)$")
  rows[#rows + 1] = name and dir .. name or row
end
table.sort(rows)
t.eq(table.concat(rows, ","), listing(sparse), "a sparse checkout: its index")
t.keys "C-g"

t.file("nested/src/app/main.rs", "fn main() {}\n")
local lib = t.file("nested/src/app/lib.rs", "\n")
local nested = lib:match("^(.*)/src/app/lib%.rs$")
git(nested, "init", "-q")
git(nested, "add", ".")
t.open(lib)
t.keys "M-t"
wait_for(prompting, "the nested project's files")
local label = t.lua [[
  for _, v in ipairs(ned.view.list()) do
    if v.role == "prompt" then return v.buffer:text() end
  end
]]
local home = os.getenv("HOME") or ""
local shown = nested
if home ~= "" and shown:sub(1, #home) == home then
  shown = "~" .. shown:sub(#home + 1)
end
t.eq(label, "Find file in " .. shown .. "/src/app/: ", "the common parent in the prompt")
local names = {}
for line in t.buffer("completions"):gmatch("[^\n]+") do
  names[#names + 1] = (line:gsub("%s+$", ""))
end
table.sort(names)
t.eq(table.concat(names, ","), "lib.rs,main.rs", "the names without it")
t.keys "m a i n RET"
t.eq(t.lua "return ned.buffer.current().name", "main.rs")
