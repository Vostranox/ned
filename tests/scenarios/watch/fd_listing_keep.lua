-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A released listing stays reusable until a watch reports a change or the keep timer expires.

local t = ned.test
t.scheme "ned-adv360"
t.file(".project", "")
t.file("src/main.rs", "fn main() {}\n")
local notes = t.file("notes.txt", "rs notes\n")

local function subscriptions()
  t.ok(t.ext("watch", "wait_idle"), "the hub settled")
  return t.ext("watch", "stats").subscriptions
end

-- The initial watch rescan invalidates the fresh listing. Narrowing would reuse the old entries.
local function find()
  t.keys "M-s"
  t.type "r"
  t.settle()
  t.advance(1000)
  t.ok(t.ext("watch", "wait_idle"), "the hub settled")
  t.settle()
  t.keys "BS"
  t.type "s"
  t.settle()
end

-- Settling would advance the clock past the keep timer.
local function find_and_close()
  find()
  t.keys "C-g"
end

local none = subscriptions()
find()
local listed = subscriptions()
t.ok(listed > none, "the listing watches the directory")
t.keys "C-g"
t.eq(subscriptions(), listed, "kept for a prompt that lists it again")
t.advance(59000)
t.eq(subscriptions(), listed, "still kept within files.listing_keep_ms")

find_and_close()
t.eq(subscriptions(), listed, "the prompt opened again reused the listing")
t.advance(59000)
t.eq(subscriptions(), listed, "its own close counts the time again")
t.advance(2000)
t.eq(subscriptions(), none, "60 s with no prompt: the listing goes with its watches")

find_and_close()
t.eq(subscriptions(), listed)
t.ext("watch", "inject", notes, "modified")
t.ok(t.ext("watch", "wait_idle"), "the hub took the change")
t.advance(1000)
t.eq(subscriptions(), none, "a change makes it stale: nothing could reuse it")

t.lua "ned.opt.files.listing_keep_ms = 0"
find_and_close()
t.eq(subscriptions(), none, "0 drops it when the prompt closes")
local ok = t.lua "return (pcall(function() ned.opt.files.listing_keep_ms = -1 end))"
t.eq(ok, false, "no negative time")

t.lua "ned.opt.files.listing_prewarm = false"
t.open(notes)
t.settle()
local visited = subscriptions()
t.lua "ned.opt.files.listing_prewarm = true"
t.advance(1000)
t.settle()
local prepared = subscriptions()
t.ok(prepared > visited, "enabling preparation leases the visible project")
t.keys "M-s"
t.type "notes"
t.keys "C-g"
t.eq(subscriptions(), prepared, "closing the finder keeps the visible project's lease")
t.lua [[ ned.window.current():set_buffer(ned.buffer.get("scratch")) ]]
t.settle()
t.ok(subscriptions() < prepared, "hiding the last project buffer releases its listing")
