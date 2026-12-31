// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use super::{Engine, IndentSpec, RuleSet};
use crate::electric::Electric;

// Only the settings are needed at registration. Leave pattern compilation to the grammar worker.
macro_rules! rule_file {
    ($name:literal) => {{
        const SOURCE: &str = include_str!(concat!("../../../../runtime/indent/", $name, ".lua"));
        ($name, LazyLock::new(|| load(SOURCE)))
    }};
}

static RULE_FILES: [(&str, LazyLock<Arc<RuleSet>>); 11] = [
    rule_file!("c"),
    rule_file!("rust"),
    rule_file!("go"),
    rule_file!("zig"),
    rule_file!("hlsl"),
    rule_file!("slang"),
    rule_file!("sh"),
    rule_file!("cmake"),
    rule_file!("json"),
    rule_file!("lua"),
    rule_file!("toml"),
];

pub fn builtin(name: &str) -> Option<&'static IndentSpec> {
    BUILTIN.get(name)
}

pub fn rule_set(name: &str) -> Option<Arc<RuleSet>> {
    rule_file(name).map(|rules| Arc::clone(rules))
}

fn rule_file(name: &str) -> Option<&'static LazyLock<Arc<RuleSet>>> {
    RULE_FILES
        .iter()
        .find(|(file, _)| *file == name)
        .map(|(_, rules)| rules)
}

#[expect(
    clippy::expect_used,
    reason = "the rule files are part of the build; a unit test loads them all"
)]
fn load(source: &str) -> Arc<RuleSet> {
    Arc::new(RuleSet::from_lua(source).expect("a valid built-in rule table"))
}

fn electric(chars: &str) -> Electric {
    Electric {
        chars: chars.to_owned(),
        inhibit: false,
        can_reindent: true,
        c_labels: false,
    }
}

fn rules(table: &str, electric_chars: &str) -> IndentSpec {
    IndentSpec {
        engine: rule_file(table).map_or(Engine::None, Engine::Rules),
        offset: 4,
        tab_width: 4,
        use_tabs: false,
        electric: electric(electric_chars),
    }
}

const C_FAMILY: &str = "{}():;,#\n";

/// A colon reindents only `case`, `default` and access labels.
fn c_like(table: &str) -> IndentSpec {
    let mut spec = rules(table, C_FAMILY);
    spec.electric.c_labels = true;
    spec
}

fn rules_by(table: &str, offset: u32) -> IndentSpec {
    IndentSpec {
        offset,
        ..rules(table, "\n")
    }
}

static BUILTIN: LazyLock<HashMap<&'static str, IndentSpec>> = LazyLock::new(|| {
    HashMap::from([
        ("c", c_like("c")),
        ("cpp", c_like("c")),
        ("glsl", c_like("c")),
        ("hlsl", c_like("hlsl")),
        ("slang", c_like("slang")),
        ("rust", rules("rust", C_FAMILY)),
        (
            "go",
            IndentSpec {
                use_tabs: true,
                ..rules("go", "{}()\n")
            },
        ),
        ("zig", rules("zig", "{}()[].,;\n")),
        (
            "python",
            IndentSpec {
                engine: Engine::Python,
                // Python expands tabs at eight-column stops even with four-space indentation.
                offset: 4,
                tab_width: 8,
                use_tabs: false,
                electric: Electric {
                    chars: ":\n".to_owned(),
                    inhibit: true,
                    can_reindent: true,
                    c_labels: false,
                },
            },
        ),
        (
            "yaml",
            IndentSpec {
                engine: Engine::Relative { after_colon: Some(2) },
                offset: 2,
                tab_width: 2,
                use_tabs: false,
                electric: Electric {
                    chars: "\n".to_owned(),
                    inhibit: false,
                    can_reindent: false,
                    c_labels: false,
                },
            },
        ),
        (
            "markdown",
            IndentSpec {
                engine: Engine::Relative { after_colon: None },
                offset: 4,
                tab_width: 4,
                use_tabs: false,
                electric: Electric {
                    chars: "\n".to_owned(),
                    inhibit: false,
                    can_reindent: false,
                    c_labels: false,
                },
            },
        ),
        (
            "shaderlab",
            IndentSpec {
                engine: Engine::Brace,
                offset: 4,
                tab_width: 4,
                use_tabs: false,
                electric: electric("{}()[]\n"),
            },
        ),
        ("lua", rules_by("lua", 4)),
        ("bash", rules_by("sh", 4)),
        ("json", rules("json", "{}():;,\n")),
        ("toml", rules_by("toml", 2)),
        ("cmake", rules_by("cmake", 2)),
    ])
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_rule_file_loads() {
        for (name, _) in &RULE_FILES {
            assert!(rule_set(name).is_some(), "{name}");
        }
        for name in ["go", "bash", "cmake", "json", "lua", "toml"] {
            let engine = builtin(name).map(|s| &s.engine);
            assert!(matches!(engine, Some(Engine::Rules(_))), "{name}");
        }
        assert!(builtin("go").is_some_and(|s| s.use_tabs));
        assert!(builtin("python").is_some_and(|s| s.tab_width == 8 && s.electric.inhibit));
        for c in ["c", "cpp", "glsl", "hlsl", "slang"] {
            assert!(builtin(c).is_some_and(|s| s.electric.c_labels), "{c}");
        }
        assert!(builtin("rust").is_some_and(|s| !s.electric.c_labels));
    }
}
