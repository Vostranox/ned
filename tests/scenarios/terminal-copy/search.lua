-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Search into scrollback and clear the highlights when the search ends.

local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then
  print("terminal-copy/search: this build has no terminal engine")
  return
end
local name = t.lua(([[
  return ned.terminal.open {
    cmd = %s,
    name = "search",
  }:buffer().name
]]):format(t.source(t.script("echo 'old needle'; i=0; while [ $i -lt 200 ]; do echo row$i; i=$((i+1)); done; " ..
        "echo 'a needle here'; echo 'two needle needle'; printf ready; exec sleep 60",
  [==['old needle'; 0..199 | ForEach-Object { "row$_" }; 'a needle here'; 'two needle needle'; [Console]::Write('ready'); Start-Sleep 60]==]))))
t.ok(t.term.wait_screen(name, "ready", 10000), "the program printed")

local function marked()
  local by = {}
  for _, mark in ipairs(t.term.marks(name)) do
    by[mark.face] = by[mark.face] and by[mark.face] .. "|" .. mark.text or mark.text
  end
  return by
end

t.keys "C-s"
t.eq(t.lua [[ return ned.terminal.list()[1]:state() ]], "copy", "C-s is copy state")
t.eq(marked()["lazy-highlight"], nil, "no matches before a search")

t.keys "C-r n e e d l e"
local by = marked()
t.eq(by["isearch"], "needle", "the current match is in isearch")
t.eq(by["lazy-highlight"], "needle|needle", "the other matches on screen in lazy-highlight")

t.keys "C-r C-r C-r"
by = marked()
t.eq(by["isearch"], "needle", "the match far up the history is current, the view scrolled to it")
t.eq(by["lazy-highlight"], nil, "no other match on that screen")

t.keys "RET"
by = marked()
t.eq(by["isearch"], nil, "ending the search clears the current match")
t.eq(by["lazy-highlight"], nil, "and the others")
