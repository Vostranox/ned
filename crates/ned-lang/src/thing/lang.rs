// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Match whole C and C++ node types so `preproc_def` skips `preproc_defined` in conditions.

use std::collections::HashMap;
use std::sync::LazyLock;

use super::{Check, DefunSpec, ListMotion, NodePred, SexpMotion, Structure, Tactic, Things};

pub fn builtin(name: &str) -> Option<&'static Structure> {
    BUILTIN.get(name)
}

const C_LISTS: &[&str] = &[
    "preproc_params",
    "preproc_if",
    "preproc_ifdef",
    "preproc_if_in_field_declaration_list",
    "preproc_ifdef_in_field_declaration_list",
    "preproc_if_in_enumerator_list",
    "preproc_ifdef_in_enumerator_list",
    "preproc_if_in_enumerator_list_no_comma",
    "preproc_ifdef_in_enumerator_list_no_comma",
    "preproc_parenthesized_expression",
    "preproc_argument_list",
    "attribute_declaration",
    "declaration_list",
    "parenthesized_declarator",
    "parenthesized_field_declarator",
    "parenthesized_type_declarator",
    "abstract_parenthesized_declarator",
    "compound_statement",
    "enumerator_list",
    "field_declaration_list",
    "parameter_list",
    "argument_list",
    "parenthesized_expression",
    "initializer_list",
    "subscript_designator",
    "subscript_range_designator",
    "string_literal",
    "system_lib_string",
    "template_parameter_list",
    "structured_binding_declarator",
    "template_argument_list",
    "condition_clause",
    "subscript_argument_list",
    "requirement_seq",
    "requires_parameter_list",
    "lambda_capture_specifier",
    "fold_expression",
];

const C_DEFUNS: &str = "^(?:class_specifier|compound_statement|enum_specifier|expression_statement\
                        |function_definition|namespace_definition|preproc_def|preproc_function_def\
                        |struct_specifier|type_definition|union_specifier)$";

const GLSL_DEFUNS: &str = "^(?:class_specifier|compound_statement|declaration|enum_specifier\
                           |expression_statement|function_definition|namespace_definition|preproc_def\
                           |preproc_function_def|struct_specifier|type_definition|union_specifier)$";

/// Everything but comments, the translation unit, and anonymous brackets and commas.
fn c_sexp() -> NodePred {
    NodePred::Not(Box::new(NodePred::Or(vec![
        NodePred::And(vec![
            NodePred::Named,
            NodePred::types(&["comment", "translation_unit"]),
        ]),
        NodePred::And(vec![
            NodePred::Anonymous,
            NodePred::Contains("[](),{}".to_owned()),
        ]),
    ])))
}

fn c_family(tactic: Tactic, remapped: bool) -> Structure {
    Structure {
        sexp: SexpMotion::Lists,
        lists: ListMotion::Things,
        things: Things {
            sexp: Some(c_sexp()),
            list: Some(NodePred::types(C_LISTS)),
            text: Some(NodePred::regex("comment|raw_string_literal")),
            sexp_default: None,
        },
        defun: Some(DefunSpec {
            pred: NodePred::RegexWith(C_DEFUNS.to_owned(), Check::CDefunValid),
            tactic,
            skip_semicolon: true,
            remapped,
        }),
    }
}

fn glsl() -> Structure {
    let mut structure = c_family(Tactic::TopLevel, false);
    let lists: Vec<&str> = C_LISTS.iter().copied().chain(["layout_qualifiers"]).collect();
    structure.things.list = Some(NodePred::types(&lists));
    if let Some(defun) = structure.defun.as_mut() {
        defun.pred = NodePred::RegexWith(GLSL_DEFUNS.to_owned(), Check::GlslDefunValid);
    }
    structure
}

fn rust() -> Structure {
    Structure {
        sexp: SexpMotion::Lists,
        lists: ListMotion::Things,
        things: Things {
            list: Some(NodePred::types(&[
                "token_tree_pattern",
                "token_tree",
                "attribute_item",
                "inner_attribute_item",
                "declaration_list",
                "enum_variant_list",
                "field_declaration_list",
                "ordered_field_declaration_list",
                "type_parameters",
                "use_list",
                "parameters",
                "bracketed_type",
                "array_type",
                "for_lifetimes",
                "tuple_type",
                "unit_type",
                "use_bounds",
                "type_arguments",
                "delim_token_tree",
                "arguments",
                "array_expression",
                "parenthesized_expression",
                "tuple_expression",
                "unit_expression",
                "field_initializer_list",
                "match_block",
                "block",
                "tuple_pattern",
                "slice_pattern",
            ])),
            ..Things::default()
        },
        defun: Some(nested_defun("(?:enum|function|impl|struct)_item")),
    }
}

fn go() -> Structure {
    Structure {
        sexp: SexpMotion::Lists,
        lists: ListMotion::Things,
        things: Things {
            list: Some(NodePred::types(&[
                "argument_list",
                "block",
                "field_declaration_list",
                "import_spec_list",
                "literal_value",
                "parameter_list",
                "parenthesized_expression",
                "parenthesized_type",
                "special_argument_list",
                "type_arguments",
                "type_parameter_list",
                "var_spec_list",
            ])),
            sexp_default: Some(NodePred::Check(Check::GoSwitchChild)),
            ..Things::default()
        },
        defun: Some(nested_defun("(?:function|method|type)_declaration")),
    }
}

fn zig() -> Structure {
    Structure {
        sexp: SexpMotion::Syntax,
        lists: ListMotion::Syntax,
        things: Things {
            text: Some(NodePred::regex("comment|(?:multiline_)?string")),
            ..Things::default()
        },
        // `declaration` anywhere in the type: function, variable and test declarations alike.
        defun: Some(nested_defun("declaration")),
    }
}

fn python() -> Structure {
    Structure {
        sexp: SexpMotion::Things,
        lists: ListMotion::PythonBlocks,
        things: Things {
            sexp: Some(NodePred::Not(Box::new(NodePred::Or(vec![
                NodePred::And(vec![
                    NodePred::Named,
                    NodePred::types(&["block", "comment", "module"]),
                ]),
                NodePred::And(vec![
                    NodePred::Anonymous,
                    NodePred::types(&["[", "]", "(", ")", ",", "{", "}"]),
                ]),
            ])))),
            list: Some(NodePred::types(&[
                "_list_pattern",
                "_tuple_pattern",
                "argument_list",
                "dict_pattern",
                "dictionary",
                "dictionary_comprehension",
                "generator_expression",
                "interpolation",
                "list",
                "list_comprehension",
                "list_pattern",
                "parameters",
                "parenthesized_expression",
                "parenthesized_list_splat",
                "set",
                "set_comprehension",
                "tuple",
                "tuple_pattern",
                "type_parameter",
            ])),
            text: Some(NodePred::regex("comment|string")),
            sexp_default: None,
        },
        defun: Some(nested_defun("(?:class|function)_definition")),
    }
}

fn shader(defuns: &str) -> Structure {
    Structure {
        sexp: SexpMotion::Things,
        lists: ListMotion::Syntax,
        things: Things {
            sexp: Some(NodePred::Not(Box::new(NodePred::Contains("[](),{}".to_owned())))),
            text: Some(NodePred::regex("comment|raw_string_literal")),
            ..Things::default()
        },
        defun: Some(DefunSpec {
            pred: NodePred::RegexWith(format!("^(?:{defuns})$"), Check::ShaderDefunValid),
            tactic: Tactic::TopLevel,
            skip_semicolon: true,
            remapped: true,
        }),
    }
}

fn lua() -> Structure {
    let function = NodePred::regex("function_declaration|function_definition");
    let loops = NodePred::regex("do_statement|for_statement|repeat_statement|while_statement");
    let keyword = NodePred::types(&[
        "and", "do", "else", "elseif", "end", "for", "function", "goto", "if", "in", "local", "not", "or",
        "repeat", "return", "then", "until", "while",
    ]);
    Structure {
        sexp: SexpMotion::Lists,
        lists: ListMotion::Things,
        things: Things {
            sexp: Some(NodePred::Or(vec![
                function.clone(),
                keyword,
                loops.clone(),
                NodePred::regex("arguments|parameters|parenthesized_expression|string|table_constructor"),
            ])),
            list: Some(NodePred::Or(vec![
                function,
                loops,
                NodePred::regex("arguments|parameters|table_constructor|parenthesized_expression"),
                NodePred::types(&["if_statement"]),
            ])),
            text: Some(NodePred::Or(vec![
                NodePred::types(&["comment"]),
                NodePred::regex("string"),
            ])),
            sexp_default: None,
        },
        defun: Some(nested_defun("function_de(?:clara|fini)tion")),
    }
}

fn bash() -> Structure {
    Structure {
        sexp: SexpMotion::Lists,
        lists: ListMotion::Things,
        things: Things {
            list: Some(NodePred::types(&[
                "arithmetic_expansion",
                "array",
                "brace_expression",
                "case_statement",
                "command_substitution",
                "compound_statement",
                "do_group",
                "expansion",
                "if_statement",
                "parenthesized_expression",
                "process_substitution",
                "string",
                "subshell",
                "test_command",
            ])),
            sexp_default: Some(NodePred::RegexWith(
                r"\$[{(]".to_owned(),
                Check::BashExpansionStart,
            )),
            text: Some(NodePred::types(&["comment", "heredoc_body"])),
            sexp: None,
        },
        defun: Some(nested_defun("function_definition")),
    }
}

fn toml() -> Structure {
    Structure {
        sexp: SexpMotion::Lists,
        lists: ListMotion::Things,
        things: Things {
            list: Some(NodePred::types(&["array", "inline_table"])),
            text: Some(NodePred::types(&["comment"])),
            ..Things::default()
        },
        defun: Some(nested_defun("table(?:_array_element)?")),
    }
}

fn yaml() -> Structure {
    Structure {
        sexp: SexpMotion::Syntax,
        lists: ListMotion::Things,
        things: Things {
            list: Some(NodePred::regex("block_mapping_pair|flow_sequence")),
            ..Things::default()
        },
        defun: Some(DefunSpec {
            pred: NodePred::regex("block_mapping_pair"),
            tactic: Tactic::TopLevel,
            skip_semicolon: false,
            remapped: true,
        }),
    }
}

fn nested_defun(pattern: &str) -> DefunSpec {
    DefunSpec {
        pred: NodePred::regex(pattern),
        tactic: Tactic::Nested,
        skip_semicolon: false,
        remapped: true,
    }
}

static BUILTIN: LazyLock<HashMap<&'static str, Structure>> = LazyLock::new(|| {
    HashMap::from([
        ("c", c_family(Tactic::TopLevel, true)),
        ("cpp", c_family(Tactic::Nested, true)),
        ("glsl", glsl()),
        ("rust", rust()),
        ("go", go()),
        ("zig", zig()),
        ("python", python()),
        (
            "hlsl",
            shader(
                "class_specifier|enum_specifier|function_definition|namespace_definition|preproc_def\
                 |preproc_function_def|struct_specifier|type_definition|union_specifier",
            ),
        ),
        (
            "slang",
            shader(
                "class_specifier|enum_specifier|extension_specifier|function_definition\
                 |init_declaration|interface_specifier|namespace_definition|preproc_def\
                 |preproc_function_def|property_declaration|struct_specifier|subscript_declaration\
                 |type_definition|union_specifier",
            ),
        ),
        ("lua", lua()),
        ("bash", bash()),
        ("toml", toml()),
        ("yaml", yaml()),
        (
            "json",
            Structure {
                sexp: SexpMotion::Json,
                ..Structure::syntax_only()
            },
        ),
        ("markdown", Structure::syntax_only()),
        (
            "cmake",
            Structure {
                defun: Some(nested_defun("(?:function|macro)_def")),
                ..Structure::syntax_only()
            },
        ),
        ("shaderlab", Structure::syntax_only()),
    ])
});
