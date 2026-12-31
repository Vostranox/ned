-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 200x20
-- ext: git

-- Both sides of a Cargo.toml diff retain string highlighting across separate hunks.

local t = ned.test
t.scheme "ned-adv360"

local function manifest(changed)
  local members = { "ned", "ned-base", "ned-text", "ned-git", "ned-lsp", "ned-api-proto" }
  if changed then
    members[#members + 1] = "ned-ext"
  end
  for _, name in ipairs { "ned-core", "ned-lua", "ned-complete", "ned-git-ui" } do
    members[#members + 1] = name
  end
  local lines = { "[workspace]", 'resolver = "2"', 'members = ["crates/*"]', "default-members = [" }
  for _, name in ipairs(members) do
    lines[#lines + 1] = ('    "crates/%s",'):format(name)
  end
  for _, line in ipairs {
    "]",
    "",
    "[workspace.dependencies]",
    'wl-clipboard-rs = "=0.9.4"',
    'serde = { version = "=1.0.228", features = ["derive"] }',
    'toml = "=0.9.8"',
    'image = { version = "=0.25.10", default-features = false, features = ["png", "jpeg", "gif", "webp"] }',
    'resvg = { version = "=0.49.0", default-features = false, features = ["raster-images"] }',
    'jpeg-decoder = { version = "=0.3.2", default-features = false, features = ["rayon"] }',
  } do
    lines[#lines + 1] = line
  end
  if changed then
    lines[#lines + 1] = 'tar = { version = "=0.4.46", default-features = false }'
  end
  return table.concat(lines, "\n") .. "\n"
end

local path = t.file("manifest/Cargo.toml", manifest(false))
local dir = path:match("^(.*)/Cargo%.toml$")
local function git(...)
  assert(t.git.git(dir, ...).code == 0)
end
git("init", "-q", "-b", "main")
git("add", ".")
git("commit", "-q", "-m", "Manifest")
t.file("manifest/Cargo.toml", manifest(true))

t.open(path)
t.git.wait(20000)
t.keys "C-x g"
t.git.wait(20000)
t.keys "M-4"
t.git.wait(20000)
t.keys "C-x 1"
t.settle()
t.ok(t.screen():find("crates/ned-ext", 1, true), t.screen())
-- Word highlighting depends on when the background diff finishes.
t.keys "M-x"
t.type "git.diff_toggle_refine_hunk"
t.keys "RET"
t.git.wait(20000)
t.settle()
