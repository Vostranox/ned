-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc, git

-- Use the Emacs scheme to browse, mark, visit and scroll in pages.
local t = ned.test
t.scheme "emacs"

local dir = t.file("d/a.txt", "a\n"):match("^(.*)/a%.txt$")
t.file("d/b.txt", "b\n")
t.eq(t.proc.run(t.tar("bsd"), "--format", "zip", "-cf", dir .. "/pack.zip", "-C", dir, "a.txt", "b.txt").code, 0)
t.open(t.file("start.txt", "start\n"))
t.keys "C-x 4 d d RET"
t.settle()
t.eq(t.lua [[ return #ned.window.list() ]], 2, "opened the directory beside the file")
t.eq(t.lua [[ return ned.window.list()[1].buffer.name ]], "start.txt")
t.eq(t.lua [[ return ned.view.current().buffer.dir ]], dir)
t.eq(t.lua [[ return ned.view.current().buffer.mode ]], "dir", "a directory listing")
t.ok(t.lua [[ return ned.keymap.lookup("C-M-d").undefined ]], "no structural motion while browsing")
t.eq(t.lua [[ return ned.keymap.lookup("C-M-<down>").cmd ]], "move.group_in", "the other binding still works")
t.eq(t.lua [[
  local binding = ned.keymap.set("global", "C-M-d", "move.down")
  local command = ned.keymap.lookup("C-M-d").cmd
  binding:remove()
  return command
]], "move.down", "a different command can use the key")
t.ok(t.lua [[ return ned.keymap.lookup("<backspace>").undefined ]], "no preview on backward unmark")
t.eq(t.lua [[ return ned.keys.describe("dir", "W").binding ]], false, "the inherited directory key is unset")
local function point_at(name)
  local listing = t.lua [[ return ned.buffer.current().name ]]
  local at = assert(t.buffer(listing):find(" " .. name .. "\n", 1, true), t.buffer(listing))
  t.lua(("ned.view.current():set_selections({%d})"):format(at))
end
point_at("a.txt")
t.keys "m"
t.settle()
point_at("b.txt")
t.keys "E"
t.expect_echo "E is undefined"
t.keys "M-<backspace>"
t.settle()
t.expect_echo "1 mark removed"

point_at("pack.zip")
t.keys "RET"
t.settle()
t.eq(t.lua [[ return ned.buffer.current().mode ]], "archive")
point_at("a.txt")
t.keys "m"
t.settle()
t.ok(t.buffer("pack.zip/"):find("\n%* "), "marked an archive member")
t.keys "M-<backspace>"
t.settle()
t.ok(not t.buffer("pack.zip/"):find("\n%* "), "cleared the archive marks")

t.keys "C-h f"
t.type "file.find"
t.keys "RET"
t.settle()
t.eq(t.lua [[ return ned.buffer.get("Help").mode ]], "help-page", "the help buffer")
t.keys "<f1> r"
t.settle()
t.ok((t.buffer "Help" or ""):find("# Guides", 1, true), "the guide index opened")

local data = t.file("offsets.bin", ("x"):rep(32))
t.lua(([[ ned.spawn(function() ned.command.run("hex.find_file", { %q }) end) ]]):format(data))
t.settle()
t.eq(t.lua [[ return ned.keys.describe("hex", "<remap> <edit.kill_line>").binding ]], "undefined")
for _, key in ipairs { "C-k", "C-y", "C-x C-t", "M-g", "M-TAB" } do
  t.ok(t.lua(("return ned.keymap.lookup(%q).undefined"):format(key)), key .. " is disabled in hex")
end
for _, jump in ipairs { { "M-j 1 0 RET", 35 }, { "M-j 0 x e RET", 45 } } do
  t.keys(jump[1])
  t.settle()
  t.eq(t.lua [[ return ned.view.current():selections()[1].head ]], jump[2], jump[1])
end

t.lua [[
  local errors = {}
  for i = 1, 100 do
    errors[i] = { file = "a.txt", line = i, text = "error " .. i, severity = "error" }
  end
  ned.locus.show { title = "errors", mode = "compile-output", display = "here", items = errors }
]]
t.settle()
t.keys "M->"
t.settle()
local bottom = t.lua [[ return ned.view.current():selections()[1].head ]]
t.keys "<backspace>"
t.settle()
t.ok(t.lua [[ return ned.view.current():selections()[1].head ]] < bottom, t.screen())

t.open(t.git.fixture("staging") .. "/a.txt")
local function gutter_active()
  return t.lua [[
    for _, mode in ipairs(ned.mode.minors()) do
      if mode == "file-in-git" then return true end
    end
    return false
  ]]
end
for _ = 1, 60 do
  if gutter_active() then break end
  t.git.wait(50)
end
t.ok(gutter_active(), "the gutter is active")
t.eq(t.lua [[ return ned.keymap.lookup("C-x v R").cmd ]], "git.file_rename")
t.eq(t.lua [[ return ned.keymap.lookup("C-x v u").cmd ]], "git.file_restore")
t.ok(t.lua [[ return ned.keymap.lookup("C-x v n").undefined ]], "no hunk revert")
t.eq(t.lua [[ return ned.keymap.lookup("M-m g h").cmd ]], "git.hunk_stage")
