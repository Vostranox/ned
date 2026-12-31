-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Compilation passwords stay masked and out of key history and macros.

local t = ned.test
t.area_keys()
local ok, err = t.config [[
  ned.env.set("SHELL", "/bin/sh")
  ned.keymap.set("global", "<f6>", "compile.send_input")
  heard = {}
  ned.on("buffer.changed", function(ev)
    if ev.buffer.name:find("^Minibuf") then
      heard[#heard + 1] = ev.buffer:text()
    end
  end)
]]
t.ok(ok, err)

local function wait_for(ready, what)
  for _ = 1, 1000 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what .. "\n" .. t.screen())
end

t.lua [[ ned.kill.new("kept") ]]
t.lua [[ ned.compile.run { command = "sh -c 'printf \"[sudo] password for me: \"; read x; echo got $x'" } ]]
wait_for(function()
  return t.buffer("compile"):find("password for me: $") ~= nil
end, "the password prompt")

t.keys "<f3>"
t.keys "<f6>"
t.settle()
t.type "zqzq"
t.settle()
t.eq(t.buffer("Minibuf-1"), "Password: ****", "the prompt's buffer holds stars only")
t.ok(not t.screen():find("zqzq", 1, true), t.screen())
t.keys "C-a C-k"
t.settle()
t.eq(t.buffer("Minibuf-1"), "Password: ", "the line is killed")
t.ok(not (t.lua "return ned.kill.get()" or ""):find("zq", 1, true),
  "the kill ring got no password: " .. tostring(t.lua "return ned.kill.get()"))
t.type "xqxq"
t.keys "RET"
wait_for(function()
  return t.buffer("compile"):find("\nCompilation finished at ", 1, true) ~= nil
end, "the footer")
t.ok(t.buffer("compile"):find("got xqxq\n", 1, true), "the job read the answer: " .. t.buffer("compile"))
t.ok(not t.buffer("compile"):find("password for me: xqxq", 1, true), "no terminal echo")

t.eq(t.lua "return table.concat(heard, '|')", "", "no hook heard of the answer")
for _, history in ipairs { "compile-input", "minibuffer" } do
  t.eq(t.lua(("return table.concat(ned.history.get(%q), '|')"):format(history)), "", history .. " keeps nothing")
end
if not t.windows then
  t.file("delayed", [[
echo preparing
while [ ! -f ready ]; do sleep .02; done
read -s -p "Password: " answer
echo; echo "length ${#answer}"
]])
  t.lua [[ ned.compile.run { command = "bash delayed" } ]]
  wait_for(function() return t.buffer("compile"):find("preparing\n", 1, true) end, "preparation")
  t.keys "<f6>"
  t.type "zqzqzqz"
  t.eq(t.buffer("Minibuf-1"), "Send input: zqzqzqz")
  t.file("ready", "")
  wait_for(function() return t.buffer("compile"):find("Password: $") end, "the delayed password prompt")
  t.eq(t.buffer("Minibuf-1"), "Password: *******", "the whole draft is now secret")
  t.keys "RET"
  wait_for(function() return t.buffer("compile"):find("\nCompilation finished at ", 1, true) end, "exit")
  t.ok(t.buffer("compile"):find("length 7", 1, true))
  t.eq(t.lua [[ return #ned.history.get("compile-input") ]], 0)
end
t.keys "<f4>"
t.settle()
t.eq(t.lua "return ned.macro.last()", t.windows and "<f6>" or "<f6> <f6>")
t.keys "<f1> l"
t.settle()
local lossage = t.buffer "Help" or ""
t.ok(lossage:find("<f6>", 1, true), "the lossage lists the keys around it: " .. lossage)
t.ok(not lossage:find("\n [zqx] "), "but none of the answer's: " .. lossage)

t.keys "M-x macro.name RET"
t.type "answering"
t.keys "RET"
t.settle()
t.keys "M-x macro.save RET"
t.settle()
local saved = io.open(t.lua "return ned.dirs.config .. '/macros.lua'")
local macros = saved and saved:read("a") or ""
if saved then
  saved:close()
end
t.ok(macros:find("answering", 1, true), "the macro is saved: " .. macros .. t.screen())
t.ok(not macros:find("[zx] q"), "without the answer: " .. macros)

if not t.windows then
  t.lua [[
    ned.compile.run {
      command = "bash -c 'printf \"Password: \"; read first; read -s -p \"Unlock the vault: \" answer; echo; echo received'"
    }
  ]]
  wait_for(function()
    return t.buffer("compile"):find("Password: $") ~= nil
  end, "the first question")
  t.lua [[ ned.compile.send_input("apricot") ]]
  wait_for(function()
    return t.buffer("compile"):find("Unlock the vault: $") ~= nil
  end, "the hidden question")
  t.keys "<f6>"
  t.type "blueberry"
  t.settle()
  t.eq(t.buffer("Minibuf-1"), "Password: *********", "the terminal asks for hidden input")
  t.keys "RET"
  wait_for(function()
    return t.buffer("compile"):find("\nreceived\n", 1, true) ~= nil
  end, "the answer")
  t.ok(not t.buffer("compile"):find("apricot", 1, true))
  t.ok(not t.buffer("compile"):find("blueberry", 1, true))
  t.eq(t.lua [[ return #ned.history.get("compile-input") ]], 0)

  wait_for(function()
    return t.buffer("compile"):find("\nCompilation finished at ", 1, true) ~= nil
  end, "the hidden question's footer")
  t.lua [[ ned.compile.run { command = "printf 'Text: '; IFS= read -r line; echo length-${#line}" } ]]
  wait_for(function()
    return t.buffer("compile"):find("Text: $") ~= nil
  end, "the line reader")
  local refusal = t.lua [[
    local ok, err = pcall(ned.compile.send_input, string.rep("é", 2048))
    return ok and "" or tostring(err)
  ]]
  local limit = tonumber(refusal:match("at most (%d+) bytes"))
  t.ok(limit == 4095 or limit == 1023, refusal)
  t.lua(([[ ned.compile.send_input(string.rep("a", %d)) ]]):format(limit))
  local expected = "Text: " .. string.rep("a", limit) .. "\nlength-" .. limit .. "\n"
  wait_for(function()
    return t.buffer("compile"):find(expected, 1, true) ~= nil
  end, "exactly one full line")
  wait_for(function()
    return t.buffer("compile"):find("\nCompilation finished at ", 1, true) ~= nil
  end, "the line reader's footer")

  t.lua [[
    ned.on("compile.started", function()
      local ok, err = pcall(ned.compile.send_input, "first\n" .. string.rep("x", 5000))
      early_refusal = ok and "" or tostring(err)
      ned.compile.send_input("next")
    end, { once = true, texts = { "special" } })
    ned.compile.run { command = "read line; echo accepted-$line" }
  ]]
  wait_for(function()
    return t.buffer("compile"):find("\naccepted-next\n", 1, true) ~= nil
  end, "only the next submission")
  local notice = "at most " .. limit .. " bytes in one line. Nothing was sent."
  wait_for(function()
    return (t.lua "return early_refusal" or ""):find(notice, 1, true)
      or (t.buffer("Messages") or ""):find(notice, 1, true)
  end, "the startup refusal")

  t.lua [[ ned.compile.run { command = "printf 'Word: '; read word; echo got-$word" } ]]
  wait_for(function() return t.buffer("compile"):find("Word: $") end, "an ordinary question")
  t.keys "<f3> <f6> o k RET"
  wait_for(function() return t.buffer("compile"):find("got-ok\n", 1, true) end, "the ordinary answer")
  t.keys "<f4>"
  t.eq(t.lua "return ned.macro.last()", "<f6> o k RET", "an ordinary answer stays in the macro")
  t.eq(t.lua [[ return ned.history.get("compile-input")[1] ]], "ok")
end
