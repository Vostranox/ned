-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Buffer handles reflect creation, renaming and deletion. Failed creation leaves no registered buffer.

local t = ned.test
t.area_keys()
local ok, err = t.config [[
  ned.mode.define_major("test-mode", { parent = "text" })
  ned.mode.define_minor("test-minor", {})
  ned.mode.define_major("broken-mode", { parent = "text", setup = function() error("the setup breaks") end })
  created = {}
  ned.on("buffer.created", function(ev) created[#created + 1] = ev.buffer.name end)
]]
t.ok(ok, err)
local file = t.file("notes.txt", "from disk\n")

t.lua [[b = ned.buffer.create{ name = "made", text = "abc", mode = "test-mode", dir = "/tmp" }]]
t.eq(t.lua "return b.name .. ' ' .. b.kind .. ' ' .. b.mode .. ' ' .. b.dir", "made scratch test-mode /tmp")
t.eq(t.lua "return created[#created]", "made", "buffer.created reaches the hooks once the buffer is set up")
t.eq(t.lua [[return ned.buffer.get("made") == b and ned.buffer.get(b.id) == b]], true)
t.eq(t.lua [[local n = 0 for _, x in ipairs(ned.buffer.list{ kind = "scratch" }) do n = n + 1 end return n]], 2)

t.eq(t.lua "return b.role .. ' ' .. b.visibility .. ' ' .. tostring(b.keep)", "scratch hidden false")
t.lua [[tool = ned.buffer.create{ name = "Notes", kind = "notes", keep = true }]]
t.eq(t.lua "return tool.role .. ' ' .. tool.kind .. ' ' .. tool.visibility .. ' ' .. tostring(tool.keep)",
  "tool notes hidden true", "a kind makes a tool's buffer, hidden as every tool's")
t.eq(t.lua [[local s = ned.buffer.create{ name = "draft", kind = "scratch" } return s.role .. " " .. s.kind]],
  "scratch scratch", "kind `scratch` makes scratch text, not a tool")
t.eq(t.lua [[return ned.buffer.create{ name = "listed draft", visibility = "listed" }.visibility]], "listed")
t.lua [[tool.name = "renamed notes"]]
t.eq(t.lua "return tool.visibility", "hidden", "a rename keeps it hidden")
t.lua [[tool.visibility = "listed"]]
t.eq(t.lua "return tool.visibility", "listed", "its own visibility")
t.lua [[tool.role = "scratch"]]
t.eq(t.lua "return tool.role", "scratch")
t.eq(t.lua [[local ok, e = pcall(function() tool.visibility = "internal" end) return e.kind]], "invalid_argument")
t.eq(t.lua [[local ok, e = pcall(function() tool.role = "internal" end) return e.kind]], "invalid_argument")
t.eq(t.lua [[local ok, e = pcall(function() tool.role = "files" end) return e.kind]], "invalid_argument")
t.eq(t.lua [[local ok, e = pcall(ned.buffer.create, { name = "x", listed = false }) return e.kind]],
  "invalid_argument", "`listed` is gone: `visibility` says it")
t.eq(t.lua "return b.modified", false, "the initial text is no change")
t.eq(t.lua "return b.version", 0)
t.eq(t.lua "return b.encoding .. ' ' .. b.eol", "utf-8 LF")
t.eq(t.lua "return b.path", nil)

t.eq(t.lua [[
  local before = #created
  local ok, e = pcall(ned.buffer.create, { name = "minor", mode = "test-minor" })
  local ok2, e2 = pcall(ned.buffer.create, { name = "broken", mode = "broken-mode" })
  return table.concat({ tostring(ok), e.kind, tostring(ok2), tostring(ned.buffer.get("minor")),
                        tostring(ned.buffer.get("broken")), tostring(#created - before) }, " ")
]], "false invalid_argument false nil nil 0")
t.eq(t.lua "return b:derived_p('text') and not b:derived_p('code')", true)
t.lua [[b.name = "renamed"]]
t.eq(t.lua "return b.name", "renamed")
t.lua [[b.read_only = true]]
t.eq(t.lua [[local done, e = pcall(b.insert, b, 0, "x") return b.read_only and e.kind]], "read_only")
t.lua [[b.read_only = false]]

t.lua [[b:minor("test-minor")]]
t.eq(t.lua "return b.minors[1]", "test-minor")
t.lua [[b:minor("test-minor", false) b:set_mode("plain")]]
t.eq(t.lua "return table.concat(b.minors, \",\") .. ' ' .. b.mode", "whitespace plain",
  "the minor went; whitespace marks scratch text, as files")
t.eq(t.lua "return b.state", "modeless")
t.lua [[b.opt.modeline.minor_modes_expanded = true]]
t.eq(t.lua "return b.opt.modeline.minor_modes_expanded", true, "buf.opt is the buffer's option scope")
t.eq(t.lua "return ned.buffer.current().opt.modeline.minor_modes_expanded", false, "other buffers keep theirs")

t.lua [[changes = 0 opts = {} handle = b:on("buffer.changed", function() changes = changes + 1 end, opts)]]
t.eq(t.lua "return opts.buffer", nil, "the caller's options stay as they were")
t.lua [[b:insert(3, "d")]]
t.eq(t.lua "return changes", 1, "a buffer-local hook hears its buffer")
t.lua [[ned.buffer.current():insert("elsewhere")]]
t.eq(t.lua "return changes", 1, "and no other")
t.lua [[handle:remove()]]

t.lua [[s = ned.buffer.current() s:insert(" more")]]
t.expect_text("scratch", "elsewhere more")
t.lua [[s:undo()]]
t.expect_text("scratch", "elsewhere")
t.lua [[s:redo()]]
t.expect_text("scratch", "elsewhere more")
t.lua [[s:undo(0)]]
t.expect_text("scratch", "elsewhere more", "undo(0) takes no step")

t.config(([[
  ned.command.define("test.visit", {
    doc = "Visit, edit, save and kill a file.",
    run = function()
      local f = ned.buffer.visit(%q)
      visited = f:text()
      f:insert(f:len(), "edited\n")
      f:save()
      saved = f.modified
      fresh = f:text_fresh(0, 4)
      killed = f:kill()
      local _, e = pcall(f.kill, f)
      killed_again = e.kind
      local again = ned.buffer.visit(%q)
      reread = again:text()
      again:kill()
      local keep = ned.buffer.create{ name = "keep" }
      keep:on("buffer.kill_query", function() return false end)
      vetoed = keep:kill()
    end,
  })
  ned.keymap.set("global", "<f5>", "test.visit")
]]):format(file, file))
t.keys "<f5>"
t.eq(t.lua "return visited", "from disk\n")
t.eq(t.lua "return saved", false, "saving clears the modified flag")
t.eq(t.lua "return fresh", "from")
t.eq(t.lua "return killed", true)
t.eq(t.lua "return killed_again", "not_found", "a killed buffer cannot be killed again")
t.eq(t.lua "return reread", "from disk\nedited\n", "the save wrote the edited text")
t.eq(t.lua "return vetoed", false, "a kill_query hook kept the buffer")
t.ok(t.lua [[return ned.buffer.get("keep") ~= nil]], "the vetoed buffer lives")
t.eq(t.lua [[return ned.buffer.get("notes.txt")]], nil)
t.eq(t.lua [[local done, e = pcall(function() return ned.buffer.current():save() end) return e.message]],
  "async call outside a task (wrap it in ned.spawn)")

t.lua [[ ned.buffer.create{ name = "first" } ned.buffer.create{ name = "second" } ]]
t.config [[
  ned.command.define("test.kill_first", {
    doc = "Kill the buffer `first`.",
    run = function() ned.buffer.get("first"):kill() end,
  })
  ned.keymap.set("global", "<f6>", "test.kill_first")
]]
t.keys "<f6>"
t.lua [[ ned.buffer.create{ name = "third" } ]]
t.eq(t.lua [[local all = ned.buffer.list() return all[#all - 1].name .. " " .. all[#all].name]],
  "second third", "the new buffer last")

t.lua [[
  local asking = ned.buffer.create{ name = "asking" }
  asking:on("buffer.kill_query", function() ned.sleep(60000) return true end)
]]
t.config [[
  ned.command.define("test.kill_asking", {
    doc = "Kill the buffer `asking`, whose kill hook waits.",
    run = function()
      local ok, e = pcall(function() return ned.buffer.get("asking"):kill() end)
      stopped = ok and "killed" or (e.kind .. " " .. e.message)
    end,
  })
  ned.keymap.set("global", "<f7>", "test.kill_asking")
]]
t.keys "<f7>"
t.interrupt()
t.settle()
t.eq(t.lua "return stopped", "quit Cancelled")
t.ok(t.lua [[return ned.buffer.get("asking") ~= nil]], "the buffer stays")
