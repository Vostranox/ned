-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 100x16
-- ext: proc

-- Trust review highlights a trailing space as the only change to the task command.

local t = ned.test
t.scheme "ned-adv360"

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s"):format(what, t.screen()))
end

local function tasks(dir)
  return t.lua(("local p = ned.project.info(%q) return p and #p.tasks"):format(dir))
end

-- The render's home gives the project a stable ~/test path.
local src = t.lua [[ return ned.env.get("HOME") ]] .. "/test"
local function write(file, text)
  local f = assert(io.open(src .. "/" .. file, "w"))
  f:write(text)
  f:close()
end
t.eq(t.proc.run("sh", "-c", [[cd "$HOME" && test -z "$(ls -A)" && mkdir -p test/.ned && touch test/.project]]).code,
  0, "an empty home (render the scene with `cargo xtask png`)")
write(".ned/project.toml", '[[tasks]]\nname = "run"\ncmd = "make && ./exe"\n')
write("main.c", "int main(void) { return 0; }\n")
write("util.c", "int util;\n")
t.open(src .. "/main.c")
wait_for(function() return t.screen():find("Trust .ned/project.toml of test? (M-y, M-n, M-v view)", 1, true) end,
  "the question")
t.keys "M-y"
wait_for(function() return tasks(src) == 1 end, "the trusted task")
write(".ned/project.toml", '[[tasks]]\nname = "run"\ncmd = "make && ./exe "\n')
t.open(src .. "/util.c")
wait_for(function() return tasks(src) == 0 end, "the changed task held back")
t.keys "M-x project.review_trust RET"
wait_for(function() return t.buffer("project trust: test") ~= nil end, "the review")
t.lua [[ ned.spawn(function() ned.command.run("window.delete_others") end) ]]
t.settle()
t.lua [[ ned.message("") ]]
t.settle()
