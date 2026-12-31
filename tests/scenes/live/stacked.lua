-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term, proc
-- size: 100x24

-- The focused Live panel stacks above the project tree and shows agent and job states.

local t = ned.test
t.scheme "ned-adv360"
t.eq(t.proc.run("sh", "-c", [[
  cd "$HOME" && test -z "$(ls -A)" && mkdir -p tree/src tree/docs work/auth work/docs work/review work/notes &&
  cd tree &&
  printf '[package]\nname = "tree"\n' > Cargo.toml && printf '# Tree\n' > README.md &&
  printf 'fn main() {}\n' > src/main.rs && printf 'pub mod auth;\n' > src/lib.rs &&
  printf 'guide\n' > docs/guide.md
]]).code, 0, "the fixture, in an empty home (render the scene with `cargo xtask png`)")
local home = t.lua [[ return ned.env.get("HOME") ]]
t.lua [[ ned.opt.project.root_markers = { "Cargo.toml" } ]]
t.lua [[ ned.opt.modeline.path = "name" ]]
t.open(home .. "/tree/src/main.rs")
t.lua [[ main = ned.view.current() ]]
-- Open the tree first so Live goes above it.
t.lua [[ ned.spawn(function() ned.command.run("dir.side") end) ]]
t.settle()
t.lua(("_G.TREE, _G.WORK = %q, %q"):format(home .. "/tree", home .. "/work"))
t.lua [[
  ned.spawn(function()
    local function agent(kind, project, state, reason)
      local dir = WORK .. "/" .. project
      local a = ned.agents.start { kind = kind, argv = { "sleep", "600" }, cwd = dir, project = dir,
                                   placement = "hidden", wait = false }
      if state then a:report { state = state, reason = reason } end
      return a
    end
    agent("codex", "auth", "blocked", "Edit src/auth.rs (permission)")
    agent("claude", "docs", "working", "Bash cargo test")
    _G.review = agent("claude", "review", "working")
    agent("claude", "notes", "idle")
    _G.build = ned.terminal.open { name = "build", cmd = { "sh", "-c", "exit 0" }, cwd = TREE, placement = "hidden" }
  end)
]]
t.settle()
t.ok(t.term.wait_exit(t.lua [[ return build:buffer().name ]], 10000), "the build finished")
local function run(cmd)
  t.lua(([[ned.spawn(function() ned.command.run(%q) end)]]):format(cmd))
  t.settle()
end
run "live.side_focus"
run "list.first"
run "list.next"
-- Start these last so their displayed times match across renders.
t.lua [[
  review:report { state = "idle", reason = "Stop" }
  ned.terminal.open { name = "server", cmd = { "sleep", "600" }, cwd = TREE, placement = "hidden" }
]]
t.settle()
