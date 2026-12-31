-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- Each window fits the image independently without enlarging it. The bytes remain accessible as text.

local t = ned.test
t.area_keys()

local root = t.root()

local function copy(name)
  local file = assert(io.open(root .. "/tests/data/images/" .. name, "rb"))
  local bytes = file:read("a")
  file:close()
  return t.file("pics/" .. name, bytes)
end
local png = copy("gradient.png")
local original = copy("logo.svg")
copy("spin.gif")
t.file("pics/hidden.png/child.txt", "a directory with an image suffix")
t.file("pics/notes.txt", "not a picture\n")

local function picture()
  local line = t.lua "return ned.modeline.format()"
  return line:match("Image%s+(%u+ %d+x%d+ %d+%%[^%s]*[%w ]-)%s%s") or line
end

local function shows(expected, why)
  for _ = 1, 200 do
    t.settle()
    if picture():find(expected, 1, true) then
      break
    end
    t.proc.run("sleep", "0.02")
  end
  t.ok(picture():find(expected, 1, true), (why or expected) .. ": " .. picture())
end

t.open(png)
t.settle()
t.eq(t.lua "return ned.buffer.current().mode", "image")
local echo = t.echo() or ""
t.ok(not echo:find("shows raw", 1, true), "a picture's visit does not say its bytes show raw: " .. echo)
shows("PNG 64x40 100%", "small pictures are never enlarged")
t.ok(not t.screen():find("IHDR", 1, true), "the bytes are folded away")
t.ok(t.lua "return ned.buffer.current().read_only", "image buffers are read-only")

t.keys "+"
shows("PNG 64x40 120%")
t.keys "+"
shows("PNG 64x40 144%")
t.keys "-"
shows("PNG 64x40 120%")
t.keys "0"
shows("PNG 64x40 100%", "1:1")
t.keys "i + s o"
shows("PNG 64x40 100%", "`s o` is 1:1 too")
t.keys "r"
shows("PNG 40x64 100%", "a quarter turn swaps the sides")
t.keys "r r r"
shows("PNG 64x40 100%", "four turns are upright again")
t.keys "s w"
shows("PNG 64x40 100%", "fitted again")
t.keys "r s 0"
shows("PNG 64x40 100%", "`s 0` fits it upright")

local function pictures()
  return t.lua [[
    local n = 0
    for _, b in ipairs(ned.buffer.list()) do
      if b.mode == "image" then n = n + 1 end
    end
    return n
  ]]
end

t.keys "n"
shows("SVG 48x32 100%")
t.ok(t.lua "return ned.buffer.current().name" == "logo.svg")
t.eq(pictures(), 1, "`n` visits the next picture in place of this one")
t.keys "C-c C-c"
t.settle()
t.ok(t.lua "return ned.buffer.current().mode" ~= "image", "the SVG's text")
t.ok(not t.lua "return ned.buffer.current().read_only", "an SVG's text is writable again")
t.keys "C-c C-c"
shows("SVG 48x32 100%", "the SVG again")
t.ok(t.lua "return ned.buffer.current().read_only", "the picture is read-only")
t.keys "n"
shows("GIF 32x32 100% 3 frames", "an animated GIF")
t.keys "n"
t.ok(t.echo():find("No next image file", 1, true), "the last picture: " .. t.echo())
t.keys "p p"
shows("PNG 64x40 100%", "back to the first")
t.keys "p"
t.ok(t.echo():find("No previous image file", 1, true), t.echo())

t.keys "C-c C-c"
t.settle()
t.eq(t.lua "return ned.buffer.current().mode", "plain")
t.ok(t.screen():find("IHDR", 1, true), "the bytes show: " .. t.screen())
t.keys "C-c C-c"
t.eq(t.lua "return ned.buffer.current().mode", "image")
shows("PNG 64x40 100%", "the picture again")
t.ok(not t.screen():find("IHDR", 1, true), "the bytes are folded away again")

local saved = original:gsub("logo%.svg$", "saved.svg")
t.open(original)
shows("SVG 48x32 100%")
t.lua(([[ ned.spawn(function() ned.command.run("file.write", { %q }) end) ]]):format(saved))
t.settle()
t.eq(t.lua "return ned.buffer.current().path", saved)
t.file("pics/logo.svg", [[<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10"/>]])
t.keys "+ r"
shows("SVG 32x48", "the saved file after a zoom and a turn")

-- Browsing keeps a pending encoding change even when the text is unchanged.
t.keys "C-c C-c"
t.lua [[ ned.spawn(function() ned.command.run("file.set_encoding", { "UTF-8 with BOM" }) end) ]]
t.settle()
t.eq(t.lua "return ned.buffer.current().modified", false)
t.keys "C-c C-c n"
shows("GIF 32x32")
t.keys "p"
shows("SVG 48x32")
t.lua [[ ned.spawn(function() ned.command.run("file.show_encoding") end) ]]
t.settle()
t.expect_echo_match "Encoding: UTF%-8 with BOM"

-- A reload with the same length and time must replace the cached picture.
local function rewrite(width)
  local svg = ([[<svg xmlns="http://www.w3.org/2000/svg" width="%d" height="12"/>]]):format(width)
  local path = t.file("rewrite.svg", svg)
  t.eq(t.proc.run("touch", "-t", "200101010000", path).code, 0)
  return path
end
local rewritten = rewrite(20)
t.open(rewritten)
shows("SVG 20x12")
rewrite(30)
t.lua [[ ned.spawn(function() ned.command.run("buffer.revert") end) ]]
shows("SVG 30x12", "new bytes at the same zoom")

-- The cached fit survives deletion and a visit to the text view.
assert(os.remove(rewritten))
t.ext("watch", "inject", rewritten, "removed")
t.settle()
t.expect_echo "rewrite.svg was deleted on disk"
t.keys "C-c C-c"
t.ok(t.lua "return ned.buffer.current().mode" ~= "image", "the deleted SVG's text")
t.keys "C-c C-c"
shows("SVG 30x12", "the last accepted picture is still cached")

local locked = t.file("locked.svg", [[<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10"/>]])
t.lua(([[ ned.spawn(function() ned.command.run("file.find_read_only", { %q }) end) ]]):format(locked))
shows("SVG 20x10")
t.keys "C-c C-c"
t.settle()
t.ok(t.lua "local b = ned.buffer.current() return b.mode ~= 'image' and b.read_only", "the read-only visit also covers SVG source")
for _, locked_source in ipairs { false, true } do
  t.lua("ned.buffer.current().read_only = " .. tostring(locked_source))
  t.keys "C-c C-c"
  shows("SVG 20x10")
  t.keys "C-c C-c"
  t.settle()
  t.eq(t.lua "return ned.buffer.current().read_only", locked_source, "the Lua setting survives picture mode")
end

t.open(t.file("pics/main.rs", "fn main() {}\n"))
for _, command in ipairs { "image.toggle_text", "image.next_file", "image.previous_file" } do
  t.lua(('ned.spawn(function() ned.command.run(%q) end)'):format(command))
  t.settle()
  t.eq(t.lua "return ned.buffer.current().name", "main.rs", command)
  t.eq(t.lua "return ned.buffer.current().mode", "rust", command)
end

t.open(t.file("draft.svg", [[<svg xmlns="http://www.w3.org/2000/svg" width="48" height="32"/>]]))
shows("SVG 48x32")
t.keys "C-c C-c"
t.lua [[
  local b = ned.buffer.current()
  local at = b:text():find("48", 1, true) - 1
  b:replace(at, at + 2, "77")
]]
t.keys "C-c C-c"
shows("SVG 77x32", "the picture reflects edits before saving")

t.open(t.file("wide.svg", [[<svg xmlns="http://www.w3.org/2000/svg" width="1600" height="100"/>]]))
shows("SVG 1600x100")
t.lua [[
  wide = ned.window.current()
  narrow = wide:split("right", 20)
]]
t.settle()
local function percent(line)
  return assert(tonumber(line:match("SVG 1600x100 (%d+)%%")), line)
end
local large = percent(t.lua "return ned.modeline.format(wide)")
local small = percent(t.lua "return ned.modeline.format(narrow)")
t.ok(large > small, ("wide %d%%, narrow %d%%"):format(large, small))
t.eq(percent(picture()), large)
t.lua "narrow:select()"
t.settle()
t.eq(percent(picture()), small)
t.eq(percent(t.lua "return ned.modeline.format(wide)"), large)
