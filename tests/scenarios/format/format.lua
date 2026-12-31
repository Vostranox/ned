-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- External formatters receive the selected range and package settings. Cancelled edits are discarded.

local t = ned.test
t.scheme "ned-adv360"

local function wait_for(ready, what)
  for _ = 1, 1000 do
    t.settle()
    local got = ready()
    if got then
      return got
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s"):format(what, t.buffer("Messages") or ""))
end

local function read(path)
  local f = io.open(path)
  if not f then
    return ""
  end
  local text = f:read("a")
  f:close()
  return text
end

local log = t.file("clang-format.log", "")
local fake = t.file("bin/clang-format", ([[#!/bin/sh
printf '%%s\n' "$*" >> %q
sed -e 's/x=1/x = 1/'
]]):format(log))
t.proc.script(fake)
local bin = fake:match("^(.*)/clang%-format$")
t.lua(([[ ned.opt.env.path_prepend = { %q } ]]):format(bin))
local file = t.file("fmt/a.cpp", "int main() {\n  int x=1;\n  return x;\n}\n")
t.open(file)
local after_return = t.buffer("a.cpp"):find("return", 1, true) - 1 + #"return"
t.lua(("ned.view.current():set_selections({ %d })"):format(after_return))
local before = t.lua "return ned.view.current():selections()[1].head"

t.lua [[ ned.spawn(function() ned.command.run("format.buffer") end) ]]
wait_for(function() return t.buffer("a.cpp"):find("x = 1", 1, true) end, "the formatted text")
t.expect_text("a.cpp", "int main() {\n  int x = 1;\n  return x;\n}\n")
local args = read(log)
t.ok(args:find("-style=file", 1, true), args)
t.ok(not args:find("-fallback-style=none", 1, true), args)
t.ok(args:find("--assume-filename=" .. file, 1, true), args)
t.eq(t.lua "return ned.view.current():selections()[1].head", before + 2, "point kept, after the inserted blanks")

t.open(t.file("fmt/utf.cpp", "éx=1;\n"))
t.lua [[
    ned.view.current():set_selections({{head=2,mark=0}}, {region="active"})
    ned.spawn(function() ned.command.run("format.region") end)
]]
wait_for(function() return read(log):find("--length=2", 1, true) end, "a UTF-8 region")
wait_for(function() return t.buffer("utf.cpp"):find("x = 1",1,true) end, "the region formatter")
t.open(t.file("fmt/multi.cpp", "a;\nx=1;\nb;\ny=2;\n"))
t.lua [[
    ned.view.current():set_selections({{head=0}, {mark=3,head=7}, {mark=11,head=15}}, {region="active"})
    ned.spawn(function() ned.command.run("format.region") end)
]]
wait_for(function() return t.buffer("multi.cpp"):find("x = 1",1,true) end, "two regions")
t.ok(read(log):find("--offset=3 --length=4 --offset=11 --length=4", 1, true), read(log))
t.open(file)

-- Hold the formatter past the input gate, quit, then let it return an edit.
local ready = log .. ".ready"
local release = log .. ".release"
local slow = t.file("bin/held-format", ([[#!/bin/sh
cat >/dev/null
echo ready > %q
while [ ! -f %q ]; do sleep 0.02; done
printf 'late edit\n'
]]):format(ready, release))
t.proc.script(slow)
t.lua(("ned.opt.format.clang_format_program = %q"):format(slow))
local kept = t.buffer("a.cpp")
t.keys "M-x format.buffer RET"
wait_for(function() return read(ready) ~= "" end, "the formatter reading its input")
t.advance(500)
t.ok((t.buffer("Messages") or ""):find(slow, 1, true), "the configured formatter is named")
t.ok(t.screen():find("Formatting a.cpp", 1, true), "format activity survives the input gate")
t.keys "C-g"
local gate = assert(io.open(release, "w"))
gate:close()
wait_for(function() return #t.proc.jobs() == 0 end, "the formatter's exit")
t.eq(t.buffer("a.cpp"), kept, "quit discards the held formatter's edit")

t.lua [[ ned.opt.format.clang_format_program = "ned-test-no-such-clang-format" ]]
t.lua [[ ned.spawn(function() ned.command.run("format.buffer") end) ]]
wait_for(function()
  return (t.buffer("Messages") or ""):find(
    "The formatter ned-test-no-such-clang-format is not installed (format.clang_format_program)",
    1,
    true
  )
end, "the error")

local rustfmt_log = t.file("rustfmt.log", "")
local rustfmt = t.file("bin/rustfmt", ([[#!/bin/sh
printf '%%s\n' "$*" >> %q
sed 's/(){}/() {}/'
]]):format(rustfmt_log))
t.proc.script(rustfmt)
t.file("crate/Cargo.toml", '[package]\nname = "old"\nedition = "2018"\n')
t.file("crate/rustfmt.toml", 'edition = "2024"\n')
t.open(t.file("crate/src/lib.rs", "pub fn f() {}\n"))
t.lua [[ ned.spawn(function() ned.command.run("format.buffer") end) ]]
wait_for(function() return read(rustfmt_log) ~= "" end, "rustfmt")
t.ok(read(rustfmt_log):find("--emit=stdout --edition=2018", 1, true), read(rustfmt_log))

local ok, err = t.config(read(t.root() .. "/examples/settings/formatting.lua"))
t.ok(ok, err)
local doc = t.lua [[ return ned.command.describe("format.prefer_external").doc ]]
t.ok(doc:find("external formatter", 1, true) and doc:find("whole buffer", 1, true), doc)
local region = t.lua [[ return ned.command.describe("format.region").doc ]]
t.ok(region:find("format.prefer_external", 1, true), region)
t.open(t.file("crate/src/pair.rs", "fn f(){}\nfn g(){}\n"))
t.lua [[ ned.view.current():set_selections({ { head = 8, mark = 0 } }, { region = "active" }) ]]
t.keys "M-x format.prefer_external RET"
wait_for(function() return (t.echo() or ""):find("formats the whole buffer", 1, true) end, "rustfmt")
t.expect_text("pair.rs", "fn f() {}\nfn g() {}\n")
