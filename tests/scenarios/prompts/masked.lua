-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Masked answers stay out of hooks, command history and repeat arguments.

local t = ned.test
t.scheme "ned-adv360"
local ok, err = t.config [[
  ned.command.define("test.secret", {
    doc = "Read a secret and insert its length.",
    run = function(cx)
      local secret = ned.prompt.text { prompt = "Password: ", masked = true, history = "secrets" }
      cx.buffer:insert("<" .. #secret .. ">")
    end,
  })
  ned.keymap.set("global", "<f5>", "test.secret")
  ned.command.define("test.pin", {
    doc = "Read a PIN as an argument and insert its length.",
    args = { { text = "PIN: ", masked = true } },
    run = function(cx, pin) cx.buffer:insert("[" .. #pin .. "]") end,
  })
  ned.keymap.set("global", "<f6>", "test.pin")
  ned.command.define("test.peek", {
    doc = "Show the input of the prompt it was started from.",
    flags = { "launcher" },
    run = function(cx) ned.message("input: [" .. ned.prompt.parent().input .. "]") end,
  })
  ned.keymap.set("global", "<f7>", "test.peek")
  ned.command.define("test.mark", {
    doc = "Insert the mark it reads.",
    args = { { text = "Mark: " } },
    run = function(cx, mark) cx.buffer:insert(mark) end,
  })
  ned.keymap.set("global", "<f9>", "test.mark")
  ned.keymap.set("global", "<f10>", "command.history_pick")
  heard = {}
  ned.on("buffer.changed", function(ev)
    if ev.buffer.name:find("^Minibuf") then
      heard[#heard + 1] = ev.buffer:text()
    end
  end)
]]
t.ok(ok, err)

t.keys "<f5>"
t.settle()
t.type "hunter2"
t.settle()
t.ok(t.screen():find("\n%*%*%*%*%*%*%*[^\n]* Password"), "the input shows as stars: " .. t.screen())
t.ok(not t.screen():find("hunter2", 1, true), "never as itself")
t.eq(t.buffer("Minibuf-1"), "Password: *******", "nor does its buffer hold it")
t.eq(t.lua "return #heard", 0, "no hook hears of the secret's edits: " .. tostring(t.lua "return table.concat(heard, '|')"))
t.keys "C-x C-f"
t.settle()
t.ok((t.buffer("Minibuf-2") or ""):find("^… › Find file: "), "the secret prompt is elided: " .. t.screen())
t.ok(not (t.buffer("Minibuf-2") or ""):find("hunter2", 1, true), "without the secret: " .. t.screen())
t.keys "C-g"
t.settle()
t.keys "<f7>"
t.settle()
t.expect_messages("input: %[%]")
t.keys "RET"
t.settle()
t.expect_text("scratch", "<7>", "the command got the text")
t.eq(t.lua [[ return #ned.history.get("secrets") ]], 0, "no history keeps it")
t.keys "<f1> l"
t.settle()
local lossage = t.buffer "Help" or ""
t.ok(lossage:find("<f5>", 1, true), "the lossage lists the keys typed around it: " .. lossage)
t.ok(not lossage:find("\n h ", 1, true) and not lossage:find("\n 2 ", 1, true), "but not the secret's: " .. lossage)

t.lua [[ ned.window.current():set_buffer(ned.buffer.get("scratch")) ]]
t.keys "<f6>"
t.settle()
t.type "1234"
t.settle()
t.eq(t.buffer("Minibuf-1"), "PIN: ****")
t.keys "RET"
t.settle()
t.expect_text("scratch", "[4]<7>", "a masked argument reads a secret too")

t.lua [[ ned.view.current():set_selections { 0 } ]]
t.keys "<f9>"
t.settle()
t.type "="
t.keys "RET"
t.settle()
t.expect_text("scratch", "=[4]<7>")
local layout = t.lua "return ned.opt.prompt.layout"
t.lua [[ ned.opt.prompt.layout = "list" ]]
t.keys "<f10>"
t.settle()
t.ok(t.screen():find('test.mark "="', 1, true), "the plain command is listed: " .. t.screen())
t.ok(not t.screen():find("test.pin", 1, true) and not t.screen():find("1234", 1, true),
  "the masked one is not: " .. t.screen())
t.keys "C-g"
t.settle()
t.lua(("ned.opt.prompt.layout = %q"):format(layout))
t.lua [[ local b = ned.buffer.get("scratch"); b:delete(0, 1); ned.view.current():set_selections { 3 } ]]

-- Submitting in the same batch destroys the prompt buffer before edit delivery.
t.lua [[
  changed, gone = {}, {}
  ned.on("buffer.changed", function(ev)
    local into = pcall(function() return ev.buffer:text() end) and changed or gone
    for i = 1, ev.changes:count() do
      into[#into + 1] = ev.changes:text(i)
    end
  end)
  ned.command.define("test.plain", {
    doc = "Read a text and insert it.",
    run = function(cx) cx.buffer:insert(ned.prompt.text { prompt = "Text: " }) end,
  })
  ned.keymap.set("global", "<f8>", "test.plain")
]]
t.keys "<f8>"
t.settle()
t.keys "q z RET"
t.settle()
local plain = t.lua "return table.concat(gone, '|')"
t.ok(plain:find("q", 1, true), "a plain prompt's edits typed ahead arrive after its buffer is gone: " .. plain)
t.lua [[ changed, gone = {}, {} ]]
t.keys "<f6>"
t.settle()
t.keys "q z 7 q RET"
t.settle()
t.expect_text("scratch", "[4]qz[4]<7>")
local seen = t.lua "return table.concat(changed, '|') .. '|' .. table.concat(gone, '|')"
t.ok(not seen:find("[qz]"), "no hook read the secret typed ahead of its RET: " .. seen)

for _, run in ipairs { "<f6>", "M-x test.pin RET" } do
  t.lua [[ ned.view.current():set_selections { 0 } ]]
  t.keys "<f9> = RET"
  t.settle()
  local marked = t.buffer "scratch"
  t.lua [[ ned.view.current():set_selections { 0 } ]]
  t.keys(run)
  t.settle()
  t.eq(t.buffer("Minibuf-1"), "PIN: ")
  t.type "1234"
  t.keys "RET"
  t.settle()
  t.expect_text("scratch", "[4]" .. marked)
  t.lua [[ ned.view.current():set_selections { 0 } ]]
  t.keys "M-x command.repeat RET"
  t.settle()
  t.eq(t.buffer("scratch"), "=[4]" .. marked, run .. " did not repeat the PIN")
end
