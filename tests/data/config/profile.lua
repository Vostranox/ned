-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

ned.opt.keys.scheme = "ned-adv360"
ned.opt.frame.title = "ned"
ned.opt.terminal.default_target = "agents"

local picker_commands = {}
for _, command in ipairs {
  "buffer.switch", "file.find_project", "file.find_here", "file.recent", "file.locate", "project.find_file",
  "project.switch", "dir.zoxide", "dir.jump_dwim", "grep.project", "grep.here", "symbol.pick_project",
  "lsp.diagnostics_pick", "help.describe_command", "help.describe_option", "help.search", "git.log",
  "git.log_file", "git.log_line", "git.status_pick", "git.branches_pick", "git.stash_pick",
} do
  picker_commands[command] = "float"
end

ned.opt.set {
  prompt = { layout = "inline", max_rows = 20, command_layouts = picker_commands },
  lsp = {
    enable = false, format_on_save = false,
    diagnostics = false, diagnostics_inline = true, diagnostics_inline_position = "below",
  },
  keys = { key_hints = false },
  frame = { opacity = 100, decorations = true },
  font = { size = 11.0 },
}

ned.opt.terminal.shell = "/usr/bin/fish"
ned.filetype.add { ext = "fish", mode = "fish" }

if ned.os == "windows" then
  ned.opt.terminal.shell = "powershell.exe"
  ned.env.path_prepend("C:/Program Files/Git/bin")
  ned.env.path_prepend("C:/Program Files/Git/usr/bin")
end
if ned.os == "macos" then
  ned.env.path_prepend("/opt/homebrew/bin/")
end

for _, mode in ipairs { "code", "markdown" } do
  ned.mode.opt(mode).keys.mode_map = false
end

ned.mode.define_major("my-glsl", { parent = "slang", lighter = "Glsl" })
ned.mode.remap("my-glsl", "glsl")
ned.lsp.register { name = "glsl_analyzer", modes = { "my-glsl" }, cmd = { "glsl_analyzer" } }

ned.lsp.register {
  name = "clangd", modes = { "c", "cpp" }, cmd = { "/opt/llvm/bin/clangd", "--header-insertion=never" },
}
for language, checker in pairs { c = "c/c++-clang", ["c++"] = "c++-clang" } do
  ned.lsp.diagnostics.checker {
    name = checker,
    languages = { language == "c" and "c" or "cpp" },
    command = {
      "/opt/llvm/bin/clang", "-fsyntax-only", "-fno-color-diagnostics", "-fno-caret-diagnostics",
      "-fno-diagnostics-fixit-info", "-x", language, "-",
    },
  }
end

ned.keymap.set("global", "C-<backspace>", { cmd = "edit.kill_word", prefix = -1 })
ned.command.alias("user.kill_word_backward", "edit.kill_word", {
  prefix = -1, doc = "Kill the word before point; with a prefix argument, that many.",
})
