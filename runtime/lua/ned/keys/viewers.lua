-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

ned.keymap.set_many("image", {
  ["+"]       = ned.cmd.image.zoom_in,
  ["="]       = ned.cmd.image.zoom_in,
  ["-"]       = ned.cmd.image.zoom_out,
  ["0"]       = ned.cmd.image.zoom_actual,
  ["s o"]     = ned.cmd.image.zoom_actual,
  ["s 0"]     = ned.cmd.image.reset,
  ["s w"]     = ned.cmd.image.zoom_fit,
  ["r"]       = ned.cmd.image.rotate,
  ["i +"]     = ned.cmd.image.zoom_in,
  ["i -"]     = ned.cmd.image.zoom_out,
  ["i r"]     = ned.cmd.image.rotate,
  ["n"]       = ned.cmd.image.next_file,
  ["p"]       = ned.cmd.image.previous_file,
  ["C-c C-c"] = ned.cmd.image.toggle_text,

  ["<remap> <ui.text_scale_adjust>"] = ned.cmd.image.zoom_adjust,
  ["<remap> <ui.text_scale_up>"]     = ned.cmd.image.zoom_in,
  ["<remap> <ui.text_scale_down>"]   = ned.cmd.image.zoom_out,
  ["<remap> <ui.text_scale_reset>"]  = ned.cmd.image.zoom_fit,
})

ned.keys.repeats {
  ["+"] = ned.cmd.image.zoom_adjust,
  ["-"] = ned.cmd.image.zoom_adjust,
  ["0"] = ned.cmd.image.zoom_adjust,
  ["="] = ned.cmd.image.zoom_adjust,
}

-- Keep the same toggle key in both views.
ned.keymap.set("image-as-text", "C-c C-c", ned.cmd.image.toggle_text)

ned.keymap.set_many("pdf", {
  ["n"]       = ned.cmd.pdf.next_page,
  ["p"]       = ned.cmd.pdf.previous_page,
  ["<next>"]  = ned.cmd.pdf.next_page,
  ["<prior>"] = ned.cmd.pdf.previous_page,
  ["SPC"]     = ned.cmd.pdf.scroll_up,
  ["DEL"]     = ned.cmd.pdf.scroll_down,
  ["<backspace>"] = ned.cmd.pdf.scroll_down,
  ["S-SPC"]   = ned.cmd.pdf.scroll_down,
  ["C-v"]     = ned.cmd.pdf.scroll_up,
  ["M-v"]     = ned.cmd.pdf.scroll_down,
  ["C-n"]     = ned.cmd.pdf.next_line,
  ["C-p"]     = ned.cmd.pdf.previous_line,
  ["<down>"]  = ned.cmd.pdf.next_line,
  ["<up>"]    = ned.cmd.pdf.previous_line,
  ["C-f"]     = ned.cmd.pdf.scroll_right,
  ["C-b"]     = ned.cmd.pdf.scroll_left,
  ["<right>"] = ned.cmd.pdf.scroll_right,
  ["<left>"]  = ned.cmd.pdf.scroll_left,
  ["M-<"]     = ned.cmd.pdf.first_page,
  ["M->"]     = ned.cmd.pdf.last_page,
  ["<home>"]  = ned.cmd.pdf.first_page,
  ["<end>"]   = ned.cmd.pdf.last_page,
  ["M-g g"]   = ned.cmd.pdf.goto_page,
  ["M-g M-g"] = ned.cmd.pdf.goto_page,
  ["W"]       = ned.cmd.pdf.fit_width,
  ["P"]       = ned.cmd.pdf.fit_page,
  ["+"]       = ned.cmd.pdf.zoom_in,
  ["="]       = ned.cmd.pdf.zoom_in,
  ["-"]       = ned.cmd.pdf.zoom_out,
  ["C-s"]     = ned.cmd.pdf.search,
  ["C-r"]     = ned.cmd.pdf.search_backward,

  -- Whatever keys you have for these also move or zoom the page.
  ["<remap> <move.down>"]            = ned.cmd.pdf.next_line,
  ["<remap> <move.up>"]              = ned.cmd.pdf.previous_line,
  ["<remap> <move.right>"]           = ned.cmd.pdf.scroll_right,
  ["<remap> <move.left>"]            = ned.cmd.pdf.scroll_left,
  ["<remap> <view.half_page_down>"]  = ned.cmd.pdf.scroll_up,
  ["<remap> <view.half_page_up>"]    = ned.cmd.pdf.scroll_down,
  ["<remap> <view.page_down>"]       = ned.cmd.pdf.scroll_up,
  ["<remap> <view.page_up>"]         = ned.cmd.pdf.scroll_down,
  ["<remap> <move.buffer_start>"]    = ned.cmd.pdf.first_page,
  ["<remap> <move.buffer_end>"]      = ned.cmd.pdf.last_page,
  ["<remap> <ui.text_scale_adjust>"] = ned.cmd.pdf.zoom_adjust,
  ["<remap> <ui.text_scale_up>"]     = ned.cmd.pdf.zoom_in,
  ["<remap> <ui.text_scale_down>"]   = ned.cmd.pdf.zoom_out,
  ["<remap> <ui.text_scale_reset>"]  = ned.cmd.pdf.fit_width,
})

ned.keys.repeats {
  ["+"] = ned.cmd.pdf.zoom_adjust,
  ["-"] = ned.cmd.pdf.zoom_adjust,
  ["0"] = ned.cmd.pdf.zoom_adjust,
  ["="] = ned.cmd.pdf.zoom_adjust,
}

-- pdf.searching keeps these keys local to the PDF that started the search.
ned.keymap.set_many("pdf-search", {
  ["C-s"] = { cmd = ned.cmd.pdf.search, when = "pdf.searching" },
  ["C-r"] = { cmd = ned.cmd.pdf.search_backward, when = "pdf.searching" },
  ["RET"] = { cmd = ned.cmd.pdf.search_end, when = "pdf.searching" },
})

ned.keymap.set_many("hex", {
  ["C-c C-c"]     = ned.cmd.hex.exit,
  -- This takes precedence over the global M-g prefix.
  ["M-g"]         = ned.cmd.hex.goto_offset,
  ["[printable]"] = ned.cmd.hex.self_insert,

  ["<remap> <file.save>"] = ned.cmd.hex.save,
  -- Ordinary undo treats the hex view as read-only.
  ["<remap> <undo.redo>"] = ned.cmd.hex.redo,
  ["<remap> <undo.undo>"] = ned.cmd.hex.undo,
})
