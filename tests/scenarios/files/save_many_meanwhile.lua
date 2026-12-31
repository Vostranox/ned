-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: watch

-- A batch save cannot overwrite a file that changed while an earlier save was pending.

local t = ned.test
t.scheme "ned-adv360"
local dir = t.file(".project", ""):match("^(.*)/%.project$")
local ok, why = t.config [[
  -- The first save of a round waits until the watch has reported another writer's change of the other file.
  ned.on("buffer.pre_save", function(ev)
    if not round then return end
    local other = round[ev.buffer.name]
    round = nil
    ned.fs.write(other.path, "theirs\n")
    for _ = 1, 500 do
      if table.concat(other.minors, " "):find("changed-on-disk", 1, true) then return end
      ned.sleep(10)
    end
  end)
  ned.picker.define {
    name = "grep", prompt = "Matches: ", sort = "store",
    source = ned.source.static {
      name = "grep", category = "location",
      items = { { text = "a.txt:1:one" }, { text = "b.txt:1:one" } },
    },
  }
  ned.command.define("test.grep", {
    doc = "List the matches.",
    run = function() ned.picker.open("grep") end,
  })
  ned.keymap.set("global", "<f5>", "test.grep")
]]
t.ok(ok, why)

local function disk(name)
  local file = assert(io.open(dir .. "/" .. name, "rb"))
  local text = file:read("a")
  file:close()
  return text
end

local function settle()
  t.settle()
  t.ok(t.ext("watch", "wait_idle"), "the watch settled")
  t.settle()
end

local function round(what, edited, decide)
  for _, name in ipairs { "a.txt", "b.txt" } do
    t.open(t.file(name, "one\n"))
  end
  settle()
  t.lua [[
    round = { ["a.txt"] = ned.buffer.get("b.txt"), ["b.txt"] = ned.buffer.get("a.txt") }
  ]]
  decide()
  settle()
  t.eq(t.lua "return round == nil", true, what .. ": a save ran")
  local saved, kept = "a.txt", "b.txt"
  if disk(saved) ~= edited then saved, kept = kept, saved end
  t.eq(disk(saved), edited, what .. ": the first file is saved")
  t.eq(disk(kept), "theirs\n", what .. ": the other writer's text stays")
  t.expect_text(kept, edited)
  t.ok(t.lua(("return table.concat(ned.buffer.get(%q).minors, ' ')"):format(kept)):find("changed-on-disk", 1, true),
    what .. ": the banner shows")
  t.ok(t.buffer("Messages"):find(kept .. " changed on disk", 1, true), what .. ": " .. t.buffer("Messages"))
  t.lua(("ned.spawn(function() pcall(function() ned.buffer.get(%q):save() end) end)"):format(kept))
  settle()
  t.eq(disk(kept), "theirs\n", what .. ": a retry keeps the change")
  t.lua [[
    ned.spawn(function()
      for _, name in ipairs { "a.txt", "b.txt" } do ned.buffer.get(name):kill() end
    end)
  ]]
  settle()
end

local function edit_both()
  t.lua [[ for _, name in ipairs { "a.txt", "b.txt" } do ned.buffer.get(name):insert(0, "x") end ]]
end

round("save the rest", "xone\n", function()
  edit_both()
  t.keys "C-x s"
  t.settle()
  t.keys "!"
end)

round("the buffer list", "xone\n", function()
  edit_both()
  t.keys "C-x C-b"
  t.settle()
  for _, name in ipairs { "a.txt", "b.txt" } do
    t.lua(([[
      local b = ned.buffer.current()
      ned.view.current():set_selections({ assert(b:text():find(%q, 1, true)) - 1 })
    ]]):format(name))
    t.keys "s"
  end
  t.keys "x"
end)

local function type_at(at)
  t.lua(([[
    local text = ned.buffer.current():text()
    ned.view.current():set_selections({ %s })
  ]]):format(at))
  t.keys "t"
  t.type "x"
  t.keys "ESC"
end

local function commit_matches()
  t.keys "<f5>"
  t.settle()
  t.keys "M-a"
  t.settle()
  t.keys "M-a"
  t.settle()
  type_at 'select(2, text:find("a.txt:1:", 1, true))'
  type_at 'select(2, text:find("b.txt:1:", 1, true))'
  t.settle()
  t.keys "C-c C-c"
end

round("a search's matches", "xone\n", commit_matches)

round("a list of lines", "xone\n", function()
  t.lua [[
    local buf = ned.list.create { name = "lines", mode = "results", text = "      1:one\n      1:one\n" }
    ned.list.items(buf):set {
      { from = 0, to = 11, target = { buffer = ned.buffer.get("a.txt"), line = 1 } },
      { from = 12, to = 23, target = { buffer = ned.buffer.get("b.txt"), line = 1 } },
    }
    ned.list.show(buf, "here")
  ]]
  t.settle()
  t.keys "M-a"
  t.settle()
  type_at "20"
  type_at "8"
  t.settle()
  t.expect_text("a.txt", "xone\n")
  t.expect_text("b.txt", "xone\n")
  t.keys "C-c C-c"
end)

for _, answer in ipairs { "y", "!" } do
  local path = t.file("hidden.txt", "base\n")
  t.open(path)
  t.lua [[ ned.buffer.get("hidden.txt"):insert(0, "my ") ]]
  t.open(t.file("shown.txt", "shown\n"))
  settle()
  t.keys "C-x s"
  t.settle()
  t.ok(t.screen():find("hidden.txt", 1, true), t.screen())
  t.file("hidden.txt", "outside\n")
  t.ext("watch", "inject", path, "modified")
  settle()
  t.ok(t.lua [[ return table.concat(ned.buffer.get("hidden.txt").minors, " ") ]]:find("changed-on-disk", 1, true))
  t.keys(answer)
  settle()
  t.eq(disk("hidden.txt"), "outside\n", answer)
  t.expect_text("hidden.txt", "my base\n")
  t.eq(t.lua [[ return ned.buffer.get("hidden.txt").modified ]], true)
  t.lua [[ ned.spawn(function() ned.buffer.get("hidden.txt"):kill() end) ]]
  settle()
end

local pending = t.file("a.txt", "one\n")
t.open(pending)
t.lua [[ ned.option.set("file.auto_revert", false, { buffer = ned.buffer.current() }) ]]
t.open(t.file("b.txt", "one\n"))
settle()
t.file("a.txt", "outside\n")
t.ext("watch", "inject", pending, "modified")
settle()
t.ok(t.lua [[ return table.concat(ned.buffer.get("a.txt").minors, " ") ]]:find("changed-on-disk", 1, true))
commit_matches()
settle()
t.eq(disk("a.txt"), "outside\n")
t.expect_text("a.txt", "xone\n")
t.eq(t.lua [[ return ned.buffer.get("a.txt").modified ]], true)
t.eq(disk("b.txt"), "xone\n")
