; SPDX-License-Identifier: GPL-3.0-or-later
; Copyright (C) 2026 Vostranox

(proc_declaration
  name: [(identifier) @name (accent_quoted) @name (exported_symbol (_) @name)]) @definition.function
(func_declaration
  name: [(identifier) @name (accent_quoted) @name (exported_symbol (_) @name)]) @definition.function
(iterator_declaration
  name: [(identifier) @name (accent_quoted) @name (exported_symbol (_) @name)]) @definition.function
(converter_declaration
  name: [(identifier) @name (accent_quoted) @name (exported_symbol (_) @name)]) @definition.function
(method_declaration
  name: [(identifier) @name (accent_quoted) @name (exported_symbol (_) @name)]) @definition.method
(macro_declaration
  name: [(identifier) @name (accent_quoted) @name (exported_symbol (_) @name)]) @definition.macro
(template_declaration
  name: [(identifier) @name (accent_quoted) @name (exported_symbol (_) @name)]) @definition.macro
(type_declaration (type_symbol_declaration
  name: [(identifier) @name (accent_quoted) @name (exported_symbol (_) @name)])) @definition.type
