-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

ned.opt.prompt.float_scale = 1.1  -- Also scales the preview.
ned.opt.prompt.max_rows = 16      -- Limit the list when there's no preview.

ned.opt.picker.preview = "right"
-- Help pickers need their own entries to preview the selected page.
ned.opt.picker.command_previews = {
  ["help.describe_command"]  = "right",
  ["help.describe_function"] = "right",
  ["help.describe_option"]   = "right",
}

-- To put just the command picker back on the bottom line, uncomment this line.
-- ned.opt.prompt.command_layouts = { ["command.execute"] = "inline" }

-- To put every picker there, uncomment this line.
-- ned.opt.prompt.layout = "inline"
-- Your command entries still win. Live, agents and send targets keep their floats.
