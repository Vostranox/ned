-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Switching between file and content search preserves the query and returns to the previous results.

local t = ned.test
t.scheme "ned-adv360"
t.file(".project", "")
local main = t.file("src/main.rs", "fn main() {\n    let answer = 42;\n}\n")
t.file("main.txt", "the main answer\n")
t.file("src/deep/answer.md", "answer here\n")
t.lua [[ ned.opt.prompt.layout = "list" ]]

local function lines()
  local out = {}
  for line in t.buffer("completions"):gmatch("[^\n]+") do
    out[#out + 1] = { text = line:gsub("%s+$", "") }
  end
  for i, line in ipairs(out) do
    local after = out[i + 1]
    line.title = not line.text:find("^%d+:") and after ~= nil and after.text:find("^%d+:") ~= nil
  end
  return out
end

local function path(title)
  local name, dir = title:match("^(%S+)  (%S+/)$")
  return name and dir .. name or title
end

local function row_list()
  local out = {}
  local title
  for _, line in ipairs(lines()) do
    if line.title then
      title = path(line.text)
    else
      out[#out + 1] = title and (title .. ":" .. line.text) or path(line.text)
    end
  end
  return out
end

local function rows()
  return table.concat(row_list(), ",")
end

local function sorted(list)
  local copy = { (table.unpack or unpack)(list) }
  table.sort(copy)
  return table.concat(copy, ",")
end

local function titles()
  local out = {}
  for _, line in ipairs(lines()) do
    if line.title then
      out[#out + 1] = path(line.text)
    end
  end
  return out
end

local function select_row(prefix)
  for i, row in ipairs(row_list()) do
    if row:sub(1, #prefix) == prefix then
      for _ = 2, i do
        t.keys "<down>"
      end
      return
    end
  end
  error("no row starts with " .. prefix)
end

local function picker()
  return t.lua [[ local s = ned.picker.session() return s and s.picker ]]
end

local function where()
  return t.lua [[
    local b = ned.buffer.current()
    local at = b:line_col(ned.view.current():selections()[1].head)
    return b.name .. " " .. at.line .. ":" .. (at.col or 0)
  ]]
end

t.keys "M-s"
t.eq(picker(), "find")
t.type "main"
t.eq(rows(), "main.txt,src/main.rs", "fd: shallowest first")
t.keys "<down> RET"
t.eq(where(), "main.rs 1:0", "the file visited")

t.keys "M-s"
t.type "main"
t.keys "M-r"
t.eq(picker(), "grep", "M-r opens rg over the fd prompt")
t.ok(t.screen():find("Find file %([^\n]* › Grep"), "as its child")
t.advance(100)
t.eq(sorted(row_list()), "main.txt:1:the main answer,src/main.rs:1:fn main() {", "the input carried")
t.keys "C-g"
t.settle()
t.eq(picker(), "find", "C-g returns to the fd prompt")
t.eq(t.lua [[ return ned.picker.session().input ]], "main", "with its input")
t.eq(rows(), "main.txt,src/main.rs", "and its rows")
t.keys "M-r"
t.advance(100)
t.eq(picker(), "grep")
t.eq(sorted(titles()), "main.txt,src/main.rs", "grouped by file")
select_row("src/main.rs:")
t.keys "RET"
t.eq(where(), "main.rs 1:3", "rg: at the match")

t.open((main:gsub("main%.rs$", "deep/answer.md")))
t.keys "SPC s f"
t.type "answer"
t.eq(rows(), "answer.md", "SPC s f: the buffer's directory")
t.keys "M-."
t.eq(rows(), "src/deep/answer.md", "M-.: the project root")
t.keys "M-."
t.eq(rows(), "answer.md", "and back")
t.keys "C-g"
