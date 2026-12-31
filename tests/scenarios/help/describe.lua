-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Help reports the active key, its owner and source in the window that requested it.
local t = ned.test
t.file(t.lua "return ned.dirs.config" .. "/keys/describe.lua", [[
return {
  areas = require "ned.keys.areas",
  options = { ["keys.leader_alt"] = "M-m" },
  initial_states = { plain = "normal", text = "normal", ["help-page"] = "special" },
  keymaps = { tools = { doc = "File commands." } },
  maps = {
    leader = { DEL = "view.page_down" },
    global = {
      ["C-c C-h"] = { keymap = "help-prefix" },
      ["C-x ."] = { cmd = "locus.previous", repeats = false },
      ["<f8>"] = { keymap = "tools" },
    },
    tools = {
      ["f"] = "project.find_file",
    },
  },
}
]])
t.scheme "describe"

local function help()
  return t.buffer "Help" or ""
end

t.keys "C-c C-h k <next>"
t.ok(help():find("<next> runs the command view.page_down (found in global, base class).", 1, true), help())
t.ok(help():find("view.page_down is a command of ned-edit.\n\nIt is bound to ", 1, true), help())
t.expect_screen "describe_key"

t.keys "C-c C-h c C-x ."
t.expect_echo "C-x . runs the command locus.previous (found in global, scheme class)"

t.keys "C-c C-h x locus.previous RET"
t.ok(help():find("It is bound to ", 1, true) and help():find("C-x . (global, scheme)", 1, true), help())
t.ok(help():find("Visit the previous location of the current locus list.", 1, true), help())

t.keys "C-c C-h v frame.opacity RET"
t.ok(help():find("frame.opacity is an option: an integer from 0 to 100.", 1, true), help())
t.ok(help():find("Value: 100 (the default, scope default)", 1, true), help())
t.lua [[ ned.option.set("frame.opacity", 90) ]]
t.keys "C-c C-h v frame.opacity RET"
t.ok(help():find("Value: 90 (set in t.lua:1, scope global)", 1, true), help())

t.keys "C-c C-h x server.unlink_cli RET"
t.ok(help():find("missing `ned`", 1, true) and help():find("whoever created them", 1, true), help())
t.keys "C-c C-h v server.autostart RET"
t.ok(help():find("LaunchAgent", 1, true) and help():find("registry key", 1, true), help())
t.keys "C-c C-h v exit.confirm RET"
t.ok(help():find("exit.query", 1, true) and help():find("save prompt alone", 1, true), help())

t.keys "C-c C-h w help.describe_key RET"
t.expect_echo "help.describe_key is on <f1> k, C-c C-h k"

t.keys "M-x help.describe_keymap RET global RET"
t.ok(help():find("<f8> +prefix File commands  %[scheme"), help())

t.keys "M-x help.describe_keymap RET tools RET"
t.ok(help():find("The keymap tools:", 1, true), help())
t.ok(help():find("project%.find_file  %[scheme, [^\n]*/keys/describe%.lua:%d+%]"), help())

local mode = t.lua "return ned.buffer.current().mode"
local off = "; the major mode " .. mode .. "'s map is off here (keys.mode_map)"
t.lua(('ned.option.set("keys.mode_map", false, { mode = %q })'):format(mode))
t.keys "C-c C-h k <next>"
t.ok(help():find("<next> runs the command view.page_down (found in global, base class)" .. off, 1, true), help())
t.keys "C-c C-h w help.describe_key RET"
t.expect_echo("help.describe_key is on <f1> k, C-c C-h k" .. off)
