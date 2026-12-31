; SPDX-License-Identifier: GPL-3.0-or-later
; Copyright (C) 2026 Vostranox

(define (function_header name: (global_var) @name)) @definition.function
(global_type . (local_var) @name) @definition.type
(global_global . (global_var) @name) @definition.variable
