-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- Gutter marks and staged bytes follow Git's line-ending rules for the file and index.

local t = ned.test
t.scheme "ned-adv360"
local h = dofile(t.root() .. "/tests/scenarios/gutter/support/line_ends.lua")

local LF, CRLF = "\n", "\r\n"
local edits = { [3] = "three", [30] = "thirty" }

-- Size changes force Git to read the file.
local function save_typed(dir, path, bars, saved)
  h.expect_bars(dir, bars, path .. " before saving", true)
  t.keys "C-x C-s"
  local function done() return t.lua("return ned.buffer.current().modified") == false end
  h.wait_until(done)
  t.ok(done(), path .. " finished saving")
  h.same(h.read(path), saved, path .. " on disk")
end

local function case(c)
  local dir, path = h.repository("line-ends/" .. c.name, c.blob)
  for _, setting in ipairs(c.config or {}) do
    h.git(dir, "config", setting[1], setting[2])
  end
  if c.attributes then
    h.write(dir .. "/.gitattributes", c.attributes .. "\n")
  end
  h.edit(path, c.file)
  t.open(path)
  if c.typed then
    c.typed(dir, path)
  end
  h.expect_bars(dir, c.bars, c.name)
  local head = h.git(dir, "rev-parse", "HEAD:f.txt")
  h.stage(dir, c.stage, c.name)
  h.expect_bars(dir, c.staged, c.name .. " staged")
  if c.index then
    h.same(h.git(dir, "cat-file", "-p", ":f.txt"), c.index, c.name .. ": the stored form")
  end
  h.same(h.read(path), c.saved or c.file, c.name .. ": staging leaves the worktree")
  h.unstage(c.stage)
  t.eq(h.index(dir), head, c.name .. ": HEAD's blob is back in the index")
  h.expect_bars(dir, c.bars, c.name .. " unstaged")
  h.revert(c.revert, path)
  h.same(h.read(path), c.reverted, c.name .. ": the reverted hunk alone changed")
  h.expect_bars(dir, c.left, c.name .. " reverted", c.save_converts)
end

local lf = h.numbered(LF)

case {
  name = "plain",
  blob = lf,
  file = h.numbered(LF, edits),
  bars = "3 30",
  stage = 3,
  staged = "3s 30",
  index = h.numbered(LF, { [3] = "three" }),
  revert = 30,
  reverted = h.numbered(LF, { [3] = "three" }),
  left = "3",
}

local stripping = {
  { name = "autocrlf-lf", config = { { "core.autocrlf", "true" } }, ending = LF },
  { name = "autocrlf-crlf", config = { { "core.autocrlf", "true" } }, ending = CRLF },
  { name = "input-crlf", config = { { "core.autocrlf", "input" } }, ending = CRLF },
  { name = "eol-lf-crlf", attributes = "*.txt text eol=lf", ending = CRLF },
  { name = "eol-crlf-lf", attributes = "*.txt text eol=crlf", ending = LF },
}
for _, rule in ipairs(stripping) do
  case {
    name = rule.name,
    config = rule.config,
    attributes = rule.attributes,
    blob = lf,
    file = h.numbered(rule.ending, edits),
    bars = "3 30",
    stage = 3,
    staged = "3s 30",
    index = h.numbered(LF, { [3] = "three" }),
    revert = 30,
    reverted = h.numbered(rule.ending, { [3] = "three" }),
    left = "3",
  }
end

local every_staged = h.every:gsub("%d+", "%0s")
local crlf = h.numbered(CRLF, edits)
for _, rule in ipairs({
  { name = "autocrlf-off", config = { { "core.autocrlf", "false" } } },
  { name = "no-text", config = { { "core.autocrlf", "true" } }, attributes = "*.txt -text" },
}) do
  case {
    name = rule.name,
    config = rule.config,
    attributes = rule.attributes,
    blob = lf,
    file = crlf,
    bars = h.every,
    stage = 20,
    staged = every_staged,
    index = crlf,
    revert = 20,
    reverted = h.numbered(CRLF),
    left = "",
    save_converts = true,
  }
end

-- Git's automatic conversion preserves CRLF already in the index.
case {
  name = "auto-crlf-in-index",
  config = { { "core.autocrlf", "true" } },
  attributes = "*.txt text=auto",
  blob = h.numbered(CRLF),
  file = crlf,
  bars = "3 30",
  stage = 3,
  staged = "3s 30",
  index = h.numbered(CRLF, { [3] = "three" }),
  revert = 30,
  reverted = h.numbered(CRLF, { [3] = "three" }),
  left = "3",
}

case {
  name = "text-odd-crs",
  attributes = "*.txt text",
  blob = h.numbered(LF, { [5] = "li\rne", [7] = "seven\r\n" }),
  file = h.numbered(CRLF, { [3] = "three", [5] = "li\rne", [7] = "seven\r\r\n", [30] = "thirty" }),
  bars = "3 30",
  stage = 3,
  staged = "3s 30",
  index = h.numbered(LF, { [3] = "three", [5] = "li\rne", [7] = "seven\r\n" }),
  revert = 30,
  reverted = h.numbered(CRLF, { [3] = "three", [5] = "li\rne", [7] = "seven\r\r\n" }),
  left = "3",
}

-- A lone CR triggers Git's binary detection.
local odd = h.numbered(CRLF, { [3] = "three", [20] = "li\rne 20", [30] = "thirty" })
case {
  name = "auto-lone-cr-typed",
  config = { { "core.autocrlf", "true" } },
  blob = lf,
  file = crlf,
  typed = function(dir, path)
    h.expect_bars(dir, "3 30", "before typing a lone CR")
    t.lua [[ ned.buffer.current():insert({ line = 20, col = 2 }, "\r") ]]
    save_typed(dir, path, h.every, odd)
  end,
  saved = odd,
  bars = h.every,
  stage = 20,
  staged = every_staged,
  index = odd,
  revert = 20,
  reverted = h.numbered(CRLF),
  left = "",
}

case {
  name = "mixed",
  attributes = "*.txt text eol=crlf",
  blob = lf,
  file = h.numbered(CRLF, { [1] = "line 1\n", [3] = "three", [30] = "thirty" }),
  bars = "3 30",
  stage = 3,
  staged = "3s 30",
  index = h.numbered(LF, { [3] = "three" }),
  revert = 3,
  reverted = h.numbered(CRLF, { [1] = "line 1\n", [30] = "thirty" }),
  left = "30",
}

for _, rule in ipairs({
  { name = "lone-lf" },
  { name = "lone-lf-auto", config = { { "core.autocrlf", "true" } } },
}) do
  local lone = h.numbered(CRLF, { [20] = "twenty\n" })
  case {
    name = rule.name,
    config = rule.config,
    blob = h.numbered(CRLF),
    file = lone,
    bars = "20",
    stage = 20,
    staged = "20s",
    index = lone,
    revert = 20,
    reverted = h.numbered(CRLF),
    left = "",
  }
end

do
  local dir, path = h.repository("line-ends/typed-lf", h.numbered(CRLF))
  t.open(path)
  t.lua [[ ned.buffer.current():insert({ line = 20 }, "typed\n") ]]
  save_typed(dir, path, "20", h.numbered(CRLF, { [20] = "typed\r\nline 20\r\n" }))
  h.expect_bars(dir, "20", "typed-lf")
  h.stage(dir, 20, "typed-lf")
  t.eq(h.git(dir, "diff"), "", "typed-lf: nothing is left unstaged")
  t.ok(t.lua "return ned.buffer.current():text()":find("\ntyped\n", 1, true), "the buffer keeps its LF")
end

local cr = { [5] = "li\rne 5" }
local with_cr = { [3] = "three", [5] = "li\rne 5", [30] = "thirty" }
case {
  name = "stored-cr-eol-lf",
  attributes = "*.txt text eol=lf",
  blob = h.numbered(LF, cr),
  file = h.numbered(CRLF, with_cr),
  bars = "3 30",
  stage = 3,
  staged = "3s 30",
  revert = 30,
  reverted = h.numbered(CRLF, { [3] = "three", [5] = "li\rne 5" }),
  left = "3",
}
case {
  name = "stored-cr-input-both",
  config = { { "core.autocrlf", "input" } },
  blob = h.numbered(LF, cr),
  file = h.numbered(CRLF, with_cr),
  bars = h.every,
  stage = 5,
  staged = every_staged,
  revert = 5,
  reverted = h.numbered(CRLF, cr),
  left = "",
  save_converts = true,
}
case {
  name = "stored-cr-input-blob",
  config = { { "core.autocrlf", "input" } },
  blob = h.numbered(LF, cr),
  file = crlf,
  bars = "3 5 30",
  stage = 3,
  staged = "3s 5 30",
  revert = 30,
  reverted = h.numbered(CRLF, { [3] = "three" }),
  left = "3 5",
}
