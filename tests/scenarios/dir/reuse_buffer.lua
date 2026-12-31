-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Directory visits can reuse a listing unless another window or an active edit still needs it.

local t = ned.test
t.area_keys()
t.resize(160, 30)
local dir = t.file("tree/sub/inner.txt", "i\n"):match("^(.*)/sub/inner%.txt$")
t.file("tree/sub/more.txt", "m\n")
t.file("tree/other/o.txt", "o\n")
t.file("tree/top.txt", "t\n")

local function run(command)
  t.lua(([[ ned.spawn(function() ned.command.run(%q) end) ]]):format(command))
  t.settle()
end

local function on(name)
  t.lua(([=[
    local buf = ned.buffer.current()
    for _, e in ipairs(ned.dir.entries(buf, 1, buf:line_count())) do
      if e.name == %q then ned.view.current():set_selections({ e.start + e.cols.name[1] }) end
    end
  ]=]):format(name))
end

local function listings()
  return t.lua(([[
    local base = %q
    local out = {}
    for _, b in ipairs(ned.buffer.list()) do
      if b.mode == "dir" then out[#out + 1] = (b.dir:gsub("/$", "")):sub(#base + 1) .. "/" end
    end
    table.sort(out)
    return table.concat(out, " ")
  ]]):format(dir:match("^(.*/)")))
end

local function shown()
  local from = #dir:match("^(.*/)") + 1
  return t.lua(([[ return (ned.view.current().buffer.dir:gsub("/$", "")):sub(%d) .. "/" ]]):format(from))
end

local function kill_listings()
  t.lua [[
    ned.spawn(function()
      for _, b in ipairs(ned.buffer.list()) do
        if b.mode == "dir" then b:kill() end
      end
    end)
  ]]
  t.settle()
end

local function open()
  t.lua(([[ ned.dir.open(%q) ]]):format(dir))
  t.settle()
end

t.eq(t.lua "return ned.opt.dir.reuse_buffer", false, "off by default, as Emacs has it")
open()
on "sub"
t.keys "f"
t.settle()
t.eq(shown(), "tree/sub/", "f lists the directory")
t.eq(listings(), "tree/ tree/sub/", "the listing left stays")
t.keys "^"
t.settle()
t.eq(shown(), "tree/", "^ lists the parent")
t.eq(listings(), "tree/ tree/sub/", "the parent's listing shows again, the subdirectory's stays")
kill_listings()

t.lua [[ ned.opt.dir.reuse_buffer = true ]]
open()
on "sub"
t.keys "f"
t.settle()
t.eq(listings(), "tree/sub/", "f replaces the listing")
t.keys "^"
t.settle()
t.eq(shown(), "tree/", "^ lists the parent")
t.eq(listings(), "tree/", "and replaces the subdirectory's")

t.keys "C-x 2"
t.settle()
on "other"
t.keys "f"
t.settle()
t.eq(listings(), "tree/ tree/other/", "the other window still shows the listing left")
t.keys "C-x 1"
t.settle()
kill_listings()

open()
on "other"
run "list.visit_other"
t.eq(listings(), "tree/ tree/other/", "the listing left shows in its window")
t.keys "C-x 1"
t.settle()
kill_listings()

open()
on "sub"
t.keys "f"
t.settle()
t.keys "C-x C-q"
t.settle()
on "more.txt"
t.keys "C-e X"
run "dir.up"
t.eq(shown(), "tree/", "^ lists the parent")
t.eq(listings(), "tree/ tree/sub/", "the edited listing stays")
kill_listings()

t.lua [[ ned.opt.dir.reuse_buffer = false ]]
t.scheme "ned-adv360"
t.eq(t.lua "return ned.opt.dir.reuse_buffer", false, "the Adv360 scheme does not turn it on")
t.lua [[ ned.opt.dir.reuse_buffer = true ]]
open()
on "sub"
t.keys "i"
t.settle()
t.eq(listings(), "tree/sub/", "i replaces the listing")
t.keys "h"
t.settle()
t.eq(listings(), "tree/", "h too")
