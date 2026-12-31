-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Only the program gets a hidden line. A macro can record the lines on both sides of it.
local t = ned.test
t.area_keys()
local help = t.lua [[ return ned.command.describe("macro.start").doc ]]
t.ok(help:find("SSH", 1, true) and help:find("Windows", 1, true), help)
if t.windows or t.term.engine() ~= "ghostty" then return end

local function command(name, args)
  t.lua(("ned.spawn(function() ned.command.run(%q, %s) end)"):format(name, args and t.source(args) or "nil"))
  t.settle()
end

local function open(name, argv)
  t.lua(([[
    term = ned.terminal.open { name = %q, placement = "window", cmd = %s }
  ]]):format(name, t.source(argv)))
  t.ok(t.term.wait_screen(name, "ready>", 10000), name .. " started")
end

open("reader", t.script([[
  set -e
  stty icanon echo
  printf 'ready>'
  read first
  test "$first" = a
  stty -echo
  printf 'hidden>'
  read secret
  test "$secret" = zqé
  stty echo
  printf 'visible>'
  read last
  test "$last" = b
  stty -echo
  printf 'again>'
  read answer
  test "$answer" = x
  printf 'accepted'
]]))
command "macro.start"
t.term.type "a RET"
t.ok(t.term.wait_screen("reader", "hidden>", 10000), "the program hid its input")
t.eq(t.term.type("z q").bypassed, 0, "recording sends the keys through the dispatcher")
t.type "é"
t.keys "RET"
t.ok(t.term.wait_screen("reader", "visible>", 10000), "the program got the keys and the IME text")
t.term.type "b RET"
t.ok(t.term.wait_screen("reader", "again>", 10000), "the second hidden line")
command "macro.end"
t.eq(t.lua "return ned.macro.last()", "a RET b RET")
command("macro.name", { "login" })
command "macro.save"
local saved = t.term.bytes(t.lua [[ return ned.dirs.config .. "/macros.lua" ]])
t.ok(saved:find('ned.macro.define("login", "a RET b RET")', 1, true), saved)
t.ok(not saved:find("z q", 1, true) and not saved:find("é", 1, true), saved)

t.lua [[ term:set_state("copy") ]]
t.keys "<right>"

t.lua [[ term:set_state("passthrough"); ned.opt.terminal.typing_bypass = false ]]
command "macro.call"
t.expect_messages "Keyboard macro stopped: a password prompt takes typed keys only"
t.term.type "x RET"
t.ok(t.term.wait_screen("reader", "accepted", 10000), "only the typed answer reached the reader")
command "help.lossage"
local page = t.buffer "Help" or ""
t.ok(page:find("\n a ") and page:find("\n b "), page)
t.ok(page:find("\n <right> ", 1, true), page)
t.ok(not page:find("\n [zqx] ") and not page:find("é", 1, true), page)
local _, returns = page:gsub("\n RET ", "")
t.eq(returns, 2, page)

-- Interactive shells turn off echo while editing their own command lines.
local home = t.file("home/.bashrc", "PS1='ready> '\n"):match("^(.*)/%.bashrc$")
t.file("home/.zshrc", "PROMPT='ready> '\n")
t.file("home/.config/fish/config.fish", "function fish_prompt; echo -n 'ready> '; end\n")
t.lua(([[
  ned.opt.terminal.typing_bypass = true
  ned.env.set("HOME", %q)
  ned.env.set("ZDOTDIR", %q)
  ned.env.set("XDG_CONFIG_HOME", %q)
  ned.env.set("XDG_DATA_HOME", %q)
]]):format(home, home, home .. "/.config", home .. "/.local/share"))
for _, shell in ipairs { "bash", "zsh", "fish" } do
  local path = t.which(shell)
  if path then
    open(shell, { path, "-i" })
    command "macro.start"
    t.term.type "e c h o SPC o k RET"
    command "macro.end"
    t.eq(t.lua "return ned.macro.last()", "e c h o SPC o k RET", shell)
    t.ok(t.term.wait_screen(shell, "\nok\n", 10000), shell .. " ran the line")
    t.lua [[ term:kill() ]]
    t.settle()
  else
    print("term/password: no " .. shell .. " here")
  end
end
