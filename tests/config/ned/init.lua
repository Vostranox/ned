-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Port of adh-custom-post-init.el and adh-custom-pre-init.el. Only tests/config/init.lua runs.

ned.opt.net.proxy = { http = "proxy.example.com:8080",
                      https = "proxy.example.com:8080" }
ned.opt.keys.scheme = "ned-adv360"
ned.opt.font.family = "Iosevka Nerd Font Mono"
ned.opt.treesitter.exclude = { "cmake" }
ned.opt.treesitter.ensure = { "bash", "c", "cpp", "dockerfile", "json", "python", "yaml" }
ned.popup.match { kind = "man" }
if ned.os == "windows" then
  ned.opt.startup.directory = os.getenv("USERPROFILE") .. "\\"
end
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
  completion  = { style = "minimal", ui = "popup", keys = "tab_only" },
  prompt      = { layout = "inline", command_layouts = picker_commands },
  lsp         = {
    enable = false, format_on_save = false,
    diagnostics = false, diagnostics_inline = true, diagnostics_inline_position = "below",
  },
  git         = { gutter = false },
  editing     = { subwords = "off", auto_pairs = false },
  keymap      = { key_hints = false },
  frame       = { opacity = 100, decorations = true },
  ui          = { list_max_height = 20 },
  font        = { size = 11.0 },
}
ned.opt.shell.program = "/usr/bin/fish"

if ned.os == "windows" then
  ned.opt.shell.program = "powershell.exe"
  ned.opt.shell.args = { "-Command" }
  ned.env.path_prepend("C:/Program Files/Git/bin")
  ned.env.path_prepend("C:/Program Files/Git/usr/bin")
  ned.opt.git.program = "C:/Program Files/Git/bin/git.exe"
end
if ned.os == "macos" then
  ned.env.path_prepend("/opt/homebrew/bin/")
end

ned.mode.define_major("adh-glsl", { parent = "slang", lighter = "Glsl" })
ned.mode.remap("adh-glsl", "glsl")
ned.lsp.register { modes = { "adh-glsl" }, cmd = { "glsl_analyzer" } }
ned.lsp.register { modes = { "c", "cpp" }, cmd = { "/opt/llvm/bin/clangd", "--header-insertion=never" } }
ned.lsp.diagnostics.set_program("c-clang", "/opt/llvm/bin/clang")
