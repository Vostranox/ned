-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- Search flags select built-in or external tools. Pivots and exports keep the search roots.

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.prompt.layout = "list" ]]
t.resize(120, 50)
t.config [[
  ned.keymap.set("prompt", "M-o", "prompt.pivot_dirs")
  ned.keymap.set("prompt", "M-z", { cmd = "prompt.pivot", args = { "dir.zoxide" } })
]]
t.file(".project", "")
t.file("init.lua", "local foo = 1\nlocal bar = foo\nreturn bar\n")
t.file("a/one.lua", "-- foo in a\n")
t.file("a/sub/deep.lua", "-- foo deep\n")
t.file("b/two.lua", "-- foo in b\n")
t.file("b/x.txt", "nothing\n")
t.file("src,test/comma.rs", "")
t.file("a/other-comma.rs", "")
t.file("notes.md", "./a is not a scope\n")
if not t.windows then
  t.file("a/break\nhere.rs", "one file\n")
end
t.open(t.file("a/here.txt", "here\n"))

local function rows()
  local out = {}
  for line in (t.buffer("completions") or ""):gmatch("[^\n]+") do
    local row = line:gsub("%s+$", "")
    local name, dir = row:match("^(%S+)  (%S+/)$")
    out[#out + 1] = name and dir .. name or row
  end
  table.sort(out)
  return table.concat(out, ",")
end

local function prompt_line()
  return t.lua [[ return ned.buffer.current():text() ]]
end

local function search(keys, input)
  t.keys(keys)
  t.settle()
  t.type(input)
  t.advance(300)
  t.settle()
  t.proc.wait_idle(5000)
  t.settle()
end

search("M-s", "")
t.ok(prompt_line():find("^Find file %(Project project%): "), "the root: Project NAME, " .. prompt_line())
t.ok(not prompt_line():find("from", 1, true), "no · from part")
t.keys "M-."
t.settle()
t.ok(prompt_line():find("^Find file %(…/project/a%): "), "M-. to the buffer's directory: " .. prompt_line())
t.keys "C-g"
t.settle()

search("M-s", "*.lua -g")
t.eq(rows(), "a/one.lua,a/sub/deep.lua,b/two.lua,init.lua", "-g: the words are globs")
t.keys "C-g"
search("M-s", "lua -d 1")
t.eq(rows(), "init.lua", "-d 1: the top level only")
t.keys "C-g"
search("M-s", "lua -E sub")
t.eq(rows(), "a/one.lua,b/two.lua,init.lua", "-E sub leaves the directory out")
t.keys "C-g"
search("M-s", "LUA -i")
t.eq(rows(), "a/one.lua,a/sub/deep.lua,b/two.lua,init.lua", "-i: case folded")
t.keys "C-g"
search("M-s", "Lua -s")
t.eq(rows(), "", "-s: case matters")
t.keys "C-g"

search("M-s", "./a")
t.eq(rows(), "", "./a is a word of the query, no scope")
t.keys "C-g"

for _, query in ipairs { { "M-s", "lua -e" }, { "M-r", "foo --type" } } do
  search(query[1], query[2])
  t.ok(rows():find("^error:") and not rows():find("init.lua", 1, true), rows())
  t.keys "C-g"
end

-- macOS ships neither fd nor rg.
local rg, fd = t.optional "rg", t.optional "fd"
if rg then
  search("M-r", "foo -C 2")
  t.ok(rows():find(",3-return bar", 1, true), "-C 2: the real rg's context lines: " .. rows())
  t.ok(rows():find(",1:local foo = 1,", 1, true), "and its hits, by file: " .. rows())
  t.keys "C-g"
end
if fd then
  search("M-s", "x --changed-within 1d")
  t.eq(rows(), "a/here.txt,b/x.txt", "--changed-within: the real fd")
  t.keys "C-g"
end
if not t.windows then
  search("C-x C-f", "break")
  t.ok(rows():find("break?here.rs", 1, true), "file completion: " .. rows())
  t.keys "C-g"
  for _, keys in ipairs { "M-t", "M-s" } do
    search(keys, "break")
    t.eq(rows(), "a/break?here.rs", "one project file")
    t.keys "C-g"
  end
  if fd then
    search("M-s", "break --changed-within 1d")
    t.eq(rows(), "a/break?here.rs", "one file from fd")
    t.keys "RET"
    t.settle()
    t.eq(t.lua [[ return ned.buffer.current():text() ]], "one file\n", "the original name opens")
    t.lua [[ ned.window.current():set_buffer(ned.buffer.get("here.txt")) ]]
  end
end
if rg then
  search("M-r", "foo -w -l")
  t.eq(rows(), "a/one.lua,a/sub/deep.lua,b/two.lua,init.lua", "-w -l: the real rg's files")
  t.keys "C-g"
  search("M-r", "foo -c")
  t.eq(rows(), "a/one.lua:1,a/sub/deep.lua:1,b/two.lua:1,init.lua:2", "-c: the files and their counts")
  t.keys "C-g"
  search("M-r", "local bar -F -C 0")
  t.ok(rows():find("2:local bar = foo", 1, true), "-F: the line with both words: " .. rows())
  t.ok(not rows():find("local foo", 1, true) and not rows():find("return bar", 1, true), "only it: " .. rows())
  t.keys "C-g"
  t.file(".ignore", "skip.txt\n")
  t.file("skip.txt", "private phrase\n")
  t.file("words.txt", "alpha beta\nbeta alpha\n alphabeta\nprivate phrase\n")
  search("M-r", "alpha beta -w -F")
  t.ok(rows():find("1:alpha beta", 1, true) and rows():find("2:beta alpha", 1, true)
    and not rows():find("alphabeta", 1, true), rows())
  t.keys "C-g"
  for _, flag in ipairs { "--no-ignore-vcs", "--no-require-git" } do
    search("M-r", "private " .. flag)
    t.ok(rows():find("words.txt", 1, true) and not rows():find("skip.txt", 1, true), rows())
    t.keys "C-g"
  end
end

local empty = t.file("nobin/keep", ""):match("^(.*)/[^/]*$")
t.lua(string.format([[ ned.env.set("PATH", %q) ]], empty))
t.file("a/.ignore", "ignored.txt\n")
t.file("a/ignored.txt", "unsaved hidden\n")
t.lua [[ ned.buffer.current():insert(0, "unsaved visible\n") ]]
search("M-r", "unsaved -I")
t.ok(rows():find("unsaved visible", 1, true) and not rows():find("unsaved hidden", 1, true), rows())
t.keys "C-g"
search("M-r", "foo -C 2")
t.ok(rows():find("^error: rg: the program could not start"), "rg missing: " .. rows())
t.keys "C-g"
search("M-s", "x --changed-within 1d")
t.ok(rows():find("^error: fd: the program could not start"), "fd missing: " .. rows())
t.keys "C-g"
t.lua [[ ned.env.unset("PATH") ]]

search("M-s", "lua")
t.keys "M-o"
t.settle()
local root = t.file("keep", ""):match("^(.*)/[^/]*$")
t.type(root .. "/a," .. root .. "/b")
t.keys "RET"
t.settle()
t.advance(300)
t.settle()
t.ok(prompt_line():find("^Find file %(…/project/a, …/project/b%): lua"), "both directories named: " .. prompt_line())
t.eq(rows(), "a/one.lua,a/sub/deep.lua,b/two.lua", "hits from both")
t.keys "C-g"
-- The comma inside the selected directory is part of its name.
t.open(root .. "/notes.md")
for _, insert in ipairs { false, true } do
  search("M-s", "comma")
  t.keys "M-o"
  t.settle()
  t.lua [[
    local b = ned.buffer.current()
    b:delete(b:len() - #ned.picker.session().input, b:len())
  ]]
  t.type "src"
  t.settle()
  if insert then
    t.keys "TAB"
    t.settle()
    t.eq(t.lua("return ned.picker.session().input"), "src,test/")
  end
  t.keys "RET"
  t.settle()
  t.advance(300)
  t.settle()
  t.eq(rows(), "comma.rs", "one completed directory")
  t.keys "C-g"
end
if not rg then
  print("complete/search: no rg here")
  return
end
search("M-r", "foo")
t.keys "M-o"
t.settle()
t.type(root .. "/a, " .. root .. "/b")
t.keys "RET"
t.settle()
t.advance(300)
t.settle()
t.ok(rows():find("1:-- foo in a", 1, true) and rows():find("1:-- foo in b", 1, true), "rg too: " .. rows())
t.ok(not rows():find("init.lua", 1, true), "and nothing else: " .. rows())
t.keys "M-a"
t.settle()
local exported = t.lua [[ return ned.buffer.current():text() ]]
t.ok(exported:find("a/one.lua:1:-- foo in a", 1, true) and exported:find("b/two.lua:1:-- foo in b", 1, true),
  "both hits exported as they read: " .. exported)
t.ok(not exported:find("lua:1:a/", 1, true) and not exported:find("lua:1:b/", 1, true), "none garbled: " .. exported)
t.ok(exported:find('^grep "foo" in [^\n]*/a, [^\n]*/b   3 matches in 3 files\n'), "both named: " .. exported)
t.keys "g"
t.settle()
t.proc.wait_idle(5000)
t.settle()
local again = t.lua [[ return ned.buffer.current():text() ]]
t.ok(again:find('^grep "foo" in [^\n]*/a, [^\n]*/b   3 matches in 3 files\n'), "a and b again: " .. again)
t.ok(not again:find("init.lua", 1, true), "and nothing else: " .. again)

local function refresh()
  t.keys "g"
  t.settle()
  t.proc.wait_idle(5000)
  t.settle()
  return t.lua [[ return ned.buffer.current():text() ]]
end
assert(os.rename(root .. "/b", root .. "/away-b"))
local partial = refresh()
t.ok(partial:find("2 matches in 2 files (incomplete)", 1, true), partial)
t.ok(partial:find("foo in a", 1, true) and not partial:find("foo in b", 1, true), partial)
assert(os.rename(root .. "/a", root .. "/away-a"))
local failed = refresh()
t.ok(failed:find("Search failed", 1, true) and failed:find("foo in a", 1, true), failed)
assert(os.rename(root .. "/away-a", root .. "/a"))
assert(os.rename(root .. "/away-b", root .. "/b"))

t.lua [[ ned.window.current():set_buffer(ned.buffer.get("here.txt")) ]]
search("M-s", "lua")
t.keys "M-o"
t.settle()
t.type(root .. "/b," .. root .. "/a/su")
t.settle()
t.keys "TAB"
t.settle()
t.ok(prompt_line():find(root .. "/b," .. root .. "/a/sub/", 1, true), "the second completes: " .. prompt_line())
t.keys "RET"
t.settle()
t.advance(300)
t.settle()
t.eq(rows(), "a/sub/deep.lua,b/two.lua", "hits from both")
t.keys "C-g"
