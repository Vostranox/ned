-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Linking the CLI is repeatable and never replaces an unrelated executable.

local t = ned.test
t.scheme "ned-adv360"

if t.lua [[ return ned.os ]] == "windows" then
  t.keys "M-x"
  t.type "server.link_cli"
  t.settle()
  t.keys "RET"
  t.settle()
  t.expect_echo "server.link_cli works on Linux and macOS only"
  return
end

local function folder_of(path)
  return path:match("^(.*)/[^/]*$")
end

local function link_into(folder)
  t.keys "M-x"
  t.type "server.link_cli"
  t.settle()
  t.keys "RET"
  t.settle()
  t.type(folder)
  t.settle()
  t.keys "RET"
  t.settle()
end

local links = folder_of(t.file("links/.keep", ""))
link_into(links)
t.expect_echo_match("^Linked .*/links/ned to .*/ned; remove .*/links/ned to undo it")
t.expect_echo_match("/links is not on your PATH: add `export PATH=")
t.ok(t.stat(links .. "/ned"), "the link is there")

link_into(links)
t.expect_echo_match("/links/ned links to this ned already")

local other = folder_of(t.file("other/ned", "a ned of the user's\n"))
link_into(other)
t.expect_echo_match("^No link made: .*/other/ned is a file, not this ned; remove it or choose another folder")
t.eq(t.stat(other .. "/ned").size, #"a ned of the user's\n", "the user's ned stays")

link_into("qzq")
t.expect_echo_match("^No link made: qzq is not a full path: type /… or ~/…")

t.keys "M-x"
t.type "server.unlink_cli"
t.settle()
t.keys "RET"
t.settle()
t.expect_echo_match("^No link to this ned in ~/%.local/bin or the folders of your PATH")
t.ok(t.stat(links .. "/ned"), "a link outside PATH stays")
