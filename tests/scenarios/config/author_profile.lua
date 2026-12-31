-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The personal profile loads as init.lua with the expected platform settings.

local t = ned.test
t.scheme "emacs"

local f = assert(io.open("tests/data/config/profile.lua", "rb"))
local profile = f:read("a")
f:close()
local ok, err = t.config(profile)
t.ok(ok, err)

t.eq(t.lua [[ return require("ned.layouts").active() ]], "ned-adv360", "the key scheme")
t.eq(t.lua [[ return ned.option.get("frame.title") ]], "ned", "the window title")
t.eq(t.lua [[ return ned.option.get("prompt.layout") ]], "inline", "the prompts' layout")
t.eq(t.lua [[ return ned.option.get("lsp.diagnostics_inline_position") ]], "below", "where inline diagnostics show")
t.eq(t.lua [[ return ned.option.get("font.size") ]], 11.0, "the font size")
local shell = t.lua "return ned.os" == "windows" and "powershell.exe" or "/usr/bin/fish"
t.eq(t.lua [[ return ned.option.get("terminal.shell") ]], shell, "the terminal's shell")
t.eq(
  t.lua [[
    local layouts, missing = ned.option.get("prompt.command_layouts"), {}
    for _, command in ipairs {
      "buffer.switch", "file.find_project", "file.find_here", "file.recent", "file.locate",
      "project.find_file", "project.switch", "dir.zoxide", "dir.jump_dwim", "grep.project", "grep.here",
      "symbol.pick_project", "lsp.diagnostics_pick", "help.describe_command", "help.describe_option",
      "help.search", "git.log", "git.log_file", "git.log_line", "git.status_pick",
      "git.branches_pick", "git.stash_pick",
    } do
      if layouts[command] ~= "float" then missing[#missing + 1] = command end
    end
    return table.concat(missing, " ")
  ]],
  "",
  "the picker commands' prompts float"
)
t.eq(
  t.lua [[ return ned.option.get("prompt.command_layouts")["pin.list"] == nil ]],
  true,
  "a command the profile does not list keeps the usual layout"
)

t.file("x.vert", "void main() {}\n")
t.open "x.vert"
t.eq(t.lua [[ return ned.mode.current() ]], "my-glsl", "x.vert opens in my-glsl")
t.eq(t.lua [[ return ned.mode.derived_p("my-glsl", "slang") ]], true, "my-glsl derives from Slang")
t.eq(t.lua [[ return ned.option.get("keys.mode_map", { mode = "code" }) ]], false, "no major-mode keys in code")

t.file("words.txt", "one two three four five")
t.open "words.txt"
t.keys(t.documented_key("normal", "move.visual_line_end"))
t.keys "C-<backspace>"
t.expect_text("words.txt", "one two three four ")
t.keys(t.documented_key("global", "prefix.universal") .. " 3 C-<backspace>")
t.expect_text("words.txt", "one ")
t.eq(t.lua [[ return ned.help.describe("command", "user.kill_word_backward") ~= nil ]], true, "the alias")
