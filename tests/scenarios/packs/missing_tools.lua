-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- Only an explicit install reports a missing program.
local t = ned.test
t.area_keys()
local root = t.root()
local made = t.proc.run("sh", root .. "/tests/scenarios/packs/fixture.sh",
  root, root .. "/target/pack-scenarios", "batch")
t.eq(made.code, 0, made.stderr)
local url, rev = made.stdout:match("batch (%S+) (%S+)")
assert(t.config(([[
  ned.opt.language.grammar_dir = ned.dirs.data .. "/grammars"
  ned.opt.language.grammar_sources = {
    clojure = { git = "file:///local/clojure" },
    batch = { git = %q, rev = %q },
  }
  ned.opt.git.program = "missing-git-for-test"
]]):format(url, rev)))

local function check(path, language, display, program)
  t.open(t.file(path, "a\n"))
  t.settle()
  t.ok(not t.screen():find("Install the " .. display, 1, true), t.screen())
  local failure = "Cannot install the " .. display .. " grammar"
  t.ok(not (t.buffer("Messages") or ""):find(failure, 1, true), "quiet on opening " .. path)
  t.keys("M-x language.install RET " .. language .. " RET")
  t.settle()
  local messages = t.buffer("Messages") or ""
  t.ok(messages:find(failure, 1, true) and messages:find(program, 1, true), messages)
  t.ok(not messages:find("Fetching and building", 1, true), messages)
end

check("a.clj", "clojure", "Clojure", "missing-git-for-test")
t.lua [[
  ned.opt.git.program = "git"
  ned.opt.language.cc_program = "missing-cc-for-test"
]]
check("b.bat", "batch", "Batch", "missing-cc-for-test")

-- Repair the compiler without changing the mode or visiting another file.
t.lua "ned.opt.language.cc_program = 'cc'"
t.settle()
t.ok(t.screen():find("Install the Batch grammar", 1, true), t.screen())
t.lua "ned.opt.language.auto_install = true"
for _ = 1, 1500 do
  t.settle()
  t.ok(not t.screen():find("Install the Batch grammar", 1, true), t.screen())
  if t.lua "return ned.language.get('batch').grammar ~= nil" then break end
  t.proc.run("sleep", "0.02")
end
t.ok(t.lua "return ned.language.get('batch').grammar ~= nil", t.buffer("Messages"))
