-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: proc
-- Clippy runs build scripts and macros, so a visit triggers it only in a trusted directory.
local t = ned.test
t.scheme "ned-adv360"

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s"):format(what, t.buffer("Messages") or ""))
end

local function pause()
  for _ = 1, 15 do
    t.settle()
    t.proc.run("sleep", "0.02")
  end
end

local cargo = t.proc.script(t.file("fake-cargo", "#!/bin/sh\necho run >> runs.txt\n"))

local function crate(name)
  t.file(name .. "/.project", "")
  t.file(name .. "/Cargo.toml", '[package]\nname = "x"\nversion = "0.1.0"\n')
  local lib = t.file(name .. "/src/lib.rs", "pub fn a() {}\n")
  local other = t.file(name .. "/src/other.rs", "pub fn b() {}\n")
  local root = lib:match("^(.*)/src/lib%.rs$")
  return {
    lib = lib,
    other = other,
    root = root,
    runs = function()
      local f = io.open(root .. "/runs.txt")
      if not f then
        return 0
      end
      local text = f:read("a")
      f:close()
      return select(2, text:gsub("run", ""))
    end,
  }
end

local function said(text)
  return select(2, (t.buffer("Messages") or ""):gsub(text, ""))
end

t.lua(([[ ned.opt.lsp.checker_programs = { ["rust-clippy"] = %q }
          ned.opt.lsp.diagnostics = true ]]):format(cargo))

local clone = crate("clone")
t.open(clone.lib)
pause()
t.eq(clone.runs(), 0, "a visit builds nothing")
t.lua [[ ned.opt.lsp.diagnostics = false; ned.opt.lsp.diagnostics = true ]]
pause()
t.eq(clone.runs(), 0, "nor does turning the option on")
t.open(clone.other)
pause()
t.eq(clone.runs(), 0, "nor another file")
t.eq(said("rust%-clippy, which builds clone"), 1, "said once: " .. (t.buffer("Messages") or ""))

t.lua [[ ned.spawn(function()
  local b = ned.buffer.get("other.rs")
  b:insert(0, "// one\n")
  b:save()
end) ]]
wait_for(function() return clone.runs() == 1 end, "the save's check")
t.lua [[ ned.spawn(function()
  local b = ned.buffer.get("lib.rs")
  b:insert(0, "// two\n")
  b:save()
  _G.saved = true
end) ]]
wait_for(function() return t.lua "return _G.saved" end, "the hidden save")
pause()
t.eq(clone.runs(), 1, "hidden: its check waits")
t.open(clone.lib)
wait_for(function() return clone.runs() == 2 end, "the saved buffer's check once shown")

t.keys "M-x lsp.diagnostics_check RET"
wait_for(function() return clone.runs() == 3 end, "the explicit check")

local mine = crate("mine/tool")
t.lua(("ned.opt.project.trusted_dirs = { %q }"):format((mine.root:gsub("/tool$", ""))))
t.open(mine.lib)
wait_for(function() return mine.runs() == 1 end, "the visit's check in a trusted directory")

local asked = crate("asked")
t.file("asked/.ned/project.toml", 'name = "asked"\n')
t.open(asked.lib)
wait_for(function() return t.screen():find("Trust .ned/project.toml of asked?", 1, true) end, "the question")
t.keys "M-y"
wait_for(function() return said("Trusted the settings of asked") == 1 end, "the trusted file")
pause()
t.eq(asked.runs(), 0, "the file's trust builds nothing")
t.lua(("ned.opt.project.trusted_dirs = { %q }"):format(asked.root))
wait_for(function() return asked.runs() == 1 end, "the check once the directory is trusted")

-- Extra root markers keep server lookup pending through the trust check.
t.lua(([[
  local markers = {}
  for i = 1, 300 do
    markers[i] = "no-such-marker-" .. i
  end
  ned.lsp.register { name = "fake", modes = { "rust" }, cmd = { %q }, root_markers = markers }
  ned.lsp.enable(true)
]]):format(t.lsp.server()))
for i = 1, 4 do
  local served = crate("served" .. i)
  t.open(served.lib)
  wait_for(function() return t.lua "return ned.lsp.server(ned.buffer.current()) ~= nil" end, "the attachment")
  pause()
  t.eq(served.runs(), 0, "the server checks the file")
end
t.eq(said("rust%-clippy, which builds served"), 0, "nothing said of a served file: " .. t.buffer("Messages"))

t.lua [[ ned.lsp.register { name = "fake", modes = { "rust" }, cmd = { "ned-no-such-server" } } ]]
t.open(crate("unserved").lib)
wait_for(function() return said("rust%-clippy, which builds unserved") == 1 end, "the line without a server")
