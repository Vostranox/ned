-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The change banner identifies an external writer and offers a merge without discarding edits.

local t = ned.test
t.area_keys()
t.config [[
  disk_events = {}
  ned.on("file.changed_on_disk", function(ev)
    local d = ev.data
    local file = d.path:match("[^/]*$")
    disk_events[#disk_events + 1] = ("%s:%s:%s:%s"):format(file, d.by, tostring(d.reloaded), tostring(d.deleted))
  end)
]]
local path = t.file("hello.py", "print('hello')\n")
t.open "hello.py"

local function banner()
  return tostring(t.lua [[
    for _, d in ipairs(ned.decor.namespace("files"):get(ned.buffer.current())) do
      if d.kind == "virtual_lines" then return d.text end
    end
  ]])
end

local function conflict(disk)
  t.file("hello.py", disk)
  t.ext("watch", "inject", path, "modified")
  t.settle()
  t.eq(t.lua "return ned.buffer.current().modified", true)
  t.ok(t.screen():find("changed on disk by external", 1, true), "the banner")
  local keys = "— C-c m l take disk   C-c m u keep mine   C-c m b base   C-c m a merge   C-c m d diff"
  t.ok(banner():find(keys, 1, true), banner())
  local minors = t.lua "return table.concat(ned.buffer.current().minors, ' ')"
  t.ok(minors:find("changed-on-disk", 1, true), "its keys are on: " .. minors)
end

t.keys "# SPC mine RET"
conflict "print('disk')\n"
t.expect_text("hello.py", "# mine\nprint('hello')\n")
t.keys "C-c m l"
t.expect_text("hello.py", "print('disk')\n")
t.eq(t.lua "return ned.buffer.current().modified", false, "in step with the file")
t.ok(not t.screen():find("changed on disk", 1, true), "the banner is gone")
t.keys "C-/"
t.expect_text("hello.py", "# mine\nprint('hello')\n")

conflict "print('again')\n"
t.keys "C-c m u"
t.expect_echo "Keeping the buffer; C-x C-s writes it over the file"
t.keys "C-x C-s"
local file = io.open(path, "rb")
t.eq(file:read("a"), "# mine\nprint('hello')\n", "the save wrote the buffer")
file:close()

t.lua "ned.buffer.current():delete(0, 6)"
t.expect_text("hello.py", "\nprint('hello')\n")
conflict "# theirs\nprint('hello')\n"
t.keys "C-c m d"
t.ok(t.buffer("disk diff"):find("+# theirs", 1, true), "the diff shows in a popup")
t.keys "C-x o"
t.keys "C-c m a"
t.expect_text(
  "hello.py",
  "<<<<<<< buffer\n\n||||||| base\n# mine\n=======\n# theirs\n>>>>>>> disk\nprint('hello')\n"
)
t.expect_echo "Merged with 1 conflict to resolve"

conflict "print('later')\n"
t.keys "C-c m b"
t.expect_text("hello.py", "# theirs\nprint('hello')\n")
t.eq(t.lua "return ned.buffer.current().modified", false, "back in step")
file = io.open(path, "rb")
t.eq(file:read("a"), "# theirs\nprint('hello')\n", "the base was written over the file")
file:close()

os.remove(path)
t.ext("watch", "inject", path, "removed")
t.settle()
t.expect_echo "hello.py was deleted on disk"
t.eq(banner(), "nil", "no banner")
local minors = t.lua "return table.concat(ned.buffer.current().minors, ' ')"
t.ok(not minors:find("changed-on-disk", 1, true), "no keys: " .. minors)
local line = t.lua "return ned.modeline.format()"
t.ok(not line:find("on disk", 1, true), "no mode-line note: " .. line)
t.ext("watch", "inject", path, "removed")
t.settle()
local _, said = t.buffer("Messages"):gsub("hello%.py was deleted on disk", "")
t.eq(said, 1, "said once, in Messages too")
t.keys "C-x C-s"
file = io.open(path, "rb")
t.ok(file ~= nil, "the save wrote the file again")
file:close()

local conflict_event = "hello.py:external:false:false"
t.eq(
  t.lua "return table.concat(disk_events, ' ')",
  table.concat({ conflict_event, conflict_event, conflict_event, conflict_event, "hello.py:external:false:true" }, " "),
  "file.changed_on_disk told every outcome"
)
