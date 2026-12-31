-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The caller's cancellation grace runs out while the target has the edits.

local t = ned.test
t.area_keys()
t.config [[
  commits = 0
  ned.list.define("wgrep", {
    editable = {
      policy = "commit",
      commit = function(edits)
        commits = commits + 1
        ned.sleep(5000)
        applied = edits[1].new
        return { applied = #edits }
      end,
    },
  })
  ned.command.define("test.commit_and_go", { doc = "Test.", run = function()
    asked = ned.spawn(function() ned.command.run "list.edit_commit" end)
    pcall(asked.await, asked)
  end })
  local buf = ned.list.create { name = "wgrep", mode = "wgrep", text = "alpha\nbeta\n" }
  ned.list.items(buf):set { { line = 1, field = 0 }, { line = 2, field = 0 } }
  ned.list.show(buf, "here")
]]
t.keys "M-a"
t.type "x"
t.lua [[ ned.spawn(function() ned.command.run "test.commit_and_go" end) ]]
t.eq(t.lua "return commits", 1)
t.lua "asked:cancel()"
t.advance(3000)
t.ok(t.lua "return asked.done and not applied", "the wait ended before the commit")
t.type "late"
t.expect_echo "A commit or an abort of this list is under way"
t.keys "C-c C-c"
t.expect_echo "A commit or an abort of this list is under way"
t.advance(2000)
t.expect_echo "Applied 1 edits"
t.eq(t.lua "return commits", 1)
t.eq(t.lua "return applied", "xalpha")
t.eq(t.lua "return ned.buffer.current().read_only", true)
t.expect_text("wgrep", "xalpha\nbeta\n")
