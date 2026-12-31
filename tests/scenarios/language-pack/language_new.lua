-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- Inspect a local grammar, open its manifest and build it before visiting the first source file.
local t = ned.test
t.area_keys()

local function read(path)
  local f = assert(io.open(path, "rb"))
  local contents = f:read("a")
  f:close()
  return contents
end

local function repo(name, files)
  local dir
  for path, contents in pairs(files) do
    local file = t.file("tree-sitter-" .. name .. "/" .. path, contents)
    dir = file:sub(1, -#path - 2)
  end
  for _, args in ipairs { {"init", "-q"}, {"add", "."}, {"commit", "-qm", "grammar"} } do
    local out = t.git.git(dir, (table.unpack or unpack)(args))
    t.eq(out.code, 0, out.stderr)
  end
  return dir, (t.git.git(dir, "rev-parse", "HEAD").stdout:gsub("%s+$", ""))
end

local function wait_for(ready, what)
  for _ = 1, 1500 do
    t.settle()
    if ready() then return end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what .. "\n" .. t.screen() .. "\n" .. t.buffer("Messages"))
end

local function shows(text)
  return t.screen():gsub("%s", ""):find(text:gsub("%s", ""), 1, true)
end

local function message(text)
  return t.buffer("Messages"):find(text, 1, true)
end

local function start(url)
  t.keys "M-x language.new RET"
  t.settle()
  t.type(url)
  t.keys "RET"
end

local source = t.root() .. "/tests/data/grammars/clojure/src/"
local upstream, rev = repo("mylang", {
  ["tree-sitter.json"] = [[{"grammars":[{"name":"mylang","file-types":["myl","Mylfile"]}]}]],
  ["src/parser.c"] = read(source .. "parser.c"):gsub("tree_sitter_clojure", "tree_sitter_mylang"),
  ["src/tree_sitter/parser.h"] = read(source .. "tree_sitter/parser.h"),
  ["src/grammar.json"] = [[{"rules":{"line_comment":{"type":"PATTERN","value":"--.*"}}}]],
})
local dir = t.lua "return ned.dirs.config" .. "/languages"
t.eq(t.lua "return ned.option.get('language.packs_dir')", "")
start(upstream)
wait_for(function() return message("Built the mylang grammar") end, "the automatic build")
assert(message("Building the mylang grammar"), "the build reused the inspected checkout")
t.eq(t.lua "return ned.buffer.current().path", dir .. "/mylang/language.toml", "manifest for review")
t.eq(t.lua "return ned.option.get('language.packs_dir')", dir)
local manifest = read(dir .. "/mylang/language.toml")
t.eq(t.lua "return ned.language.get('mylang').grammar ~= nil", true)
assert(manifest:find('rev = "' .. rev .. '"', 1, true), manifest)
assert(manifest:find('files = ["*.myl", "Mylfile"]', 1, true), manifest)
assert(manifest:find('start = "-- "', 1, true), manifest)
assert(read(dir .. "/mylang/queries/highlights.scm"):find("@keyword.control.import", 1, true))
assert(message("set `language.packs_dir` to " .. dir .. " in init.lua"))
t.open(t.file("a.myl", "x\n"))
t.settle()
t.eq(t.lua "return ned.mode.current()", "mylang")
t.open(t.file("Mylfile", "y\n"))
t.settle()
t.eq(t.lua "return ned.mode.current()", "mylang")
t.keys "M-x edit.comment_line RET"
t.settle()
t.eq(t.lua "local b = ned.buffer.current(); return b:text(0, b:len())", "-- y\n")

local other = repo("otherlang", { ["grammar.js"] = "", ["queries/highlights.scm"] = "; imported\n" })
start(other)
for _, prompt in ipairs { "Language name", "File names (globs)", "Comment start" } do
  wait_for(function() return shows(prompt) end, prompt)
  t.keys "RET"
end
wait_for(function() return t.lua "return ned.buffer.current().path" == dir .. "/otherlang/language.toml" end, "second manifest")
t.eq(read(dir .. "/otherlang/queries/highlights.scm"), "; imported\n")
t.open(t.file("b.otherlang", "z\n"))
t.settle()
t.ok(shows("Install the otherlang grammar from " .. other .. "?"), t.screen())
t.advance(500)
t.keys "M-n"
t.settle()
t.eq(t.buffer("b.otherlang"), "z\n")
t.eq(t.lua "return ned.mode.current()", "otherlang")
t.eq(t.lua "return ned.language.get('mylang') ~= nil", true)

local views = t.lua "return #ned.view.list()"
for _, entry in ipairs {
  {upstream, "The language `mylang` exists already"},
  {repo("collision", {["grammar.js"] = "", ["tree-sitter.json"] = '{"grammars":[{"name":"python"}]}'}), "The language `python` exists already"},
  {repo("mode", {["grammar.js"] = "", ["tree-sitter.json"] = '{"grammars":[{"name":"plain"}]}'}), "The mode `plain` exists already"},
  {repo("unrelated", { README = "unrelated repository" }), "Not a tree-sitter grammar"},
  {upstream .. "/missing", "Grammar clone failed:"},
  {"htps:/example.org/tree-sitter-x", "Use an HTTPS or git URL, or a local path"},
} do
  start(entry[1])
  wait_for(function() return message(entry[2]) end, entry[2])
  t.eq(t.lua "return #ned.view.list()", views, "no further question")
end

start("https://github.com/tree-sitter/tree-sitter-python.git")
wait_for(function() return shows("Python is built in: open a .py file. Make a user copy that replaces it? (y or n)") end, "built-in question")
t.keys "n"
wait_for(function() return message("Python is built in: open a .py file") end, "built-in hint")
t.eq(io.open(dir .. "/python/language.toml"), nil, "no user copy by default")

local python = "https://github.com/tree-sitter/tree-sitter-python"
t.config(([[
  ned.env.set("GIT_CONFIG_COUNT", "1")
  ned.env.set("GIT_CONFIG_KEY_0", %q)
  ned.env.set("GIT_CONFIG_VALUE_0", %q)
]]):format("url." .. upstream .. ".insteadOf", python))
local function copy_python()
  start(python)
  wait_for(function() return shows("Python is built in") end, "choice of a user copy")
  t.keys "y"
end
copy_python()
wait_for(function() return t.lua "return ned.buffer.current().path" == dir .. "/python/language.toml" end, "user copy")
assert(read(dir .. "/python/language.toml"):find('name = "mylang"', 1, true))
copy_python()
wait_for(function() return message("python exists already") end, "existing copy refused")

t.config([[ned.option.set("git.program", "missing-git-for-grammar-test")]])
start(upstream)
wait_for(function() return message("Cannot run git:") end, "missing git")
t.config([[ned.option.set("git.program", "git")]])

t.config [[
  ned.env.set("GIT_SSH_VARIANT", "ssh")
  ned.env.set("GIT_SSH_COMMAND", "echo 'Network is unreachable' >&2; echo 'transport details' >&2; exit 1; :")
]]
start("ssh://test.invalid/offline")
wait_for(function() return message("Grammar clone failed: Network is unreachable") end, "network failure")
t.ok(not message("transport details"), "only the first git error line")

t.config([[ned.env.set("GIT_SSH_COMMAND", "sleep 30; exit 1; :")]])
local function inspecting()
  return t.lua [[
    for _, job in ipairs(ned.job.list()) do
      if job.label:find("Inspecting grammar:", 1, true) then return true end
    end
    return false
  ]]
end
local function stop_clone(key)
  start("ssh://test.invalid/slow")
  wait_for(inspecting, "the clone job")
  t.advance(1000)
  t.ok(shows("Cloning and inspecting grammar") and shows(key .. " to stop") and shows("Language pack"), t.screen())
  t.keys(key)
  wait_for(function()
    return not inspecting() and not shows("Cloning and inspecting grammar") and not shows("Language pack") and shows("Cancelled")
  end, "stopped checkout")
  t.eq(io.open(dir .. "/slow/language.toml"), nil, "quit created no pack")
end

stop_clone("C-g")
t.scheme "ned-adv360"
t.open(t.file("modal.toml", ""))
t.settle()
stop_clone("ESC")
