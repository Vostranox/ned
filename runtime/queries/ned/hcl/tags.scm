; SPDX-License-Identifier: GPL-3.0-or-later
; Copyright (C) 2026 Vostranox

; The final label names the resource instance.
(block (string_lit (template_literal) @name) . (block_start)) @definition.section
(block (identifier) @name . (block_start)) @definition.section
(attribute . (identifier) @name) @definition.field
