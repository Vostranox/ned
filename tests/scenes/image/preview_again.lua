-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc
-- size: 100x24

-- Returning to a PNG after previewing a JPEG shows the original image again.

local t = ned.test
t.scheme "ned-adv360"
local root = io.popen("pwd"):read("l")
local home = t.lua [[ return ned.env.get("HOME") ]]
t.eq(t.proc.run("sh", "-c", [[
  cd "$HOME" && test -z "$(ls -A)" && mkdir pics && cd pics &&
  cp "$1/tests/data/images/gradient.png" a.png && cp "$1/tests/data/images/photo.jpg" b.jpg &&
  touch -d '2020-01-02 03:04' a.png b.jpg .
]], "sh", root).code, 0, "the fixture, in an empty home (render the scene with `cargo xtask png`)")
t.lua(([[
  ned.opt.dir.header_details = true
  ned.opt.dir.free_space = false
  ned.opt.project.root_markers = {}
  ned.dir.open(%q)
]]):format(home .. "/pics"))
t.settle()
local listing = t.lua [[ return ned.buffer.current().name ]]

-- Fold metadata survives a dropped image. Only the rendered pane proves the image is still visible.
local function decoded(name)
  for _ = 1, 300 do
    t.settle()
    local done = t.lua(([[
      for _, v in ipairs(ned.view.list()) do
        if v.buffer.name == %q then
          local fold = ned.decor.namespace("image"):get(v.buffer)[1]
          return fold ~= nil and fold.data == true
        end
      end
      return false
    ]]):format(name))
    if done then
      return true
    end
    t.proc.run("sleep", "0.02")
  end
  return false
end
local function goto_name(name)
  local at = t.buffer(listing):find(" " .. name .. "\n", 1, true)
  t.ok(at, "a line of " .. name)
  t.lua(("ned.view.current():set_selections({ %d })"):format(at))
end

goto_name "a.png"
t.keys "r"
t.ok(decoded "preview: a.png", "a.png decoded in the preview")
for _, name in ipairs { "b.jpg", "a.png" } do
  goto_name(name)
  t.ok(decoded("preview: " .. name), name .. " decoded in the preview")
end
t.settle()
