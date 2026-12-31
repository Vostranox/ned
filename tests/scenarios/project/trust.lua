-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Only trusted project files take effect. Editing a trusted file invalidates its approval.
-- ext: proc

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
  error(("timed out waiting for %s\n%s\n%s"):format(what, t.buffer("Messages") or "", t.buffer("ned-packages") or ""))
end

local function defined(command)
  return t.lua(("return ned.command.describe(%q) ~= nil"):format(command))
end

t.file("engine/.project", "")
t.file("engine/.ned/project.toml", [[
format = 1
name = "engine"

[options]
"files.editorconfig" = false

[mode.c.options]
"editing.tab_width" = 3

[env]
ENGINE_LEVEL = "14"
]])
local plugin = t.file("engine/tools/lua/tools.lua", "return 1"):match("^(.*)/lua/tools%.lua$")
local package_spec = ([[
ned.pkg.add { "file:" .. %q, lazy = { commands = { "engine.tools" } },
  config = function() ran_tools = true end }
]]):format(plugin)
t.file("engine/.ned/project.lua", [[
ned.command.define("engine.hello", { doc = "Greets.", run = function() ned.message("hello from engine") end })
]] .. package_spec)
local main = t.file("engine/src/main.c", "int main(void) { return 0; }\n")
local src = main:match("^(.*)/main%.c$")
t.open(main)
wait_for(function() return t.lua(("local p = ned.project.info(%q) return p and p.name"):format(src)) == "engine" end,
  "the project")

-- The trust prompt becomes the current buffer.
local function option(name)
  return t.lua(([[ return ned.option.get(%q, { buffer = ned.buffer.get("main.c") }) ]]):format(name))
end
t.eq(option("files.editorconfig"), true, "a safe option waits for the trust too")
t.expect_messages("^%[ned%] engine has untrusted project settings %(env, project%.lua%); M%-x project%.review_trust$")
t.eq(t.lua(("return #ned.project.info(%q).untrusted"):format(src)), 2)
t.ok(not defined("engine.hello"), "project.lua waits for trust")
wait_for(function()
  return t.screen():find("Trust .ned/project.toml and .ned/project.lua of engine? (M-y, M-n, M-v view)", 1, true)
end, "the question")
t.ok(not t.screen():find("untrusted setting", 1, true), "no lighter")

t.keys "M-v"
wait_for(function() return t.buffer("project trust: engine") ~= nil end, "the review")
local review = t.buffer("project trust: engine")
t.ok(review:find('ENGINE_LEVEL = "14"', 1, true), review)
t.ok(review:find('ned.command.define("engine.hello"', 1, true), review)
t.ok(review:find("Trusted, [lsp], [formatter] and [checker] replace the programs ned runs for their modes, and\n\z
  [env] reaches every process ned starts in the project.", 1, true), review)
t.keys "M-x project.trust RET"
t.expect_echo "Trusted the settings of engine (env, project.lua)"
t.eq(t.buffer("project trust: engine"), nil, "the review closes")
t.eq(option("files.editorconfig"), false, "a safe option applies once trusted")
t.eq(option("editing.tab_width"), 3, "so does a mode's, above the mode's own value")
wait_for(function() return defined("engine.hello") end, "project.lua's unit")
wait_for(function() return defined("engine.tools") end, "the project's lazy package")
t.keys "M-x engine.hello RET"
t.expect_echo "hello from engine"
t.eq(t.lua "return #ned.project.info().untrusted", 0)

t.file("engine/.ned/project.lua", [[
ned.command.define("engine.hello", { doc = "Greets.", run = function() ned.message("changed") end })
]] .. package_spec)
t.open(t.file("engine/src/util.c", "int util;\n"))
wait_for(function() return not defined("engine.hello") end, "the rollback of the changed project.lua")
wait_for(function() return t.screen():find("Trust .ned/project.lua of engine? (M-y, M-n, M-v view)", 1, true) end,
  "the question about the change")
t.keys "M-v"
wait_for(function() return t.buffer("project trust: engine") ~= nil end, "the review of the change")
review = t.buffer("project trust: engine")
t.ok(review:find("── .ned/project.lua (undecided): project.lua ── 1 change since trusted\n", 1, true), review)
t.ok(review:find('"changed"', 1, true) and not review:find("hello from engine", 1, true), "the file as it is now")
local woven = t.lua [[
  local rows = {}
  for _, d in ipairs(ned.decor.namespace("project-trust"):get(ned.buffer.get("project trust: engine"))) do
    if d.kind == "virtual_lines" then rows[#rows + 1] = d.text end
  end
  return table.concat(rows, "\n")
]]
t.ok(woven:find('"hello from engine"', 1, true), "the line it replaced woven in above it: " .. woven)
t.keys "M-x project.deny RET"
t.ok(not defined("engine.hello"), "denied code never runs")
t.ok(not defined("engine.tools"), "the lazy command went with project.lua")
t.eq(t.lua [[ return ned.pkg.info("tools") == nil and ran_tools == nil ]], true)

t.keys "M-x project.revoke_trust RET"
t.expect_messages("^Forgot 2 trust decisions about engine$")
t.eq(t.lua "return #ned.project.info().untrusted", 2)
