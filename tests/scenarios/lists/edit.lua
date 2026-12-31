-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Editable lists apply fields live or on commit and restore their original contents on abort.

local t = ned.test
t.area_keys()
t.config [[
  committed, lives = nil, {}
  ned.list.define("wgrep", {
    editable = {
      policy = "commit",
      commit = function(edits)
        committed = edits
        return { applied = #edits }
      end,
    },
  })
  ned.list.define("occur", {
    editable = {
      policy = "live",
      live = function(edit) lives[#lives + 1] = edit.old .. " -> " .. edit.new end,
    },
  })
  function list(name, mode)
    local buf = ned.list.create { name = name, mode = mode, text = "alpha\nbeta\n" }
    ned.list.items(buf):set {
      { line = 1, field = 0, data = "a.rs:1" },
      { line = 2, field = 0, data = "a.rs:2" },
    }
    ned.list.show(buf, "here")
    return buf
  end
]]

t.lua 'list("wgrep", "wgrep")'
t.keys ", M-a"
t.expect_echo "Editing the list: C-c C-c commits, C-c C-k aborts"
t.type "x,"
t.expect_text("wgrep", "alpha\nx,beta\n")
t.lua [[
  ned.opt.server.persistent = false
  ned.keymap.set("global", "<f5>", "window.kill_buffer_and_window")
  ned.keymap.set("global", "<f6>", "window.quit")
  ned.keymap.set("global", "<f7>", "server.restart")
]]
t.keys "<f6>"
t.settle()
t.keys "<f7>"
t.settle()
t.expect_messages "Commit or abort the edits in wgrep before restarting"
t.expect_text("wgrep", "alpha\nx,beta\n")
t.lua [[ ned.list.show(ned.buffer.get("wgrep"), "here") ]]
for _, keys in ipairs { "<f5>", "C-x C-c" } do
  t.keys(keys)
  t.settle()
  t.ok(t.screen():find("Discard 1 unwritten edit in wgrep?", 1, true), t.screen())
  t.keys "n"
  t.settle()
  t.expect_text("wgrep", "alpha\nx,beta\n")
end
t.keys "C-c C-c"
t.expect_echo "Applied 1 edits"
t.eq(t.lua "return #committed", 1)
t.eq(t.lua "return committed[1].old .. ' -> ' .. committed[1].new", "beta -> x,beta")
t.eq(t.lua "return committed[1].item.data", "a.rs:2", "the edit names its item")

t.keys "M-a"
t.type "zz"
t.expect_text("wgrep", "alpha\nx,zzbeta\n")
t.keys "C-c C-k"
t.expect_echo "Edits abandoned"
t.expect_text("wgrep", "alpha\nx,beta\n")

t.lua 'list("occur", "occur")'
t.keys "M-a"
t.type "!"
t.settle()
t.eq(t.lua "return lives[1]", "alpha -> !alpha")
t.type "?"
t.settle()
t.eq(t.lua "return lives[2]", "!alpha -> !?alpha")
t.keys "C-x C-s"
t.expect_echo "Applied 1 edits"
t.keys ","
t.expect_text("occur", "!?alpha\nbeta\n", "after the session, `,` moves again")
