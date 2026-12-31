; SPDX-License-Identifier: GPL-3.0-or-later
; Copyright (C) 2026 Vostranox

(label name: (word) @name) @definition.label
(struc_declaration name: (word) @name) @definition.struct
(preproc_def name: (word) @name) @definition.constant
(preproc_function_def name: (word) @name) @definition.macro
(preproc_multiline_macro name: (word) @name) @definition.macro
