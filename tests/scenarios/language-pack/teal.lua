-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- The built-in Teal pack builds its pinned grammar and uses Lua comment syntax in .tl files.

local t = ned.test
t.area_keys()

local root = t.root()
local made = t.ext("proc", "run", "sh", root .. "/tests/scenarios/language-pack/fixture.sh", root, root .. "/target/pack-scenarios")
t.eq(made.code, 0, made.stderr)
local _, url, rev = made.stdout:match("(%S+) (%S+) (%S+)")
assert(url and rev, made.stdout)

local function wait_for(ready, what)
  for _ = 1, 3000 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what)
end

local function messages(pattern)
  local n = 0
  for line in (t.buffer("Messages") or ""):gmatch("[^\n]+") do
    if line:find(pattern) then
      n = n + 1
    end
  end
  return n
end

t.config(([[
  ned.opt.language.auto_install = true
  ned.option.set("language.grammar_dir", ned.dirs.data .. "/grammars")
  ned.option.set("language.grammar_sources", { teal = { git = %q, rev = %q } })
]]):format(url, rev))
t.eq(t.lua "local l = ned.language.get('teal'); return l ~= nil and l.files[1] == '*.tl'", true, "built in")

local source = [[
local record Point
   x: number
end
-- the origin
local function origin(): Point
   return { x = 0 }
end
]]
t.open(t.file("point.tl", source))
t.settle()
t.eq(t.lua "return ned.mode.current()", "teal", "a .tl file")
wait_for(function()
  return messages("^Built the Teal grammar") + messages("^Cannot install the Teal grammar") > 0
end, "the Teal grammar")
t.eq(messages("^Built the Teal grammar"), 1, "built at the pack's pin")
t.settle()

local function face_at(text)
  return t.lua(([[
    local b = ned.buffer.current()
    local at = b:text(0, b:len()):find(%q, 1, true) - 1
    for _, h in ipairs(ned.syntax.highlights(nil, at, at + 1)) do
      if h.start <= at and at < h["end"] then return h.face end
    end
  ]]):format(text))
end
t.eq(face_at("local"), "syntax-keyword", "keyword.storage.modifier")
t.eq(face_at("record"), "syntax-keyword", "keyword.storage.type")
t.eq(face_at("origin()"), "syntax-function-name", "function")
t.eq(face_at("-- the origin"), "syntax-comment", "comment")
t.eq(face_at("0"), "syntax-number", "constant.numeric")

t.keys "M-x edit.comment_line RET"
t.settle()
t.eq(t.lua "local b = ned.buffer.current(); return b:text(0, 3)", "-- ", "a line commented with --")
