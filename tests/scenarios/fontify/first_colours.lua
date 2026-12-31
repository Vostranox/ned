-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Large files get highlighting before the full parse, even in comments and embedded languages.

local t = ned.test
t.area_keys()

local function faces(from, to)
  return t.lua(([[
    local out = {}
    for _, h in ipairs(ned.syntax.highlights(nil, %d, %d)) do
      out[#out + 1] = h.start .. "-" .. h["end"] .. "=" .. h.face
    end
    return table.concat(out, " ")
  ]]):format(from, to))
end

local function tree_faces(painted)
  for face in painted:gmatch("=(%S+)") do
    if not face:find("comment") and not face:find("string") and not face:find("escape") then
      return true
    end
  end
  return false
end

local function offset(needle)
  return t.lua(([[ return (ned.buffer.current():text():find(%q, 1, true) or 0) - 1 ]]):format(needle))
end

local function jump(pos)
  t.lua(("ned.view.current():set_selections({ %d })"):format(pos))
  t.settle()
end

local unit = [[
// Item: what it holds.
static const char* name = "item: \"quoted\"\n";
int compute(int a, int b) {
    return a * 3 + b; // scaled
}
template <typename T>
T larger(T a, T b) { return a < b ? b : a; }
class Shape { public: int width = 4; };
]]
local head = {}
for _ = 1, 9000 do head[#head + 1] = unit end
local comment = { "/* A long comment.\n" }
for i = 1, 1000 do comment[#comment + 1] = ("   line %d of prose, with \"quotes\" and an apostrophe's\n"):format(i) end
comment[#comment + 1] = "*/\n"
local shader = { 'const char* kShader = R"(\n' }
for i = 1, 400 do shader[#shader + 1] = ("    vec4 color%d = texture(sampler, uv) * %d.0; // shade\n"):format(i, i) end
shader[#shader + 1] = ')";\n'
local glsl = { 'const char* kTint = R"glsl(\n' }
for i = 1, 400 do glsl[#glsl + 1] = ("    vec4 tint%d = vec4(%d.0); // tinted\n"):format(i, i) end
glsl[#glsl + 1] = ')glsl";\n'
local tail = {}
for _ = 1, 9000 do tail[#tail + 1] = unit end
local source = table.concat(head) .. table.concat(comment) .. table.concat(shader) .. table.concat(glsl)
  .. table.concat(tail)
t.ok(#source > 3000000, "a 3 MB buffer")

t.lua "ned.syntax.hold { full = true }"
t.file("big.cpp", source)
t.open "big.cpp"
t.settle()
t.eq(t.lua "return ned.syntax.state().version", nil, "no whole-file tree has landed")
local top = faces(0, 2000)
t.ok(tree_faces(top), "the top viewport has tree-sitter faces from its chunk: " .. top)

for _, place in ipairs({ { "line 600 of prose", "the comment" }, { "vec4 color300", "the raw string" } }) do
  local pos = offset(place[1])
  t.lua "ned.syntax.hold { full = true, chunks = true }"
  jump(pos)
  local before = faces(pos - 300, pos + 300)
  t.ok(before:find("syntax%-") ~= nil, "the syntax table paints " .. place[2] .. ": " .. before)
  t.lua "ned.syntax.hold { full = true }"
  t.settle()
  t.eq(faces(pos - 300, pos + 300), before, place[2] .. " keeps its faces when its chunk lands")
end

local tint = offset("vec4 tint200")
t.lua "ned.syntax.hold { full = true }"
jump(tint)
local shader_faces = faces(tint - 300, tint + 300)
t.ok(tree_faces(shader_faces), "the chunk paints the shader's GLSL: " .. shader_faces)
t.lua "ned.syntax.hold {}"
t.settle()
t.ok(t.lua "return ned.syntax.state().version" ~= nil, "the whole-file tree landed")
t.eq(faces(tint - 300, tint + 300), shader_faces, "the shader keeps its faces when the whole-file tree lands")

local fence = { "# Title\n\nSome text.\n\n```c\n" }
for i = 1, 300 do fence[#fence + 1] = ("int f%d(void) { return %d; } /* c */\n"):format(i, i) end
fence[#fence + 1] = "```\n\nMore *text*.\n"
-- Extra prose makes the document large enough to trigger chunk parsing.
for i = 1, 4000 do fence[#fence + 1] = ("\nParagraph %d of the notes, with *emphasis* and `code`.\n"):format(i) end
t.file("notes.md", table.concat(fence))
t.lua "ned.syntax.hold { full = true }"
t.open "notes.md"
t.settle()
local pos = offset("int f200")
jump(pos)
local chunk = faces(pos - 200, pos + 200)
t.eq(t.lua "return ned.syntax.state().version", nil, "no whole-file tree yet")
t.ok(chunk:find("syntax%-keyword") ~= nil, "the chunk paints the fence's C: " .. chunk)
t.lua "ned.syntax.hold {}"
t.settle()
t.ok(t.lua "return ned.syntax.state().version" ~= nil, "the whole-file tree landed")
t.eq(faces(pos - 200, pos + 200), chunk, "the fence keeps its faces when the whole-file tree lands")
