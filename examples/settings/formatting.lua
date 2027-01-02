-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- For Rust, try the language server first and fall back to the formatter.
ned.option.set("format.with", "server", { mode = "rust" })

-- Replace this path with your clang-format executable.
ned.opt.format.clang_format_program = "/usr/lib/llvm18/bin/clang-format"

-- With no selection, or with rustfmt or a project command, this formats the whole buffer.
ned.command.alias("format.prefer_external", "format.region", {
  args = { "formatter" },
  doc = "Prefer the external formatter, which may format the whole buffer.",
})
