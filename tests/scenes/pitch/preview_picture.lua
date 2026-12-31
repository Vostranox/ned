-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc
-- size: 100x30

-- An inline image fits the rows reserved below its alt text in the preview.

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.modeline.path = "name" ]]
local root = io.popen("pwd"):read("l")
local md = t.file("pictures.md", [[
# A picture

Some text before ![a photo](photo.jpg) the picture.

And a paragraph after it.
]])
local dir = md:match("^(.*)/[^/]*$")
t.eq(t.proc.run("sh", "-c", [[
  cp "$1/tests/data/images/photo.jpg" "$2/photo.jpg" && touch -d '2020-01-02 03:04' "$2/photo.jpg"
]], "sh", root, dir).code, 0, "the picture beside the file (render the scene with `cargo xtask png`)")
t.open(md)
t.settle()
t.keys "M-x markdown.preview RET"
for _ = 1, 100 do
  t.settle()
  t.advance(20)
end
t.settle()
