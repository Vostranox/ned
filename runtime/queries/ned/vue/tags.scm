; SPDX-License-Identifier: GPL-3.0-or-later
; Copyright (C) 2026 Vostranox

([
  (start_tag (tag_name) @_tag
    (attribute (attribute_name) @_attr
      [(attribute_value) @name (quoted_attribute_value (attribute_value) @name)]))
  (self_closing_tag (tag_name) @_tag
    (attribute (attribute_name) @_attr
      [(attribute_value) @name (quoted_attribute_value (attribute_value) @name)]))
] @definition.field
 (#eq? @_tag "slot")
 (#eq? @_attr "name"))
