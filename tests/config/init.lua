-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The loadable subset of the Emacs configuration in ned/init.lua.
ned.opt.set {
  modeline = { position = true },
  notify = { timeout_ms = 5000 },
  keys = { echo_keystrokes_ms = 500 },
  window = { split_width_threshold = 160 },
  perf = { trace_ms = 100 },
}
ned.popup.match { kind = "man" }
ned.opt.project.root_markers = { ".git", ".project", "Cargo.toml" }

if ned.os == "windows" then
  ned.env.set("NED_START_DIR", os.getenv("USERPROFILE") .. "\\")
  ned.env.path_prepend("C:/Program Files/Git/bin")
  ned.env.path_prepend("C:/Program Files/Git/usr/bin")
end
if ned.os == "macos" then
  ned.env.path_prepend("/opt/homebrew/bin/")
end

ned.mode.define_major("adh-glsl", { parent = "slang", lighter = "Glsl" })
ned.mode.remap("adh-glsl", "glsl")

local sub
ned.option.define {
  name = "user.announce_saves", type = ned.t.bool, default = false,
  doc = "Say in the echo area which buffer is about to be saved.",
  apply = function(on)
    if on and not sub then
      sub = ned.on("buffer.pre_save", function(ev) ned.message("Saving %s", ev.buffer.name) end)
    elseif not on and sub then
      sub:remove()
      sub = nil
    end
  end,
}
ned.opt.user.announce_saves = true

require("user.keys")
