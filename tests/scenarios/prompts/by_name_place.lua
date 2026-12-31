-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Commands run by name, repeated or invoked through Act target the original innermost prompt.

local t = ned.test
t.scheme "emacs"
local ok, err = t.config [[
  ned.command.define("test.secret", {
    doc = "Read a secret and keep it.",
    run = function() secret = ned.prompt.text { prompt = "Password: ", masked = true } end,
  })
  ned.command.define("test.plain", {
    doc = "Read a text and keep it.",
    run = function() answer = ned.prompt.text { prompt = "Text: " } end,
  })
  ned.command.define("test.mark", {
    doc = "Insert the mark it reads.",
    args = { { text = "Mark: " } },
    each = function(cx, sel, mark) sel:insert(mark) end,
  })
  ned.command.define("test.say", {
    doc = "Report the action.",
    run = function() ned.message("Action finished") end,
  })
  ned.command.define("test.slow_mark", {
    doc = "Insert a mark and wait on repeat.",
    flags = { "requires_writable" },
    run = function(cx)
      cx.buffer:insert("?")
      if cx.origin == "repeat" then
        ned.sleep(500)
        repeated_mark = true
      end
    end,
  })
  ned.keymap.set("prompt", "<f3>", "test.slow_mark")
  ned.keymap.set("global", "<f5>", "edit.insert_next_key")
  ned.keymap.set("global", "<f6>", "test.secret")
  ned.keymap.set("global", "<f7>", "test.plain")
  ned.keymap.set("global", "<f8>", "command.execute")
  ned.keymap.set("picker", "<f9>", "act.at_point")
  ned.keymap.set("global", "<f10>", "command.repeat")
  ned.keymap.set("global", "<f11>", "window.other")
  ned.keymap.set("prompt", "<f11>", "window.other")
  ned.keymap.set("global", "<f12>", "command.history_pick")
  ned.command.alias("test.kill_back", "edit.kill_word", { prefix = -1 })
  ned.keymap.set("global", "<f4>", "test.kill_back")
  ned.menu.define {
    name = "test.edit", title = "Edit",
    groups = { { title = "Text", { "k", "Kill word", command = "test.kill_back" } } },
  }
]]
t.ok(ok, err)

local function choose(command)
  t.keys "<f8>"
  t.type(command)
  t.settle()
end

local function run(command)
  choose(command)
  t.keys "RET"
  t.settle()
end

local function act(command)
  choose(command)
  t.keys "<f9> x"
  t.settle()
end

local function prompts()
  return t.lua [[
    local out = {}
    for _, v in ipairs(ned.view.list()) do
      if v.role == "prompt" then out[#out + 1] = v.buffer:text(0, v.buffer:len()) end
    end
    return table.concat(out, "|")
  ]]
end

local function close_all()
  for _ = 1, 4 do
    if prompts() ~= "" then
      t.keys "C-g"
      t.settle()
    end
  end
  t.eq(prompts(), "", "no prompt is left")
end

t.open(t.file("a.c", "one\ntwo\n"))
t.lua [[ ned.view.current():set_selections({ { mark = 0, head = 3 } }, { region = 'active' }) ]]
t.lua [[ ned.kill.new("zz") ]]

t.keys "<f6>"
t.type "ab"
for _, command in ipairs {
  "edit.kill_rectangle", "edit.copy_rectangle", "move.expression_forward", "move.group_out",
  "move.match_pair", "select.expression", "select.inside", "cursors.mark_next", "modal.normal_toggle",
} do
  run(command)
  t.expect_text("a.c", "one\ntwo\n")
  t.eq(
    t.lua [[
      for _, v in ipairs(ned.view.list()) do
        if v.role == "window" then
          local s = v:selections()
          return #s .. ":" .. s[1].mark .. "-" .. s[1].head
        end
      end
    ]],
    "1:0-3",
    command .. ": the file's selection"
  )
  t.ok(prompts():find("Password: ", 1, true), command .. ": the prompt stays open")
end
close_all()

t.keys "<f7>"
t.type "one two"
t.keys "<f4>"
t.eq(prompts(), "Text: one ", "the alias")
t.expect_text("a.c", "one\ntwo\n")
t.type "two"
t.lua [[ ned.menu.open("test.edit") ]]
t.keys "k"
t.settle()
t.eq(prompts(), "Text: one ", "the menu item")
t.expect_text("a.c", "one\ntwo\n")
close_all()
t.lua [[ ned.kill.new("zz") ]]

t.keys "<f7>"
t.type "out"
t.keys "<f6>"
t.type "in"
run "clipboard.paste"
t.eq(prompts(), "Text: out|Text › Password: ****", "by name")
act "edit.insert_next_key"
t.ok(t.screen():find("Insert key:", 1, true), t.screen())
t.keys "w"
t.settle()
t.eq(prompts(), "Text: out|Text › Password: *****", "Act")
t.keys "<f10>"
t.settle()
t.eq(prompts(), "Text: out|Text › Password: *******", "again")
t.expect_text("a.c", "one\ntwo\n")
close_all()
t.lua [[ ned.view.current():set_selections({ { mark = 8, head = 8 } }) ]]

t.keys "<f7>"
t.type "x"
choose "clipboard.paste"
t.keys "<f9> i"
t.settle()
t.eq(prompts(), "Text: xclipboard.paste", "act.insert")
t.expect_text("a.c", "one\ntwo\n")
close_all()

t.keys "<f7>"
t.type "out"
t.keys "<f11>"
t.eq(t.lua "return ned.view.current().role", "window")
act "clipboard.paste"
t.expect_text("a.c", "one\ntwo\nzz")
t.keys "<f11>"
run "clipboard.paste"
t.expect_text("a.c", "one\ntwo\nzzzz")
t.eq(prompts(), "Text: out", "the prompt left open")
t.keys "C-g"
t.settle()

local function gone(accept)
  for _, command in ipairs { "edit.insert_next_key", "clipboard.paste", "command.repeat" } do
    t.lua [[ task = ned.spawn(function() ned.prompt.text { prompt = "Password: ", masked = true } end) ]]
    t.settle()
    t.type "s"
    choose(command)
    t.lua "task:cancel()"
    t.settle()
    t.keys(accept)
    t.settle()
    t.expect_echo "The prompt was closed"
    t.eq(prompts(), "", command .. " reads nothing")
    t.expect_text("a.c", "one\ntwo\nzzzz")
  end
end
gone "RET"
gone "<f9> x"

act "test.say"
t.eq(prompts(), "")
t.expect_echo "Action finished"

t.lua [[ task = ned.spawn(function() ned.prompt.text { prompt = "Password: ", masked = true } end) ]]
t.settle()
choose "test.plain"
t.lua "task:cancel()"
t.settle()
t.keys "RET"
t.settle()
t.eq(prompts(), "Text: ")
close_all()

t.keys "x"
run "command.repeat"
t.expect_text("a.c", "one\ntwo\nzzzzxx")
choose "edit.kill_whole_line"
run "command.repeat"
t.expect_text("a.c", "one\ntwo\nzzzzxx")
t.ok(prompts():find("edit.kill_whole_line", 1, true), "the outer picker stays open: " .. prompts())
close_all()
t.keys "x"
run "command.repeat"
t.keys "<f8>"
t.settle()
t.ok(prompts() ~= "", "the palette opens again")
t.keys "C-g"
t.settle()
t.expect_text("a.c", "one\ntwo\nzzzzxxxx")

t.keys "<f8>"
t.type "test.mark"
t.settle()
t.keys "RET"
t.type "!"
t.keys "RET"
t.settle()
t.expect_text("a.c", "one\ntwo\nzzzzxxxx!")
t.keys "<f7>"
t.keys "<f12>"
t.settle()
t.type "test.mark"
t.settle()
t.keys "RET"
t.settle()
t.eq(prompts(), "Text: !", "history_pick")
t.expect_text("a.c", "one\ntwo\nzzzzxxxx!")
close_all()

t.keys "z"
t.lua [[ task = ned.spawn(function() ned.prompt.text { prompt = "Text: " } end) ]]
t.settle()
t.keys "<f3> <f10>"
t.eq(prompts(), "Text: ??", "the repeat is running in the prompt")
t.lua "task:cancel()"
t.advance(0)
t.eq(prompts(), "", "the prompt closed during the repeat")
t.eq(t.lua "return repeated_mark == true", false, "the repeat is still waiting")
t.advance(500)
t.eq(t.lua "return repeated_mark", true, "the repeat finished")
t.keys "<f10>"
t.expect_text("a.c", "one\ntwo\nzzzzxxxx!zz")
