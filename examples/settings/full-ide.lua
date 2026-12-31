-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

ned.opt.lsp.enable = true
ned.opt.editing.inactive_regions = true   -- Dim excluded preprocessor branches
ned.opt.lsp.diagnostics = true
ned.opt.lsp.diagnostics_inline = true
ned.opt.lsp.diagnostics_inline_position = "sideline"  -- Right-align the current line's messages
ned.opt.lsp.inlay_hints = true            -- Show inferred types and parameter names
ned.opt.lsp.code_lens = true              -- Show actions above functions
ned.opt.lsp.at_point = true               -- Highlight occurrences and flag code actions
