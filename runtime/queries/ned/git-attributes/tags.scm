; SPDX-License-Identifier: GPL-3.0-or-later
; Copyright (C) 2026 Vostranox

((attributes_line (pattern) @name) @definition.macro
 (#match? @name "^\\[attr\\].+")
 (#offset! @name 0 6 0 0))
