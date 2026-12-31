// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The registry selects the first installed server for each language.

use std::ffi::{OsStr, OsString};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustc_hash::FxHasher;
use serde_json::Value;

#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct ServerSpec {
    pub name: Arc<str>,
    /// The program: a path, or a name looked up in the child's `PATH`.
    pub program: OsString,
    pub args: Vec<OsString>,
    /// Variables set (`Some`) or removed (`None`) in its environment.
    pub env: Vec<(OsString, Option<OsString>)>,
    pub initialization_options: Option<Value>,
    /// The workspace settings: `workspace/configuration` is answered from them by section, and they go
    /// whole in `workspace/didChangeConfiguration` after `initialized`.
    pub settings: Option<Value>,
    pub snippets: bool,
    /// A registration's override of the editor's `lsp.semantic_tokens` setting.
    pub semantic_tokens: Option<bool>,
}

fn program_name(file: &str) -> &str {
    let suffix = std::env::consts::EXE_SUFFIX;
    match file.len().checked_sub(suffix.len()) {
        Some(stem) if !suffix.is_empty() && stem > 0 && file.is_char_boundary(stem) => {
            if file[stem..].eq_ignore_ascii_case(suffix) {
                &file[..stem]
            } else {
                file
            }
        }
        _ => file,
    }
}

impl ServerSpec {
    pub fn new(program: impl Into<OsString>) -> Self {
        let program = program.into();
        let name = Path::new(&program)
            .file_name()
            .map_or_else(|| program.to_string_lossy(), OsStr::to_string_lossy);
        Self {
            name: Arc::from(program_name(&name)),
            program,
            args: Vec::new(),
            env: Vec::new(),
            initialization_options: None,
            settings: None,
            snippets: false,
            semantic_tokens: None,
        }
    }

    #[must_use]
    pub fn with_name(mut self, name: &str) -> Self {
        self.name = Arc::from(name);
        self
    }

    #[must_use]
    pub fn with_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    #[must_use]
    pub fn with_env(mut self, name: impl Into<OsString>, value: Option<OsString>) -> Self {
        self.env.push((name.into(), value));
        self
    }

    #[must_use]
    pub fn with_initialization_options(mut self, options: Value) -> Self {
        self.initialization_options = Some(options);
        self
    }

    #[must_use]
    pub fn with_settings(mut self, settings: Value) -> Self {
        self.settings = Some(settings);
        self
    }

    #[must_use]
    pub fn with_snippets(mut self, snippets: bool) -> Self {
        self.snippets = snippets;
        self
    }

    /// Changing the configuration starts a separate server. The display name is irrelevant.
    pub fn config_hash(&self) -> u64 {
        let mut hasher = FxHasher::default();
        self.program.hash(&mut hasher);
        self.args.hash(&mut hasher);
        self.env.hash(&mut hasher);
        self.snippets.hash(&mut hasher);
        self.semantic_tokens.hash(&mut hasher);
        canonical_text(self.initialization_options.as_ref()).hash(&mut hasher);
        canonical_text(self.settings.as_ref()).hash(&mut hasher);
        hasher.finish()
    }

    /// A dotted section selects nested settings. Missing sections return `null`.
    pub fn setting(&self, section: Option<&str>) -> Value {
        let Some(settings) = &self.settings else {
            return Value::Null;
        };
        let found = match section {
            None | Some("") => Some(settings),
            Some(section) => section.split('.').try_fold(settings, |value, key| value.get(key)),
        };
        found.cloned().unwrap_or(Value::Null)
    }
}

/// The text of `value` with the keys of every object sorted: equal settings give equal text whatever
/// order their keys were inserted in, and the text keeps the types apart (`0` is not `0.0`), which
/// `Value`'s own hash does not.
fn canonical_text(value: Option<&Value>) -> Option<String> {
    value.map(|value| {
        let mut value = value.clone();
        value.sort_all_objects();
        value.to_string()
    })
}

#[derive(Clone, Debug, Default)]
pub struct Registry {
    entries: Vec<Entry>,
}

#[derive(Clone, Debug)]
struct Entry {
    languages: Vec<Arc<str>>,
    alternatives: Vec<Arc<ServerSpec>>,
}

impl Registry {
    /// clangd's detailed completions keep overload signatures even with signature help enabled.
    pub fn builtin() -> Self {
        let mut registry = Registry::default();
        let server = |program: &str, args: &[&str]| ServerSpec::new(program).with_args(args.iter().copied());
        registry.register(
            &["c", "cpp"],
            vec![server(
                "clangd",
                &["--header-insertion=never", "--completion-style=detailed"],
            )],
        );
        registry.register(&["rust"], vec![server("rust-analyzer", &[])]);
        registry.register(&["zig"], vec![server("zls", &[])]);
        registry.register(&["glsl"], vec![server("glsl_analyzer", &[])]);
        registry.register(&["go"], vec![server("gopls", &[])]);
        registry.register(
            &["python"],
            vec![
                server("rass", &["python"]),
                server("pylsp", &[]),
                server("pyls", &[]),
                server("basedpyright-langserver", &["--stdio"]),
                server("pyright-langserver", &["--stdio"]),
                server("pyrefly", &["lsp"]),
                server("ty", &["server"]),
                server("jedi-language-server", &[]),
                server("ruff", &["server"]),
                server("ruff-lsp", &[]),
            ],
        );
        registry.register(
            &["typescript", "tsx", "javascript"],
            vec![
                server("rass", &["ts"]),
                server("typescript-language-server", &["--stdio"]),
            ],
        );
        registry.register(
            &["json"],
            vec![
                server("vscode-json-language-server", &["--stdio"]),
                server("vscode-json-languageserver", &["--stdio"]),
                server("json-languageserver", &["--stdio"]),
            ],
        );
        registry.register(&["bash"], vec![server("bash-language-server", &["start"])]);
        registry.register(&["lua"], vec![server(LUA_LS, &[]), server("lua-lsp", &[])]);
        registry.register(
            &["cmake"],
            vec![
                server("neocmakelsp", &["stdio"]),
                server("cmake-language-server", &[]),
            ],
        );
        registry.register(&["yaml"], vec![server("yaml-language-server", &["--stdio"])]);
        registry.register(&["toml"], vec![server("tombi", &["lsp"])]);
        registry.register(
            &["markdown"],
            vec![
                server("marksman", &["server"]),
                server("vscode-markdown-language-server", &["--stdio"]),
            ],
        );
        registry
    }

    /// Replaces prior registrations for these languages.
    pub fn register(&mut self, languages: &[&str], alternatives: Vec<ServerSpec>) {
        for entry in &mut self.entries {
            entry.languages.retain(|known| !languages.contains(&&**known));
        }
        self.entries.retain(|entry| !entry.languages.is_empty());
        self.entries.push(Entry {
            languages: languages.iter().map(|language| Arc::from(*language)).collect(),
            alternatives: alternatives.into_iter().map(Arc::new).collect(),
        });
    }

    fn entry(&self, language: &str) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|entry| entry.languages.iter().any(|known| &**known == language))
    }

    pub fn alternatives(&self, language: &str) -> &[Arc<ServerSpec>] {
        self.entry(language).map_or(&[], |entry| &entry.alternatives)
    }

    /// Includes the language itself and any others in the same registration.
    pub fn languages(&self, language: &str) -> &[Arc<str>] {
        self.entry(language).map_or(&[], |entry| &entry.languages)
    }

    /// Checks the file system using the child's search path. Call off the core.
    pub fn resolve(&self, language: &str, path: Option<&OsStr>, cwd: &Path) -> Option<Arc<ServerSpec>> {
        self.alternatives(language)
            .iter()
            .find(|spec| find_executable(&spec.program, path, cwd).is_some())
            .cloned()
    }
}

pub const LUA_LS: &str = "lua-language-server";

/// Let LuaLS check `init.lua` against ned's API without a `.luarc.json`.
pub fn for_workspace(
    spec: Arc<ServerSpec>,
    root: &Path,
    config: &Path,
    libraries: &[PathBuf],
) -> Arc<ServerSpec> {
    if &*spec.name != LUA_LS || !root.starts_with(config) {
        return spec;
    }
    let paths: Vec<_> = libraries
        .iter()
        .map(|path| ned_platform::path::shown(path))
        .collect();
    let ned = serde_json::json!({
        "Lua": {
            "runtime": { "version": "Lua 5.4" },
            "diagnostics": { "globals": ["ned"] },
            "workspace": { "library": paths },
        }
    });
    let mut spec = ServerSpec::clone(&spec);
    let settings = spec
        .settings
        .get_or_insert_with(|| Value::Object(serde_json::Map::new()));
    merge(settings, ned);
    Arc::new(spec)
}

/// Preserve existing globals and library paths when merging lists.
fn merge(under: &mut Value, over: Value) {
    match (under, over) {
        (Value::Object(under), Value::Object(over)) => {
            for (key, value) in over {
                match under.get_mut(&key) {
                    Some(slot) => merge(slot, value),
                    None => drop(under.insert(key, value)),
                }
            }
        }
        (Value::Array(under), Value::Array(over)) => {
            for value in over {
                if !under.contains(&value) {
                    under.push(value);
                }
            }
        }
        (under, over) => *under = over,
    }
}

pub fn language_id(language: &str) -> &str {
    match language {
        "bash" => "shellscript",
        "tsx" => "typescriptreact",
        other => other,
    }
}

/// Use the spawner's lookup so a non-executable file cannot mask a working alternative.
/// Call off the core.
pub fn find_executable(program: &OsStr, path: Option<&OsStr>, cwd: &Path) -> Option<PathBuf> {
    ned_proc::find_program(program, path, cwd).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specs_hash_their_configuration_not_their_name() {
        use serde_json::json;

        let clangd = ServerSpec::new("/usr/bin/clangd").with_args(["--header-insertion=never"]);
        assert_eq!(&*clangd.name, "clangd");
        let renamed = clangd.clone().with_name("c");
        assert_eq!(clangd.config_hash(), renamed.config_hash());
        assert_ne!(
            clangd.config_hash(),
            clangd.clone().with_snippets(true).config_hash()
        );
        let mut without_tokens = clangd.clone();
        without_tokens.semantic_tokens = Some(false);
        assert_ne!(clangd.config_hash(), without_tokens.config_hash());
        let other_args = clangd.clone().with_args(["--log=error"]);
        assert_ne!(clangd.config_hash(), other_args.config_hash());
        let with_settings = clangd.clone().with_settings(json!({"a": 1}));
        assert_ne!(clangd.config_hash(), with_settings.config_hash());
        let with_env = clangd.clone().with_env("X", None);
        assert_ne!(clangd.config_hash(), with_env.config_hash());
        let mut reordered = serde_json::Map::new();
        reordered.insert("b".to_owned(), json!(2));
        reordered.insert("a".to_owned(), json!(1));
        assert_eq!(
            clangd
                .clone()
                .with_settings(json!({"a": 1, "b": 2}))
                .config_hash(),
            clangd
                .clone()
                .with_settings(Value::Object(reordered))
                .config_hash(),
            "equal settings built in another order"
        );
        let mut nested = serde_json::Map::new();
        nested.insert("z".to_owned(), json!({"b": [1, {"d": 4, "c": 3}], "a": null}));
        nested.insert("y".to_owned(), json!("text"));
        assert_eq!(
            clangd
                .clone()
                .with_initialization_options(
                    json!({"y": "text", "z": {"a": null, "b": [1, {"c": 3, "d": 4}]}})
                )
                .config_hash(),
            clangd
                .clone()
                .with_initialization_options(Value::Object(nested))
                .config_hash(),
            "equal nested options built in another order"
        );
        let integer = json!({"limit": 0});
        let float = json!({"limit": 0.0});
        assert_ne!(integer, float);
        assert_ne!(
            clangd.clone().with_settings(integer.clone()).config_hash(),
            clangd.clone().with_settings(float.clone()).config_hash(),
            "settings that differ only in a number's type are other settings"
        );
        assert_ne!(
            clangd.clone().with_initialization_options(integer).config_hash(),
            clangd.clone().with_initialization_options(float).config_hash(),
            "so are such initialization options"
        );
        assert_ne!(
            clangd.clone().with_settings(json!({"a": "1"})).config_hash(),
            clangd.clone().with_settings(json!({"a": 1})).config_hash(),
            "a string is not a number"
        );
    }

    #[test]
    fn only_installed_servers_resolve() {
        let dir = std::env::temp_dir().join(format!("ned-lsp-registry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("pylsp"), "").unwrap();
        let path = std::env::join_paths([dir.clone()]).unwrap();
        let cwd = Path::new("/");
        assert_eq!(
            Registry::builtin().resolve("python", Some(&path), cwd),
            None,
            "a file without the execute bits is no server"
        );
        // Windows uses PATHEXT to recognize executables.
        let program = if ned_platform::RUNNING_ON_WINDOWS {
            std::fs::write(dir.join("pylsp.exe"), "").unwrap();
            dir.join("pylsp.exe")
        } else {
            ned_platform::fs::ops::set_permissions(&dir.join("pylsp"), 0o755).unwrap();
            dir.join("pylsp")
        };
        let found = Registry::builtin().resolve("python", Some(&path), cwd).unwrap();
        assert_eq!(&*found.name, "pylsp", "rass is not installed, pylsp is");
        assert_eq!(Registry::builtin().resolve("go", Some(&path), cwd), None);
        assert_eq!(
            find_executable(program.as_os_str(), None, cwd),
            Some(program.clone())
        );
        let empty = std::env::join_paths([dir.join("none")]).unwrap();
        assert_eq!(find_executable(OsStr::new("pylsp"), Some(&empty), cwd), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
