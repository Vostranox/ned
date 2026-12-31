-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc, term

-- Actions follow the chosen target at point or in a picker and reject stale targets.

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.prompt.layout = "list" ]]
t.file(".project", "")
local target = t.file("docs/guide.txt", "the guide\n")
local index = t.file("index.txt", "see docs/guide.txt here\n")
-- Leave room for the full path, the target kinds and the help key on one row.
local wide_cols = math.max(120, #target + 48)
t.resize(wide_cols, 40)
t.open(index)

local function rows()
  local out = {}
  for line in (t.buffer("completions") or ""):gmatch("[^\n]+") do
    out[#out + 1] = (line:gsub("%s+$", ""))
  end
  return table.concat(out, ",")
end

local function at(pos)
  t.lua(([[ ned.view.current():set_selections({ %d }) ]]):format(pos))
end

local function act(keys)
  t.keys "C-."
  t.settle()
  t.keys(keys)
  t.settle()
end

local function shows(text)
  return t.screen():find(text, 1, true) ~= nil
end

local function lit(name)
  return t.lua(([[ return #ned.decor.namespace("act.target"):get(ned.buffer.get(%q)) ]]):format(name))
end

local function current()
  return t.lua [[ return ned.buffer.current().name ]]
end

local function point()
  return t.lua [[ return ned.view.current():selections()[1].head ]]
end

t.open(t.file("stale.txt", "thing thing"))
at(2)
t.keys "C-."
t.settle()
t.lua [[ ned.buffer.get("stale.txt"):insert(0, "thing ") ]]
t.keys "n"
t.settle()
t.eq(point(), 17, "past the occurrence after the original target")

at(13)
t.keys "C-."
t.settle()
t.lua [[ ned.buffer.get("stale.txt"):insert(0, "女 ") ]]
t.keys "p"
t.settle()
t.eq(point(), 10, "before the previous occurrence after a multibyte edit")

at(6)
t.keys "C-."
t.settle()
t.lua [[ ned.buffer.get("stale.txt"):insert(9, "s") ]]
t.keys "n"
t.settle()
t.expect_echo("The symbol changed")
t.eq(point(), 6, "no jump from a changed symbol")

at(6)
t.keys "C-."
t.settle()
t.lua [[ local b = ned.buffer.get("stale.txt"); b:delete(0, b:len()); b:insert(0, "女女") ]]
t.keys "n"
t.settle()
t.expect_text("stale.txt", "女女")
t.expect_echo("The symbol changed")
t.ok(not shows("Act on identifier"), t.screen())
t.keys "C-g"

-- Direct actions discover every target at point. The prompter acts only on the target it selected.
t.open(t.file("link.txt", "https://example.org/guide"))
at(10)
t.keys "M-x"
t.type "act.open_externally"
t.settle()
t.eq(t.lua "return ned.picker.session().current", "act.open_externally")
t.keys "C-g"
t.keys "M-x act.copy RET"
t.settle()
t.eq(t.lua "return ned.kill.get(0)", "https://example.org/guide")
t.open(index)
at(6)
act "M-x"
t.type "act.extract"
t.settle()
t.eq(t.lua "return ned.picker.session().current", nil, "the selected text file is not an archive")
t.keys "C-g"
t.settle()
act "M-x"
t.type "prompt.index_files"
t.settle()
t.eq(t.lua "return ned.picker.session().current", nil, "Act on a path has no file picker to index")
t.keys "C-g"
t.settle()

at(6)
t.keys "C-."
t.settle()
t.ok(shows("Act on file(identifier) ‘") and shows("docs/guide.txt’"), "the indicator:\n" .. t.screen())
t.ok(shows("docs/guide.txt’   C-h actions"), "then the key that lists the actions:\n" .. t.screen())
t.eq(t.lua "return ned.frame.current().echo_rows", 1, "the file and its help key share one row")
t.eq(lit("index.txt"), 1, "the path is highlighted")
t.eq(t.buffer("completions"), nil, "nothing else pops up")
t.keys "w"
t.settle()
t.eq(t.lua [[ return ned.kill.get(0) ]], target, "w: the path, resolved from the buffer's directory")
t.eq(lit("index.txt"), 0, "the highlight is gone")

-- A comparison has taken the first file. A new action sees the second file's prompt.
at(6)
act "="
t.keys "DEL"
t.settle()
t.eq(t.lua "return ned.picker.session().current", "index.txt")
t.keys "M-x act.copy RET"
t.settle()
t.eq(t.lua "return ned.kill.get(0)", index, "copy the second file")
t.keys "C-g"
t.settle()

-- The alias runs on the selected file even though point names another file.
t.lua [[
  ned.command.alias("test.copy_file_path", "act.copy")
  ned.command.alias("test.copy_selected", "test.copy_file_path")
  ned.keymap.set("actions:file", "<f6>", "test.copy_selected")
]]
at(6)
act "w"
t.keys "C-x C-f"
t.type "index.tx"
t.settle()
t.eq(t.lua "return ned.picker.session().current", "index.txt")
act "<f6>"
t.eq(t.lua "return ned.kill.get(0)", index, "copy through both aliases")
t.lua [[ ned.keymap.set("actions:file", "<f6>", false) ]]

at(6)
act "RET"
t.eq(current(), "guide.txt", "RET visits it")

t.open(index)
at(6)
act "C-g"
t.eq(current(), "index.txt", "C-g: still here")
t.eq(lit("index.txt"), 0, "C-g: the highlight is gone")
t.ok(not shows("Act on"), "C-g: the indicator is gone")

at(6)
act "C-SPC"
t.expect_echo "Mark set"
t.eq(current(), "index.txt", "C-SPC: still here")
t.eq(lit("index.txt"), 0, "C-SPC: the highlight is gone")
t.keys "C-g"

at(2)
act "C-h"
local function count(text)
  return select(2, rows():gsub(text:gsub("%p", "%%%0"), ""))
end
t.ok(rows():find("RET symbol.definition", 1, true), "the identifier's keys: " .. rows())
t.eq(count("symbol.definition"), 1, "each action once: " .. rows())
t.eq(count("help.at_point"), 0, "no local help without a diagnostic: " .. rows())
t.ok(rows():find("w   act.copy", 1, true), "the general keys after them: " .. rows())
t.ok(rows():find("act.next_symbol", 1, true) < rows():find("act.copy", 1, true),
  "the identifier's first: " .. rows())
t.type "act.copy"
t.advance(100)
t.settle()
t.ok(rows():find("^w   act%.copy  With a target at point or in act%.at_point %(C%-%.%): copy the thing it acts on to the kill ring%.$"),
  "an action by name, its doc after it without its markup, as M-x's: " .. rows())
t.keys "RET"
t.settle()
t.eq(t.lua [[ return ned.kill.get(0) ]], "see", "the chosen action ran")

at(2)
act "C-."
t.expect_messages "Nothing else here to act on"
t.ok(shows("Act on identifier ‘see’"), "still reading:\n" .. t.screen())
t.keys "C-g"
t.settle()

at(2)
act "h"
t.expect_messages "h: nothing to do for identifier ‘see’"
t.keys "C-g"
t.settle()
t.eq(point(), 2, "h: point kept")

local function listed(pos, filter)
  at(pos)
  act "C-h"
  t.type(filter)
  t.advance(100)
  t.settle()
  local shown = rows()
  t.keys "C-g"
  t.settle()
  return shown
end
local file_rows = listed(6, "")
t.ok(file_rows:find("^RET file%.find +Visit a file"), "RET visits, its doc after it: " .. file_rows)
t.eq(select(2, listed(6, "file.find"):gsub("file%.find", "")), 1, "file.find once")
t.ok(file_rows:find("!   act.shell_command", 1, true)
  and file_rows:find("&   act.async_shell_command", 1, true),
  "! and & run the shell command, & in the async shell: " .. file_rows)
t.eq(listed(6, "prompt"):find("prompt", 1, true), nil, "no prompt action outside a picker")
t.eq(listed(6, "act.extract"):find("act.extract", 1, true), nil, "no extract on a text file")
t.ok(listed(6, "compare.files"):find("compare.files", 1, true), "a file can be compared")
t.eq(listed(6, "act.insert"):find("act.insert", 1, true), nil, "no insert into the thing itself")
t.ok(listed(6, "act.cycle"):find("C-. act.cycle", 1, true), "C-. cycles to the identifier")
t.ok(not listed(2, "act.cycle"):find("act.cycle", 1, true), "no C-. with one thing")

t.lua [[
  ned.command.define("test.pick_action", {
    doc = "Remember the supplied value.",
    args = { { text = "Value: " } },
    run = function(_, text) picked_action = text end,
  })
  ned.keymap.set("actions", "<f7>", { cmd = "test.pick_action", args = { "one" } })
  ned.keymap.set("actions", "<f8>", { cmd = "test.pick_action", args = { "two" } })
]]
at(6)
act "C-h"
t.type "test.pick_action"
t.settle()
t.eq(select(2, rows():gsub("test%.pick_action", "")), 2, rows())
t.keys "C-n RET"
t.settle()
t.eq(t.lua "return picked_action", "two")
t.lua [[
  ned.keymap.set("actions", "<f7>", false)
  ned.keymap.set("actions", "<f8>", false)
]]

local lines_text = "first line\ndocs/guide.txt here\nlast line\n"
t.open(t.file("lines.txt", lines_text))
for _, key in ipairs { "X", "E", "I" } do
  at(13)
  act(key)
  t.ok(shows("Act on file"), key .. ": still reading:\n" .. t.screen())
  t.keys "C-g"
  t.settle()
  local text = t.lua [[ local b = ned.buffer.current() return b:text(0, b:len()) ]]
  t.eq(text, lines_text, key .. ": the text kept")
end
t.expect_messages "X: nothing to do for file ‘"

t.open(t.file("directory.txt", "docs/\n"))
t.lua [[ ned.keymap.global("<f9>", "compare.files") ]]
for _, key in ipairs { "=", "<f9>" } do
  at(2)
  act(key)
  t.expect_messages(key .. ": nothing to do for directory ‘")
  t.ok(shows("Act on directory"), t.screen())
  t.keys "C-g"
  t.settle()
end
t.eq(listed(2, "compare.files"):find("compare.files", 1, true), nil, "no comparison on a directory")

local source = t.file("src/a.rs", "fn one() {}\nfn two() { one(); }\nfn three() {}\n")
local hits = t.file("hits.txt", "src/a.rs:3:4: error: boom\n")
t.open(hits)
at(3)
t.keys "C-."
t.settle()
t.ok(shows("Act on location(file, identifier) ‘"), "the hit, then its file and the word:\n" .. t.screen())
t.keys "RET"
t.settle()
t.eq(current(), "a.rs", "RET visits the hit's file")
t.eq(t.lua [[ local v = ned.view.current() return v.buffer:line_col(v:selections()[1].head).line ]], 3,
  "at the hit's line")

t.open(hits)
at(3)
t.keys "C-."
t.settle()
t.keys "C-."
t.settle()
t.ok(shows("Act on file(identifier, location) ‘"), "C-. cycles to the file:\n" .. t.screen())
t.keys "j"
t.settle()
t.eq(t.lua [[ return ned.buffer.current().mode ]], "dir", "j lists the file's directory")
t.eq(t.lua [[
  local v = ned.view.current()
  local text = v.buffer:text(0, v.buffer:len())
  local head = v:selections()[1].head
  return text:sub(head + 1, text:find("\n", head + 1, true) - 1)
]], "a.rs", "point on the file")

t.open(source)
at(4)
act "n"
t.eq(point(), 26, "n: past the next one")
act "RET"
t.eq(t.lua [[ local v = ned.view.current() return v.buffer:line_col(v:selections()[1].head).line ]], 1,
  "RET: the definition")

t.open(index)
t.keys "M-s"
t.settle()
t.type "guide"
t.advance(300)
t.settle()
local function candidate_rows(filter)
  t.keys "C-."
  t.settle()
  t.keys "C-h"
  t.type(filter)
  t.advance(100)
  t.settle()
  local shown = rows()
  t.keys "C-g"
  t.settle()
  return shown
end
local prompt_rows = candidate_rows("prompt")
t.ok(prompt_rows:find("E   prompt.export", 1, true) and prompt_rows:find("T   prompt.index_files", 1, true),
  "the prompt's actions on a candidate: " .. prompt_rows)
t.ok(candidate_rows("act.insert"):find("i   act.insert", 1, true), "a candidate inserts")
t.keys "C-."
t.settle()
-- Long temporary paths would push the hint out.
t.resize(300, 24)
t.settle()
t.ok(shows("guide.txt’   C-h actions"), "a candidate's indicator names the help key too:\n" .. t.screen())
t.keys "RET"
t.settle()
t.eq(current(), "guide.txt", "RET visits the candidate")
t.eq(t.buffer("completions"), nil, "the picker ended")

t.keys "C-x p p"
t.settle()
t.type(index)
t.keys "M-RET"
t.settle()
t.ok(not rows():find("Find regexp", 1, true), "a file cannot be a project")
t.keys "C-g"

t.keys "C-x p p"
t.settle()
t.ok(not rows():find("index.txt", 1, true), "the invalid root was not saved")
t.ok(rows():find("project/  ", 1, true), "the known projects, each its name first: " .. rows())
t.keys "RET"
t.settle()
t.eq(rows(), "Find file,Find regexp,Directory", "the dispatch")
t.type "Directory"
t.keys "RET"
t.settle()
t.eq(t.lua [[ return ned.buffer.current().mode ]], "dir", "the listing shows the root")

local notes = t.file("data/notes.txt", "kept\n")
local function exists(path)
  local f = io.open(path, "r")
  if f then
    f:close()
  end
  return f ~= nil
end
t.open(t.file("paths.txt", "data/notes.txt data/notes.txt.gz\n"))
at(2)
act "!"
local slow = t.proc.script(t.file("tools/slow-action", "#!/bin/sh\nexec sleep 60\n"))
local command = '"' .. slow .. '"'
t.type(command)
t.keys "RET"
t.settle()
t.advance(500)
local notice = command .. " (C-g to cancel)"
t.expect_echo(notice)
-- The fixture path can wrap the notice anywhere, and screen rows omit trailing spaces.
t.ok(t.screen():gsub("%s", ""):find(notice:gsub("%s", ""), 1, true), t.screen())
t.keys "C-g"
t.settle()
t.ok(t.proc.wait_idle(5000), "quitting the shell action stopped the job")
at(2)
act "!"
t.type "gzip"
t.keys "RET"
t.settle()
t.proc.wait_idle(5000)
t.settle()
t.ok(exists(notes .. ".gz") and not exists(notes), "!: gzip ran on the file")
t.expect_messages("gzip")

t.ok(listed(18, "act.extract"):find("X   act.extract", 1, true), "an archive extracts")
at(18)
act "M-x"
t.type "act.extract"
t.settle()
t.eq(t.lua "return ned.picker.session().current", "act.extract", "the selected archive can be extracted")
t.keys "C-g"
t.settle()
act "X"
t.proc.wait_idle(5000)
t.settle()
t.ok(exists(notes) and exists(notes .. ".gz"), "X: gzip -dk beside the archive")

local newer = t.file("data/newer.txt", "archived")
local folder = newer:match("^(.*)/newer%.txt$")
t.eq(t.proc.fixture(t.tar(), "-czf", folder .. "/release.tar.gz", "-C", folder, "newer.txt").code, 0)
t.file("data/newer.txt", "keep")
t.keys "C-x C-f"
t.type "data/release.tar.gz"
t.settle()
act "X"
t.proc.wait_idle(5000)
t.settle()
t.ok(t.screen():gsub("%s", ""):find("overwrite?", 1, true), t.screen())
t.keys "n"
t.settle()
local kept = assert(io.open(newer))
t.eq(kept:read("a"), "keep", "extracting a picker candidate respects a refused overwrite")
kept:close()

t.lua [[ ned.opt.dir.delete_by_moving_to_trash = true ]]
at(18)
act "d"
if t.windows then
  t.expect_messages("this system's trash is not supported yet")
  t.ok(not t.screen():gsub("%s", ""):find("Trash%S*notes%.txt%.gz%?"), t.screen())
else
  t.ok(t.screen():gsub("%s", ""):find("Trash%S*notes%.txt%.gz%?"), t.screen())
  t.keys "n"
  t.settle()
end
t.ok(exists(notes .. ".gz"), "the file was not deleted")
t.lua [[ ned.opt.dir.delete_by_moving_to_trash = false ]]

-- Keep the old file so its replacement cannot reuse its file ID.
t.keys "C-x C-f"
t.type "data/notes.txt.gz"
t.settle()
act "d"
t.ok(t.screen():gsub("%s", ""):find("Delete%S*notes%.txt%.gz%?"), t.screen())
assert(os.rename(notes .. ".gz", notes .. ".old"))
t.file("data/notes.txt.gz", "replacement\n")
t.keys "y"
t.settle()
t.expect_messages("this is no longer the entry you confirmed")
t.ok(exists(notes .. ".gz"), "the replacement stays")

at(18)
act "d"
t.ok(t.screen():gsub("%s", ""):find("Delete%S*notes%.txt%.gz%?"), "asked first:\n" .. t.screen())
t.keys "y"
t.settle()
t.ok(not exists(notes .. ".gz"), "d: deleted")

t.file("data/notes.txt.gz", "file\n")
at(18)
t.keys "C-."
t.settle()
t.ok(shows("Act on file"), t.screen())
assert(os.remove(notes .. ".gz"))
local child = t.file("data/notes.txt.gz/keep", "keep\n")
t.keys "d"
t.settle()
t.expect_echo("Not a file")
t.ok(exists(child), "a file action cannot remove a directory tree")

local log = t.file("opened.log", "")
local script = t.file("bin/opener.sh", ("#!/bin/sh\n[ \"$#\" = 1 ] && printf '%%s\\n' \"$1\" >> %q\n"):format(log))
t.proc.opener_script(script)
local function read(path)
  local f = io.open(path)
  local text = f and f:read("a") or ""
  if f then
    f:close()
  end
  return text
end
local function opened(lines)
  for _ = 1, 200 do
    if select(2, read(log):gsub("\n", "")) >= lines then
      break
    end
    t.proc.run("sleep", "0.02")
    t.settle()
  end
  local paths = read(log)
  if t.lua [[ return ned.os ]] == "windows" then
    paths = paths:gsub("\\", "/")
  end
  return paths
end
at(2)
act "x"
t.eq(opened(1), notes .. "\n", "x: the opener got the file")

local photo = t.file("pics/photo.png", "png")
t.lua(([[ ned.dir.open(%q) ]]):format(photo:match("^(.*)/photo%.png$")))
t.settle()
t.lua [[
  local v = ned.view.current()
  local at = v.buffer:text(0, v.buffer:len()):find("photo.png", 1, true)
  v:set_selections({ at - 1 })
]]
t.keys "C-."
t.settle()
t.ok(shows("Act on file"), "a dir entry is a file:\n" .. t.screen())
t.keys "x"
t.settle()
t.eq(opened(2), notes .. "\n" .. photo .. "\n", "x on a dir entry: the opener got it")

t.open(t.file("links.txt", "read https://example.org/a?b=c now\n"))
at(10)
t.keys "C-."
t.settle()
t.ok(shows("Act on url(identifier) ‘https://example.org/a?b=c’"), "a URL:\n" .. t.screen())
t.keys "RET"
t.settle()
t.eq(opened(3), notes .. "\n" .. photo .. "\nhttps://example.org/a?b=c\n", "RET on a URL: the opener got it")

local links = "https://example.org/a?b=c\n"
t.open(t.file("readme.md", "[x](https://a.b/c) and (https://x.org/a).\n"))
at(8)
t.keys "C-."
t.settle()
t.ok(shows("Act on url(identifier) ‘https://a.b/c’"), "a Markdown link's URL:\n" .. t.screen())
t.keys "RET"
t.settle()
links = links .. "https://a.b/c\n"
t.eq(opened(4), notes .. "\n" .. photo .. "\n" .. links, "RET on a Markdown link: the opener got its URL")
at(32)
act "x"
links = links .. "https://x.org/a\n"
t.eq(opened(5), notes .. "\n" .. photo .. "\n" .. links, "x in parentheses: the opener got the URL")

local tool = t.file("tools/setup.command", "echo ran\n")
local urls = t.file("urls.txt", "see file://" .. (tool:find("^/") and "" or "/") .. tool .. "\nsee ned-test://x/y\n")
t.open(urls)
at(10)
act "RET"
t.eq(current(), "setup.command", "RET on a file's URL: ned visits it")
t.open(urls)
local function on_application()
  at(t.buffer("urls.txt"):find("ned-test", 1, true) + 2)
  act "RET"
  t.ok(shows("Open ‘ned-test://x/y’ with "), "asked first:\n" .. t.screen())
end
on_application()
t.keys "n"
t.settle()
t.expect_echo "Not opened"
on_application()
t.keys "y"
t.settle()
links = links .. "ned-test://x/y\n"
t.eq(opened(6), notes .. "\n" .. photo .. "\n" .. links, "the opener got the agreed address and no file")

local function exported()
  t.open(index)
  t.keys "M-r"
  t.type "thr"
  for _ = 1, 100 do
    t.settle()
    if t.lua [[ local s = ned.picker.session() return s ~= nil and s.current ~= nil ]] then
      break
    end
    t.advance(50)
  end
  act "E"
  t.lua [[
    local v = ned.view.current()
    v:set_selections({ v.buffer:text(0, v.buffer:len()):find("fn three", 1, true) + 2 })
  ]]
end
exported()
t.eq(t.lua [[ return ned.buffer.current().kind ]], "results", "the grep export shows: " .. current())
act "RET"
t.eq(current(), "a.rs", "RET on the grep buffer's hit visits its file")
t.eq(t.lua [[ local v = ned.view.current() return v.buffer:line_col(v:selections()[1].head).line ]], 3,
  "at the hit's line")

exported()
t.keys "C-."
t.settle()
t.keys "C-."
t.settle()
t.ok(shows("Act on file("), "C-. cycles from the hit to its file:\n" .. t.screen())
t.keys "j"
t.settle()
t.eq(t.lua [[ return ned.buffer.current().mode ]], "dir", "j lists the hit's directory")
t.eq(t.lua [[
  local v = ned.view.current()
  local text = v.buffer:text(0, v.buffer:len())
  local head = v:selections()[1].head
  return text:sub(head + 1, text:find("\n", head + 1, true) - 1)
]], "a.rs", "point on the hit's file")

t.open(index)
t.lua [[
  ned.keymap.set("actions", "C-h", false)
  ned.keymap.set("actions", "<f1>", "act.help")
]]
at(2)
t.keys "C-."
t.settle()
t.ok(shows("‘see’   <f1> actions") and not shows("C-h actions"), "the rebound key:\n" .. t.screen())
t.keys "<f1>"
t.settle()
t.ok(rows():find("symbol.definition", 1, true), "<f1> lists the actions: " .. rows())
t.keys "C-g"
t.settle()

t.resize(28, 40)
t.keys "C-."
t.settle()
local screen = t.screen()
local last = screen:match("([^\n]*)\n*$")
t.ok(last:find("Act on identifier ‘see’", 1, true) and not shows("actions"), "no hint, one row:\n" .. screen)
t.keys "C-g"
t.settle()
t.resize(wide_cols, 40)
t.lua [[ ned.keymap.set("actions", "C-h", "act.help") ]]

if t.term.engine() == "ghostty" then
  t.open(index)
  at(6)
  act "&"
  t.type "cat"
  t.keys "RET"
  t.settle()
  local function terminal(expression)
    return t.lua(("local term = ned.terminal.list()[1]; return term and %s"):format(expression))
  end
  local name = terminal "term:buffer().name"
  t.ok(name and name:find("/async$"), "&: in the async shell's terminal: " .. tostring(name))
  t.eq(terminal "term:buffer().mode", "shell-output")
  t.ok(t.term.wait_screen(name, "the guide", 5000), "&: cat ran on the file:\n" .. t.term.screen(name))
end
