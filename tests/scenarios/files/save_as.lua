-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Save As updates the visited path and restores document focus after the prompt.

local t = ned.test
t.scheme "emacs"
local base = t.file("work/notes.txt", "one\ntwo\n")
local other = t.file("work/sub/needle.txt", "found")
local saved = base:gsub("notes.txt$", "saved.txt")
t.open(base)
local original_path = t.lua [[ return ned.view.current().buffer.path ]]
local ok, err = t.config [[
  ned.opt.keys.interrupt_keys = { "ESC", "C-g" }
  ned.keymap.set("prompt", "ESC", "prompt.abort")
  ned.keymap.set("insert", "ESC", false)
  ned.keymap.set_many("global", {
    ESC = "keyboard.quit_dwim",
    ["<f5>"] = "file.new", ["<f6>"] = "buffer.kill_current",
    ["C-/"] = "edit.toggle_line_comment",
  })
  created = {}
  ned.on("buffer.created", function(ev)
    local id = ev.buffer.id
    created[id] = (created[id] or 0) + 1
  end)
  ned.on("buffer.pre_save", function(ev)
    if delay_save then
      saving_mode = ev.buffer.mode
      ned.sleep(600)
    end
  end)
]]
t.ok(ok, err)

local function disk(path)
  local f = assert(io.open(path, "rb"))
  local s = f:read("*a")
  f:close()
  return (s:gsub("\r\n", "\n"))
end

local function expect(name, contents, head)
  t.eq(t.lua [[ return ned.view.current().role ]], "window", "the document has focus")
  t.eq(t.lua [[ return ned.picker.session() == nil ]], true, "no picker")
  t.eq(t.lua [[ return ned.view.current().buffer.name ]], name)
  local path
  if name ~= "Untitled" then path = base:gsub("notes%.txt$", name) end
  t.eq(t.lua [[ return ned.buffer.current().path ]], path, name .. " path")
  t.eq(t.lua [[ return ned.buffer.current().modified ]], name == "Untitled" and contents ~= "", name .. " dirty")
  t.expect_text(name, contents)
  local sels = t.lua [[ return ned.view.current():selections() ]]
  t.eq(#sels, 1, name .. " cursor count")
  t.eq(sels[1].primary, true)
  t.eq(sels[1].head, head)
  t.eq(sels[1].mark, nil)
  t.eq(t.lua [[ return ned.modal.current() ]], "modeless")
end

local rows = {
  { "<f5> x C-x C-s", "taken.txt", "x\n", 1, function()
      local target = t.file("work/taken.txt", "old\n")
      t.keys "C-x C-s"
      t.type(target)
      t.keys "RET"
      t.settle()
      local question = t.lua "return ned.buffer.current():text()"
      t.ok(question:find("taken.txt exists; overwrite? (y or n)", 1, true),
        "a second Save leaves the name prompt usable: " .. question)
      t.keys "C-x C-s y"
      t.settle()
      t.eq(disk(target), "x\n", "a second Save leaves the overwrite question usable")
    end },
  { "<f5> x C-x C-s", "saved.txt", "x\n", 1, function()
      t.eq(t.lua [[ return created[ned.buffer.get("Untitled").id] ]], 1, "new document announced once")
      t.type(saved)
      t.keys "RET"
      t.eq(disk(saved), "x\n")
      t.eq(t.lua [[ return created[ned.buffer.current().id] ]], 1, "first save keeps the document")
    end },
  { "<f5> x C-x C-s", "notes.txt", "one\ntwo\n", 1, function()
      t.type(other)
      t.keys "RET n"
      t.eq(disk(other), "found", "first save also asks before replacing an existing file")
      expect("Untitled", "x", 1)
      t.keys "<f6> y"
    end },
  { "<f5> x C-x C-s", "Untitled", "x", 1, function()
      t.settle()
      t.eq(t.lua [[ return ned.keymap.lookup("ESC").cmd ]], "prompt.abort", "first Save opened the file chooser")
      t.record_screens()
      t.keys "ESC"
      local frames = t.screens()
      t.ok(frames[1] ~= frames[#frames], "Escape redrew the document after closing the chooser")
      t.eq(t.lua [[ return ned.keymap.lookup("ESC").cmd ]], "keyboard.quit_dwim", "Escape closed the chooser")
    end },
  { "<f5> x C-x C-s", "first.rs", "// x\n", 4, function()
      t.lua [[ ned.opt.modeline.unsaved_count = true ]]
      local path = base:gsub("notes.txt$", "first.rs")
      t.type(path)
      t.keys "RET C-/ C-x C-s"
      t.eq(disk(path), "// x\n")
      t.ok(not t.screen():find("1 unsaved", 1, true), t.screen())
    end },
  { "C-x C-w", "notes.txt", "one\ntwo\n", 1, function()
      t.type(other)
      t.keys "RET n"
      t.eq(disk(other), "found", "declining overwrite preserves the destination")
    end },
  { "C-x C-w", "notes.txt", "one\ntwo\n", 1, function()
      t.type(base .. "/child.md")
      t.keys "RET"
      t.eq(disk(base), "one\ntwo\n", "a file cannot be the parent of the new destination")
      t.eq(t.lua [[ return ned.view.current().buffer.path ]], original_path)
      t.eq(t.lua [[ return ned.buffer.current().mode ]], "text")
    end },
  { "C-x C-w", "copy.txt", "one\ntwo\n", 1, function()
      local copy = base:gsub("notes.txt$", "copy.txt")
      t.type(copy)
      t.keys "RET"
      t.eq(disk(copy), "one\ntwo\n")
      t.eq(disk(base), "one\ntwo\n")
    end },
  { "C-x C-w", "notes.txt", "one\ntwo\n", 1, function()
      local path = base:gsub("notes.txt$", "cancelled.md")
      t.lua [[ delay_save = true ]]
      t.type(path)
      t.record_screens()
      t.keys "RET"
      t.advance(250)
      local notice = t.echo() or ""
      t.ok(notice:find("cancelled.md", 1, true) and notice:find("ESC to cancel", 1, true), t.screen())
      t.keys "ESC"
      t.advance(600)
      t.settle()
      local frames = t.screens()
      local shown = false
      for _, frame in ipairs(frames) do
        local text = frame:gsub("%s", "")
        t.ok(not text:find("C-gtocancel", 1, true), frame)
        shown = shown or text:find("ESCtocancel", 1, true)
      end
      t.ok(shown and not frames[#frames]:find("to cancel", 1, true), t.screen())
      t.ok(not io.open(path, "rb"), "the advertised key stopped the save before it wrote a file")
      t.eq(t.lua [[ return ned.view.current().buffer.path ]], original_path)
      t.eq(t.lua [[ return ned.buffer.current().mode ]], "text", "cancel restores the source mode")
    end },
  { "C-x C-w", "slow.txt", "one\ntwo\n", 1, function()
      local slow = base:gsub("notes.txt$", "slow.txt")
      t.lua [[ delay_save = true ]]
      t.type(slow)
      t.keys "RET"
      t.eq(t.lua [[ return ned.view.current().buffer.path ]], original_path, "a pending save keeps the visited file")
      t.advance(600)
      t.settle()
      t.eq(disk(slow), "one\ntwo\n")
    end },
}

local function start_in_notes()
  t.open(base)
  t.lua [[
    delay_save = false
    ned.opt.modeline.unsaved_count = false
    ned.view.current():set_selections({1})
  ]]
  expect("notes.txt", "one\ntwo\n", 1)
end

for _, row in ipairs(rows) do
  start_in_notes()
  t.keys(row[1])
  t.eq(t.lua [[ return ned.view.current().role ]], "prompt", row[1])
  row[5]()
  expect(row[2], row[3], row[4])
  if row[2] ~= "notes.txt" then
    t.keys(t.lua [[ return ned.buffer.current().modified ]] and "<f6> y" or "<f6>")
    t.ok(t.lua(("return ned.buffer.get(%q) == nil"):format(row[2])), "closed " .. row[2])
  end
end

-- Cancel after mode selection and cleanup, with an undoable edit on the source.
t.file("work/.git/.keep", "")
for _, row in ipairs {
  { "hard.md", "hard.txt", "markdown", "text" },
  { "plain.txt", "plain.md", "text", "markdown" },
  { "message.txt", ".git/COMMIT_EDITMSG", "text", "git-commit-message" },
} do
  local name, target, from, to = table.unpack(row)
  local text = "one  \n# comment"
  local source = t.file("work/" .. name, text)
  local destination = base:gsub("notes%.txt$", target)
  t.open(source)
  t.lua [[ delay_save = true; saving_mode = nil ]]
  t.keys "x C-x C-w"
  t.type(destination)
  t.keys "RET"
  t.advance(250)
  t.eq(t.lua "return saving_mode", to, "the save hook sees the destination mode")
  t.keys "ESC"
  t.advance(600)
  t.settle()
  t.eq(t.lua "return ned.buffer.current().path", source)
  t.eq(t.lua "return ned.buffer.current().mode", from)
  t.expect_text(name, "x" .. text)
  t.ok(not io.open(destination, "rb"), "the cancelled write left no file")
  t.keys "M-x undo.undo RET"
  t.expect_text(name, text)
end
