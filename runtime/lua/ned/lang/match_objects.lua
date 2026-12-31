-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Grammar node types for structural selections.

return {
  types = {
    c = { "comment", "line_comment", "block_comment" },
    f = {
      "function_definition", "function_def", "macro_def", "function_item", "function_declaration",
      "method_definition", "method_declaration", "lambda_expression",
      "closure_expression", "arrow_function", "function_expression",
      "generator_function_declaration", "func_literal",
    },
    t = {
      "class_definition", "class_specifier", "class_declaration",
      "struct_specifier", "struct_item", "enum_specifier", "enum_item",
      "union_specifier", "union_item", "trait_item", "impl_item",
      "interface_declaration", "class", "type_declaration",
    },
    x = { "element", "script_element", "style_element" },
  },

  -- The innermost matching container supplies arguments (a) or entries (e).
  lists = {
    a = {
      "parameter_list", "parameters", "formal_parameters", "lambda_parameters",
      "closure_parameters", "argument_list", "arguments",
      "type_parameters", "type_parameter_list", "type_arguments",
    },
    e = {
      "initializer_list", "field_initializer_list", "array_expression",
      "tuple_expression", "tuple_pattern", "list", "tuple", "set",
      "dictionary", "object", "array",
    },
  },

  body_field = "body",

  -- Decorators wrap the definition. Attributes are its preceding siblings.
  decorated = { "decorated_definition", "template_declaration" },
  attributes = { "attribute_item" },
  test_comments = { "line_comment" },

  -- T selects an f node that matches a test name or has a test attribute.
  test_name = "^test_",
  go_test_name = "^(?:Test|Benchmark|Example|Fuzz)",
  test_attribute = [=[#\[(?:[[:alnum:]_]+::)?test\]]=],

  start_tags = { "start_tag", "script_start_tag" },
  end_tag = "end_tag",

  type_declaration = "type_declaration",

  -- Inside a pair, select just the key or value under the cursor.
  entry_pair = "pair",

  no_parser = { "json" },

  -- Search embedded languages first in these files.
  layer_hosts = { "markdown" },
}
