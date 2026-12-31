-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: pointer

-- Nested prompts pass answers along the chain and restore the parent's selection on cancellation.

local t = ned.test
t.scheme "ned-adv360"
t.file(".project", "")
t.file("main.txt", "the main answer\n")
t.file("src/alpha.rs", "fn alpha() {}\n")
t.file("src/beta.rs", "fn beta() {}\n")
t.file("src/gamma.rs", "fn gamma() {}\n")
t.lua [[ ned.opt.prompt.layout = "list" ]]

local function prompts()
  return t.lua [[
    local n = 0
    for _, v in ipairs(ned.view.list()) do
      if v.role == "prompt" then n = n + 1 end
    end
    return n
  ]]
end

local function window()
  return t.lua "return ned.window.current().buffer.name"
end

local function session(field)
  return t.lua(string.format("local s = ned.picker.session() return s and s.%s", field))
end

t.resize(128, 24)
t.keys "C-x C-f"
t.type "src/"
t.settle()
t.keys "ESC SPC s a"
t.settle()
t.eq(session "input", "src/", "the project files open with the file prompt's input, relative to the project")
t.eq(prompts(), 2, "the file prompt stays under it")
t.ok(t.screen():find("Find file › Find file in", 1, true), "the child names the file prompt")
t.ok(not t.screen():find("Find file: ", 1, true), "the outer prompt is hidden")
t.keys "M-x"
t.type "project.find_file"
t.settle()
t.keys "RET"
t.settle()
t.eq(session "input", "src/", "M-x's prompt is transparent: the command's prompt takes the input")
-- Long temporary paths would shorten the chain.
t.resize(300, 24)
t.settle()
t.ok(t.screen():find("Find file › Find file in [^\n]* › Find file in"), "three levels: " .. t.screen())
t.type "gam"
t.settle()
t.eq(session "current", "src/gamma.rs", "the innermost filters")
t.keys "RET"
t.settle()
t.eq(window(), "gamma.rs", "the innermost's answer is visited")
t.eq(prompts(), 0, "the whole chain resolved")
t.ok(t.echo() ~= "Cancelled", "the waiting commands ended quietly")

t.keys "C-x C-f"
t.type "et"
t.settle()
t.keys "<down>"
t.settle()
local before = session "current"
t.eq(before, "beta.rs", "the candidate the motions left current")
t.keys "M-x"
t.settle()
t.ok(t.screen():find("Find file › Run command", 1, true), "M-x opens over the file prompt")
t.keys "C-g"
t.settle()
t.eq(prompts(), 1, "C-g closed only the child")
t.ok((session "input"):find("/src/et$"), "the parent keeps its input")
t.eq(session "current", before, "and its current candidate")
t.ok(t.echo() ~= "Cancelled", "stepping back says nothing")
t.ok(t.buffer("completions"):find("beta.rs", 1, true), "its rows show again")

t.keys "ESC SPC s a"
t.settle()
t.eq(prompts(), 2)
t.keys "ESC ESC"
t.settle()
t.eq(prompts(), 1, "two escapes left the child only")
t.eq(session "current", before, "the parent's candidate stays")

t.keys "M-x"
t.type "help.describe_function"
t.settle()
t.keys "RET"
t.settle()
local carried = session "input"
t.ok(carried:find("et$"), "describe-function takes the input: " .. carried)
for _ = 1, #carried do
  t.keys "<backspace>"
end
t.eq(session "input", "", "the carried input deleted")
t.type "file.find"
t.settle()
t.keys "RET"
t.settle()
t.ok((t.buffer "Help" or ""):find("file.find", 1, true), "the help shows")
t.eq(prompts(), 1, "the file prompt stays open")
t.ok((session "input"):find("/src/et$"), "with its input")
t.keys "M-x"
t.type "help.describe_key"
t.settle()
t.keys "RET"
t.settle()
t.keys "C-x b"
t.settle()
t.ok((t.buffer "Help" or ""):find("buffer.switch", 1, true), "describe_key describes the key")
t.eq(prompts(), 1, "and leaves the file prompt open")
t.ok((session "input"):find("/src/et$"), "with its input")

t.keys "M-x"
t.settle()
t.eq(prompts(), 2)
t.keys "C-]"
t.settle()
t.eq(prompts(), 0, "C-] closed every prompt of the chain")

local ok, err = t.config [[
  ned.command.define("test.peek", {
    doc = "Show the prompt it was started from, then end its chain.",
    flags = { "launcher" },
    run = function(cx)
      local parent = ned.prompt.parent()
      ned.message(parent.label .. "|" .. parent.input .. "|" .. parent.depth)
      ned.prompt.resolve()
    end,
  })
  ned.keymap.set("global", "<f7>", "test.peek")
]]
t.ok(ok, err)
local shown = window()
t.keys "C-x b"
t.type "ma"
t.settle()
t.keys "<f7>"
t.settle()
t.eq(t.echo(), "Switch to: |ma|1", "the parent's label, input and depth")
t.eq(prompts(), 0, "resolve() closed the chain")
t.eq(window(), shown, "and changed nothing else")

t.lua [[ ned.window.current():set_buffer(ned.buffer.get("gamma.rs")) ]]
local started = window()
t.keys "C-x C-f"
t.settle()
t.keys "M-m s a"
t.settle()
t.eq(prompts(), 2, "the project files open over the file prompt")
t.eq(session "input", "src/", "with its input, relative to the project")
t.type "alp"
t.settle()
t.keys "RET"
t.settle()
t.eq(window(), "alpha.rs", "the leader's command visits")
t.eq(prompts(), 0, "and resolves the chain")
t.keys "M-x"
t.type "jump.back"
t.keys "RET"
t.settle()
t.eq(window(), started, "one navigation, from where the chain's root started")

t.keys "C-x C-f"
t.type "zzz"
t.settle()
t.keys "M-x"
t.type "compile.here"
t.keys "RET"
t.settle()
t.keys "M-,"
t.settle()
local run_in = t.buffer("Minibuf-2") or ""
t.ok(run_in:find("Run in: ", 1, true) and not run_in:find("zzz", 1, true), "no carry left: " .. run_in)
t.keys "C-]"
t.settle()
t.eq(prompts(), 0)

local ok2, err2 = t.config [[
  local items = {}
  for i = 1, 40 do items[#items + 1] = string.format("item%02d", i) end
  ned.picker.define {
    name = "test.many", prompt = "Many: ", sort = "store",
    source = ned.source.static { name = "many", items = items },
  }
  ned.command.define("test.many", {
    doc = "Pick an item.",
    run = function(cx) ned.picker.open("test.many") end,
  })
  ned.command.define("test.fail", {
    doc = "Ask, then fail.",
    flags = { "launcher" },
    run = function(cx)
      ned.prompt.text { prompt = "Fail after: " }
      ned.user_error("the launcher failed")
    end,
  })
  ned.keymap.set("global", "<f5>", "test.many")
  ned.keymap.set("global", "<f8>", "test.fail")
]]
t.ok(ok2, err2)
t.keys "<f5>"
t.settle()
for _ = 1, 20 do
  t.keys "<down>"
end
t.settle()
local scrolled, current = t.buffer("completions"), session "current"
t.eq(current, "item21")
t.ok(not scrolled:find("item01", 1, true), "scrolled past the first rows")
t.keys "M-x"
t.settle()
t.keys "C-g"
t.settle()
t.eq(t.buffer("completions"), scrolled, "C-g: the rows as they were, scroll included")
t.eq(session "current", current)
t.keys "<f8>"
t.settle()
t.type "x"
t.keys "RET"
t.settle()
t.eq(prompts(), 1, "the failed launcher leaves its parent open")
t.eq(t.buffer("completions"), scrolled, "with its rows")
t.eq(session "current", current)
t.keys "C-g"
t.settle()

t.lua [[ ned.opt.prompt.keep_open = {} ]]
t.keys "C-x C-f <f1> x file.save RET"
t.settle()
t.ok(t.screen():find("file.save is a command", 1, true), t.screen())
t.eq(prompts(), 0, "direct help honours prompt.keep_open")
