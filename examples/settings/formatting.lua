-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Use the language server instead of rustfmt.
ned.option.set("format.with", "server", { mode = "rust" })

-- Another clang-format than the one on your PATH
ned.opt.format.clang_format_program = "/usr/lib/llvm18/bin/clang-format"

-- With no selection, or with rustfmt or a project command, this formats the whole buffer.
ned.command.alias("format.prefer_external", "format.region", {
  args = { "formatter" },
  doc = "Prefer the external formatter, which may format the whole buffer.",
})
