-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

-- Staging preserves a copy of edits that Git filters remove from the stored text.
local t = ned.test
local s = dofile(t.root() .. "/tests/data/git/staging.lua")
local g, side, copy = s.g, s.side, s.copy
local kept = "Not staged: your text is in " .. copy
t.lua [[ ned.opt.server.persistent = false ]]
t.lua(("ned.opt.project.trusted_dirs = { %q }"):format(g.dir))

local function run(command, arg)
  t.lua(("ned.spawn(function() ned.command.run(%q, { %s }) end)"):format(command, arg and ("%q"):format(arg) or ""))
  t.settle()
end

local function messages(text)
  return (t.buffer "Messages"):find(text, 1, true)
end

local function refuse(line)
  t.git.lock(g.dir)
  s.says("index.lock", function() s.insert(line) end)
  t.git.unlock(g.dir)
  t.eq(t.buffer(copy), t.buffer(side), "the copy of the refused text")
  return t.buffer(side)
end

s.compare()
local text = refuse "refused"
t.lua(([[
  local b = ned.buffer.get(%q)
  b:replace(0, b:len(), "something else\n")
  ned.window.list()[2]:split("below"):set_buffer(b)
]]):format(copy))
s.select(copy)
local saved = g.dir .. "/saved.txt"
run("file.write", saved)
t.eq(t.buffer "saved.txt", "something else\n")
run "server.restart"
t.ok(messages "Save or close untitled documents before restarting", "a restart finds the text")
t.eq(t.buffer(copy), text, "a fresh copy")
s.select "saved.txt"
t.lua(("ned.window.current():set_buffer(ned.buffer.get(%q))"):format(copy))
run("file.write", g.dir .. "/unchanged.txt")
t.eq(t.buffer "unchanged.txt", text)
t.eq(t.buffer(copy), nil)
s.select "a.txt"
s.says(kept, function() run "compare.end" end)
t.eq(t.buffer(side), nil)
t.eq(t.buffer(copy), text, "the refused text is kept")
t.eq(t.buffer "saved.txt", "something else\n", "the user's file stays")
t.eq(t.buffer "unchanged.txt", text, "the second file stays")
s.kill(copy)
s.kill "saved.txt"
s.kill "unchanged.txt"
t.open(g.dir .. "/a.txt")
g.command "window.delete_others"

s.compare()
text = refuse "refused"
t.lua(([[
  local b = ned.buffer.get(%q)
  ned.spawn(function()
    b:replace(0, b:len(), "changed\n")
    ned.command.run("compare.end")
  end)
]]):format(copy))
t.settle()
t.eq(t.buffer(copy), "changed\n", "the user's copy")
t.eq(t.buffer(copy .. "<2>"), text, "the refused text is kept")
s.kill(copy)
s.kill(copy .. "<2>")

s.compare()
s.select(side)
local file = g.dir .. "/side.txt"
run("file.write", file)
t.ok(messages(side .. " cannot become a file. Copy the selection with edit.copy_region"), t.buffer "Messages")
t.eq(io.open(file), nil, "no file is written")
s.insert "still staged"
text = t.buffer(side)
t.ok(text, "the side is as it was")
g.wait(function() return s.staged() == text end, "its edits are staged")
s.quiet()

local refused = refuse "refused"
s.insert("mine", copy)
s.quiet()
t.eq(s.staged(), text, "editing the copy stages nothing")
s.insert "retry"
text = "retry\n" .. refused
g.wait(function() return s.staged() == text end, "the retry stages both edits to the side")
s.quiet()
t.eq(t.buffer(copy), "mine\n" .. refused, "the user's copy stays")
s.kill(copy)

assert(io.open(g.dir .. "/.git/info/attributes", "w")):write("a.txt filter=drop\n"):close()
g.git("config", "filter.drop.clean", "sed /secret/d")
local filtered = "A Git filter changed a.txt on the way into the index"
s.says(filtered, function() s.insert "a secret" end)
t.eq(s.staged(), text, "the filter's text")
t.eq(t.buffer(copy), "a secret\n" .. text, "the exact text")
t.eq(s.get(side, "modified"), true, "the side is not staged as it is")
run "compare.end"
s.quiet()
t.eq(t.buffer(copy), "a secret\n" .. text, "the copy stays after the end")
s.kill(copy)

s.compare()
t.git.lock(g.dir)
s.insert "a second secret"
t.ok(t.git.busy(10000), "the write waits for the index")
s.says(filtered, function()
  -- Settling would exhaust Git's five-second lock timeout.
  t.lua [[ ned.spawn(function() ned.command.run("compare.end") end) ]]
  t.git.unlock(g.dir)
end)
s.quiet()
t.eq(s.staged(), text)
t.eq(t.buffer(copy), "a second secret\n" .. text, "the copy stays")
s.kill(copy)

assert(io.open(g.dir .. "/.git/info/attributes", "w")):write("a.txt text\n"):close()
s.compare()
s.insert "ends in CR LF\r"
g.wait(function() return s.staged() == "ends in CR LF\n" .. text end, "the edit is staged")
s.quiet()
t.eq(t.buffer(copy), nil, "no copy")
run "compare.end"

-- A checkout filter could undo the change, but the submitted text is absent from the stored object.
assert(io.open(g.dir .. "/.git/info/attributes", "w")):write("a.txt filter=swap\n"):close()
g.git("config", "filter.swap.clean", "tr xy yx")
g.git("config", "filter.swap.smudge", "tr xy yx")
s.compare()
s.says(filtered, function() s.insert "xxyy" end)
t.eq(s.staged():sub(1, 5), "yyxx\n", "the stored object")
t.eq(t.buffer(copy), t.buffer(side), "keep exactly what was submitted")
t.eq(s.get(side, "modified"), true)
run "compare.end"
s.quiet()
s.kill(copy)

assert(io.open(g.dir .. "/.git/info/attributes", "w")):write("a.txt ident\n"):close()
s.compare()
s.says(filtered, function() s.insert "$Id: my words $" end)
t.ok(t.buffer(copy):find("$Id: my words $", 1, true), "the exact text")
run "compare.end"
s.quiet()
s.kill(copy)
assert(io.open(g.dir .. "/.git/info/attributes", "w")):write("a.txt text\n"):close()
s.compare()

run "editor.exit"
t.ok(t.screen():find("Really exit", 1, true), t.screen())
t.git.lock(g.dir)
s.insert "while ned asks"
t.ok(t.git.busy(10000), "the write waits for the index")
text = t.buffer(side)
t.lua [[ ned.on("exit", function() left = true end) ]]
s.says("index.lock", function()
  t.keys "y"
  t.settle()
  t.eq(t.lua "return left", nil, "ned stays")
  t.eq(messages "Text changed while ned asked", nil, "no extra exit notice")
  t.eq(t.buffer(copy), text)
end)
t.git.unlock(g.dir)
s.quiet()

t.ok(t.screen():find("Save file " .. copy .. "?", 1, true), t.screen())
t.keys "y"
t.settle()
t.ok(t.screen():find("Write file", 1, true), t.screen())
t.type "kept.txt"
t.keys "RET"
t.settle()
t.eq(t.buffer "kept.txt", text, "the file holds the unconfirmed edit")
t.ok(t.screen():find("Really exit", 1, true), t.screen())
t.keys "y"
t.settle()
t.eq(t.lua "return left", true, "ned leaves")
