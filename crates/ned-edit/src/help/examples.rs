// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Index fenced guide snippets by the names they use.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use ned_core::registry::{RegisterError, Registrar};
use regex::Regex;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snippet {
    pub page: Arc<str>,
    pub section: Arc<str>,
    pub lang: Arc<str>,
    /// One-based source line of the first code line.
    pub line: usize,
    pub code: Arc<str>,
    pub names: Vec<Arc<str>>,
}

#[derive(Clone, Debug, Default)]
pub struct Index {
    snippets: Vec<Snippet>,
    by_name: HashMap<Arc<str>, Vec<usize>>,
}

impl Index {
    pub fn bundled() -> &'static Index {
        &super::search::guides::library().snippets
    }

    pub fn of<'a>(pages: impl IntoIterator<Item = (&'a str, &'a str)>) -> Index {
        let mut index = Index::default();
        for (page, text) in pages {
            for snippet in snippets(page, text) {
                let at = index.snippets.len();
                for name in &snippet.names {
                    index.by_name.entry(Arc::clone(name)).or_default().push(at);
                }
                index.snippets.push(snippet);
            }
        }
        index
    }

    pub fn all(&self) -> &[Snippet] {
        &self.snippets
    }

    pub fn naming<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a Snippet> {
        self.by_name
            .get(name)
            .into_iter()
            .flatten()
            .map(|&at| &self.snippets[at])
    }
}

pub fn snippets(page: &str, text: &str) -> Vec<Snippet> {
    let page: Arc<str> = Arc::from(page);
    let mut found = Vec::new();
    let mut section: Arc<str> = Arc::from("");
    let mut open: Option<(Arc<str>, usize, String)> = None;
    for (number, line) in text.lines().enumerate() {
        let fence = line.trim_start().strip_prefix("```");
        if let Some((lang, first, mut code)) = open.take() {
            if fence.is_none() {
                code.push_str(line);
                code.push('\n');
                open = Some((lang, first, code));
                continue;
            }
            let settings = section.contains("settings.toml")
                || code.lines().next().is_some_and(|s| s.contains("settings.toml"));
            let names = block_names(&lang, &code, settings);
            found.push(Snippet {
                page: Arc::clone(&page),
                section: Arc::clone(&section),
                lang,
                line: first,
                code: Arc::from(code),
                names,
            });
        } else if let Some(info) = fence {
            let lang = info.split_whitespace().next().unwrap_or("");
            open = Some((Arc::from(lang), number + 2, String::new()));
        } else if let Some(heading) = line.strip_prefix('#') {
            section = Arc::from(heading.trim_start_matches('#').trim());
        }
    }
    found
}

static LUA_PATH: LazyLock<Regex> = LazyLock::new(|| compile(r"\bned(?:\.[A-Za-z_][A-Za-z0-9_]*)+"));
static QUOTED: LazyLock<Regex> = LazyLock::new(|| compile(r#""([a-z][a-z0-9_]*(?:[.\-][a-z0-9_]+)+)""#));
static TOML_TABLE: LazyLock<Regex> = LazyLock::new(|| compile(r"^\s*\[\[?\s*([A-Za-z0-9_.\-]+)\s*\]\]?"));
static TOML_KEY: LazyLock<Regex> = LazyLock::new(|| {
    compile(r#"^\s*(?:"([a-z][a-z0-9_]*(?:\.[a-z0-9_]+)+)"|([A-Za-z_][A-Za-z0-9_\-]*))\s*="#)
});
static SET_OPTION: LazyLock<Regex> =
    LazyLock::new(|| compile(r"--set[ =]([a-z][a-z0-9_]*(?:\.[a-z0-9_]+)+)="));
static STRING: LazyLock<Regex> = LazyLock::new(|| compile(r#""((?:[^"\\]|\\.)*)""#));
static FLAG: LazyLock<Regex> = LazyLock::new(|| compile(r"(?:^|\s)(--[a-z][a-z\-]*|-[a-zA-Z])\b"));

fn compile(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|err| panic!("{pattern}: {err}"))
}

pub fn names(lang: &str, code: &str) -> Vec<Arc<str>> {
    block_names(lang, code, false)
}

fn block_names(lang: &str, code: &str, settings: bool) -> Vec<Arc<str>> {
    let mut names: Vec<Arc<str>> = Vec::new();
    let mut add = |name: &str| {
        if !names.iter().any(|n| &**n == name) {
            names.push(Arc::from(name));
        }
    };
    match lang {
        "lua" => {
            for path in LUA_PATH.find_iter(code) {
                let path = path.as_str();
                add(path);
                for namespace in ["ned.opt.", "ned.cmd."] {
                    if let Some(name) = path.strip_prefix(namespace).filter(|n| n.contains('.')) {
                        add(name);
                    }
                }
            }
            for quoted in QUOTED.captures_iter(code) {
                add(&quoted[1]);
            }
            // `ned` command lines in strings (a window manager's rule that runs `ned -c …`).
            for string in STRING.captures_iter(code) {
                command_line(&string[1], &mut add);
            }
        }
        "toml" => {
            let mut group = None;
            for line in code.lines() {
                if let Some(table) = TOML_TABLE.captures(line) {
                    group = table.get(1).map(|s| s.as_str());
                    add(&table[1]);
                } else if let Some(key) = TOML_KEY.captures(line) {
                    // A quoted dotted key is an option (`[options]`); a bare key above the first table is
                    // a setting of the file itself (`external_roots`).
                    match (key.get(1), key.get(2)) {
                        (Some(option), _) => add(option.as_str()),
                        (None, Some(setting)) => match group {
                            None => add(setting.as_str()),
                            Some(group) if settings => add(&format!("{group}.{}", setting.as_str())),
                            _ => {}
                        },
                        _ => {}
                    }
                }
            }
        }
        "sh" => command_line(code, &mut add),
        _ => {}
    }
    names
}

fn command_line(text: &str, add: &mut impl FnMut(&str)) {
    for option in SET_OPTION.captures_iter(text) {
        add(&option[1]);
    }
    for flag in FLAG.captures_iter(text) {
        add(&flag[1]);
    }
}

impl Snippet {
    /// Lua snippets without `ned.*` may configure another program. Show them without loading them.
    pub fn configures_ned(&self) -> bool {
        &*self.lang == "lua" && self.names.iter().any(|n| n.starts_with("ned."))
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = "<!-- SPDX -->\n# Projects\n\nRoots.\n\n```lua\nned.opt.project.root_markers = { \".git\" }\n\
ned.keymap.set(\"global\", \"C-c b\", ned.cmd.compile.run)\n```\n\n## Tasks\n\n```toml\nname = \"x\"\n[[tasks]]\n\
name = \"b\"\n[lsp.cpp]\ncommand = [\"clangd\"]\n[options]\n\"indent.width\" = 2\n```\n\n\
```sh\nned -c --class quake --set font.size=11 --terminal\n```\n";

    #[test]
    fn another_programs_lua_is_shown_not_loaded() {
        let rule = "```lua\nhl.rule({ run = \"ned -c --class quake\" .. \" --set font.size=11 --terminal\" })\n```\n";
        let found = snippets("server", rule);
        assert!(!found[0].configures_ned());
        let names: Vec<&str> = found[0].names.iter().map(|n| &**n).collect();
        assert_eq!(names, ["-c", "--class", "font.size", "--set", "--terminal"]);
        assert!(snippets("projects", PAGE)[0].configures_ned());
    }
}
