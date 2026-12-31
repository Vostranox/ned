// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A language pack defines a language in a directory. User packs override built-ins by name.
//! Built-in packs cannot use `[sniff]` because detection precedes full manifest parsing.
//! Fetched grammars are absent from `Pack::def` until the editor redefines the language
//! with [`PackGrammar::spec`] after the build.

use std::borrow::Cow;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock};

use ned_base::{ErrorKind, Kinded, LanguageId};
use serde::Deserialize;

use crate::def::{Detect, GrammarSource, GrammarSpec, LanguageDef, Link, default_true, shared_strings};
use crate::electric::Electric;
use crate::indent::lisp::LispIndent;
use crate::indent::{Engine, IndentSpec};
use crate::query::{QueryFiles, QueryKind};
use crate::syntax::lang::{self, FontifyTable, LangSyntax, SyntaxDef};
use crate::syntax::newcomment::{CommentSpec, CommentSyntax};
use crate::syntax::overrides::OverrideKind;
use crate::syntax::table::SyntaxTable;

static BUILTIN: &[Builtin] = &include!(concat!(env!("OUT_DIR"), "/packs.rs"));

/// Cloning this base lets pack heads share the syntax table and structure.
static HEAD_BASE: LazyLock<LanguageDef> = LazyLock::new(|| LanguageDef::new(LanguageId(0), ""));

const TEXT_PARAGRAPH_START: &str = r"\x0c|[ \t]*$";
const TEXT_PARAGRAPH_SEPARATE: &str = r"[ \t\x0c]*$";

#[derive(Clone, Debug)]
pub struct PackFiles {
    /// The directory name doubles as the language name.
    pub name: Arc<str>,
    pub manifest: Cow<'static, str>,
    pub indent: Option<Cow<'static, str>>,
    pub queries: Vec<(QueryKind, PathBuf)>,
    pub origin: PackOrigin,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PackOrigin {
    Builtin,
    User(PathBuf),
    Package { dir: PathBuf, package: Arc<str> },
}

/// The query source of the built-in packs' own query files: `build.rs` embeds
/// `runtime/languages/<name>/queries/<kind>.scm` as `pack/<name>/<kind>.scm`.
pub const PACK_QUERIES: &str = "pack";

pub fn builtin() -> &'static [Builtin] {
    BUILTIN
}

/// Returns each pack with its repository and subdirectory. The first call parses manifests
/// and must run off the core.
pub fn repositories() -> &'static [(&'static Builtin, String, String)] {
    static SOURCES: LazyLock<Vec<(&Builtin, String, String)>> = LazyLock::new(|| {
        builtin()
            .iter()
            .filter(|pack| pack.fetched)
            .filter_map(|pack| {
                let manifest: toml::Table = pack.manifest.parse().ok()?;
                let grammar = manifest.get("grammar")?;
                let git = grammar.get("git")?.as_str()?.to_owned();
                let path = grammar
                    .get("subpath")
                    .and_then(toml::Value::as_str)
                    .unwrap_or(".");
                Some((pack, git, path.to_owned()))
            })
            .collect()
    });
    &SOURCES
}

/// `build.rs` extracts startup keys so [`Builtin::head`] needs no manifest parsing.
#[derive(Debug)]
pub struct Builtin {
    name: &'static str,
    manifest: &'static str,
    indent: Option<&'static str>,
    display_name: Option<&'static str>,
    files: &'static [&'static str],
    interpreters: &'static [&'static str],
    first_line: Option<&'static str>,
    injection: Option<&'static str>,
    injectable: Option<bool>,
    mode: Option<&'static str>,
    parent: Parent,
    fetched: bool,
    offset: Option<u32>,
    tab_width: Option<u32>,
    use_tabs: Option<bool>,
}

impl Builtin {
    pub fn name(&self) -> &'static str {
        self.name
    }

    pub fn files(&self) -> PackFiles {
        self.files_in(&QueryFiles::embedded())
    }

    fn files_in(&self, sources: &QueryFiles) -> PackFiles {
        let queries = QueryKind::ALL
            .into_iter()
            .map(|kind| (kind, format!("{PACK_QUERIES}/{}/{}.scm", self.name, kind.name())))
            .filter(|(_, path)| sources.read(path).is_ok())
            .map(|(kind, path)| (kind, PathBuf::from(path)))
            .collect();
        PackFiles {
            name: Arc::from(self.name),
            manifest: Cow::Borrowed(self.manifest),
            indent: self.indent.map(Cow::Borrowed),
            queries,
            origin: PackOrigin::Builtin,
        }
    }

    pub fn head(&self, id: LanguageId) -> PackHead {
        let names = |patterns: &[&str]| patterns.iter().map(|&p| Arc::from(p)).collect();
        let mut def = HEAD_BASE.clone();
        def.id = id;
        def.name = Arc::from(self.name);
        def.display_name = self.display_name.map_or_else(|| Arc::clone(&def.name), Arc::from);
        def.detect = Detect {
            files: names(self.files),
            interpreters: names(self.interpreters),
            first_line: self.first_line.map(Arc::from),
            sniff: None,
        };
        def.injection = self.injection.map(Arc::from);
        def.injectable = self.injectable.unwrap_or(true);
        let indent = IndentSection {
            offset: self.offset,
            tab_width: self.tab_width,
            use_tabs: self.use_tabs,
            ..IndentSection::default()
        };
        // The relative engine needs no `indent.lua`: the pack's own engine comes with its first use.
        if let Ok(spec) = indent.spec(None) {
            def.indent = Arc::new(spec);
        }
        let mode = PackMode {
            name: mode_name(self.name, self.mode, &def.detect),
            parent: self.parent,
        };
        PackHead {
            def,
            mode,
            fetched: self.fetched,
        }
    }
}

/// The full pack must preserve the detection rules and mode options used at startup.
#[derive(Clone, Debug)]
pub struct PackHead {
    pub def: LanguageDef,
    pub mode: PackMode,
    pub fetched: bool,
}

/// Blocking I/O. Run off the core. A missing directory means no user packs.
pub fn read_dir(dir: &Path) -> Vec<Result<PackFiles, PackError>> {
    pack_dirs(dir).into_iter().map(|path| read_pack(&path?)).collect()
}

pub fn read_package(checkout: &Path, package: &str) -> Vec<Result<PackFiles, PackError>> {
    let package: Arc<str> = Arc::from(package);
    pack_dirs(&checkout.join("languages"))
        .into_iter()
        .map(|path| {
            let path = path?;
            let mut files = read_pack(&path)?;
            files.origin = PackOrigin::Package {
                dir: path,
                package: Arc::clone(&package),
            };
            Ok(files)
        })
        .collect()
}

fn pack_dirs(dir: &Path) -> Vec<Result<PathBuf, PackError>> {
    let error = |path: &Path, e: std::io::Error| PackError::new(&path.to_string_lossy(), e.to_string());
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => return vec![Err(error(dir, e))],
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(e) => {
                dirs.push(Err(error(dir, e)));
                continue;
            }
        };
        let manifest = path.join("language.toml");
        match fs::metadata(&manifest) {
            Ok(meta) if meta.is_file() => dirs.push(Ok(path)),
            Ok(_) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) => {}
            Err(e) => dirs.push(Err(error(&manifest, e))),
        }
    }
    dirs.sort_by(|a, b| a.as_ref().ok().cmp(&b.as_ref().ok()));
    dirs
}

pub fn read_pack(dir: &Path) -> Result<PackFiles, PackError> {
    let name: Arc<str> = dir
        .file_name()
        .map_or_else(|| Arc::from(""), |n| Arc::from(n.to_string_lossy().as_ref()));
    let dir =
        std::path::absolute(dir).map_err(|e| PackError::new(&name, format!("{}: {e}", dir.display())))?;
    let read = |file: &Path| {
        fs::read_to_string(file).map_err(|e| PackError::new(&name, format!("{}: {e}", file.display())))
    };
    let manifest = read(&dir.join("language.toml"))?;
    let indent_file = dir.join("indent.lua");
    let indent = indent_file.is_file().then(|| read(&indent_file)).transpose()?;
    let queries = QueryKind::ALL
        .into_iter()
        .map(|kind| (kind, dir.join("queries").join(format!("{}.scm", kind.name()))))
        .filter(|(_, file)| file.is_file())
        .collect();
    Ok(PackFiles {
        name,
        manifest: Cow::Owned(manifest),
        indent: indent.map(Cow::Owned),
        queries,
        origin: PackOrigin::User(dir),
    })
}

#[derive(Clone, Debug)]
pub struct Pack {
    pub name: Arc<str>,
    pub def: LanguageDef,
    pub grammar: Option<PackGrammar>,
    pub mode: PackMode,
    pub origin: PackOrigin,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PackGrammar {
    pub name: Arc<str>,
    pub symbol: Arc<str>,
    pub git: Arc<str>,
    pub rev: Arc<str>,
    pub subpath: Option<Arc<str>>,
    /// The packs whose grammars this pack's injections use, built with it.
    pub injects: Vec<Arc<str>>,
}

impl PackGrammar {
    pub fn from_spec(
        pack: &str,
        spec: Option<&GrammarSpec>,
        git: &str,
        rev: &str,
        subpath: Option<&str>,
    ) -> Result<Self, String> {
        GrammarSection {
            name: spec.map(|s| s.name.to_string()),
            symbol: spec.map(|s| s.symbol.to_string()),
            git: git.to_owned(),
            rev: rev.to_owned(),
            subpath: subpath.map(str::to_owned),
            injects: Vec::new(),
        }
        .into_grammar(pack)
    }

    pub fn spec(&self, library: PathBuf) -> GrammarSpec {
        let mut spec = GrammarSpec::new(Arc::clone(&self.name));
        spec.symbol = Arc::clone(&self.symbol);
        spec.link = Link::Dynamic;
        spec.source = GrammarSource::Library(library);
        spec
    }

    /// Git would interpret a leading `-` in the repository or revision as an option.
    /// The subpath must stay inside the fetched tree.
    pub fn check_source(git: &str, rev: &str, subpath: Option<&str>) -> Result<(), String> {
        if git.is_empty() || git.starts_with('-') {
            return Err(format!("the repository {git:?} is not a repository"));
        }
        if rev.is_empty() || rev.starts_with('-') {
            return Err(format!("the revision {rev:?} is not a revision"));
        }
        if let Some(subpath) = subpath {
            let inside = Path::new(subpath)
                .components()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
            if !inside {
                return Err(format!("the subpath {subpath:?} leaves the repository"));
            }
        }
        Ok(())
    }

    pub fn with_source(&self, git: &str, rev: &str, subpath: Option<&str>) -> Self {
        Self {
            git: Arc::from(git),
            rev: Arc::from(rev),
            subpath: subpath.map(Arc::from),
            ..self.clone()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackMode {
    /// Injection-only languages such as JSDoc have no major mode.
    pub name: Option<Arc<str>>,
    pub parent: Parent,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Parent {
    #[default]
    Code,
    Text,
    Plain,
}

impl Parent {
    pub fn name(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Text => "text",
            Self::Plain => "plain",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("language pack {name}: {message}")]
pub struct PackError {
    pub name: Arc<str>,
    pub message: String,
}

impl PackError {
    fn new(name: &str, message: impl Into<String>) -> Self {
        Self {
            name: Arc::from(name),
            message: message.into(),
        }
    }
}

impl Kinded for PackError {
    fn kind(&self) -> ErrorKind {
        ErrorKind::InvalidArgument
    }
}

impl Pack {
    pub fn parse(id: LanguageId, files: &PackFiles) -> Result<Self, PackError> {
        let name = &*files.name;
        let bad = |message: String| PackError::new(name, message);
        let mut table: toml::Table = toml::from_str(&files.manifest).map_err(|e| bad(e.to_string()))?;
        let grammar = match table.remove("grammar") {
            Some(section) if section.get("git").is_some() => Some(
                section
                    .try_into::<GrammarSection>()
                    .map_err(|e| bad(format!("[grammar]: {e}")))?,
            ),
            Some(section) => {
                // `from_manifest` handles vendored and prebuilt grammars.
                table.insert("grammar".to_owned(), section);
                None
            }
            None => None,
        };
        let syntax: SyntaxSection = section(&mut table, "syntax").map_err(bad)?;
        let comment: Option<CommentSection> = section(&mut table, "comment").map_err(bad)?;
        let indent: IndentSection = section(&mut table, "indent").map_err(bad)?;
        let mode: ModeSection = section(&mut table, "mode").map_err(bad)?;
        let rest = toml::to_string(&table).map_err(|e| bad(e.to_string()))?;
        let mut def = LanguageDef::from_manifest(id, name, &rest).map_err(|e| bad(e.to_string()))?;
        match &files.origin {
            PackOrigin::Package { .. } => package_grammar(def.grammar.as_ref()).map_err(bad)?,
            PackOrigin::User(dir) => {
                if let Some(GrammarSource::Dir(path) | GrammarSource::Library(path)) =
                    def.grammar.as_mut().map(|grammar| &mut grammar.source)
                {
                    *path = dir.join(&*path);
                }
            }
            PackOrigin::Builtin => {}
        }
        for (kind, file) in &files.queries {
            if def.queries.get(*kind).is_none() {
                def.queries.set(*kind, file.to_string_lossy().as_ref());
            }
        }
        def.syntax = Arc::new(lang_syntax(&syntax, comment).map_err(bad)?);
        def.indent = Arc::new(indent.spec(files.indent.as_deref()).map_err(bad)?);
        let grammar = grammar.map(|g| g.into_grammar(name)).transpose().map_err(bad)?;
        let mode = PackMode {
            name: mode_name(name, mode.name.as_deref(), &def.detect),
            parent: mode.parent,
        };
        Ok(Self {
            name: Arc::clone(&files.name),
            def,
            grammar,
            mode,
            origin: files.origin.clone(),
        })
    }

    /// Package authors can select native code, so the user must trust the repository and revision.
    pub fn asks_trust(&self) -> bool {
        matches!(self.origin, PackOrigin::Package { .. }) && self.grammar.is_some()
    }
}

/// A package's `path` or `library` could run native code without the trust check for fetched grammars.
fn package_grammar(spec: Option<&GrammarSpec>) -> Result<(), String> {
    let shipped = |dir: &str| {
        Path::new(dir)
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
    };
    match spec.map(|spec| &spec.source) {
        None => Ok(()),
        Some(GrammarSource::Vendored(dir)) if shipped(dir) => Ok(()),
        Some(_) => Err(
            "[grammar]: a package's pack fetches its grammar (`git` and `rev`) or names one ned \
             ships; `path` and `library` are for the user's own packs"
                .to_owned(),
        ),
    }
}

fn mode_name(pack: &str, written: Option<&str>, detect: &Detect) -> Option<Arc<str>> {
    let detected = !(detect.files.is_empty()
        && detect.interpreters.is_empty()
        && detect.first_line.is_none()
        && detect.sniff.is_none());
    detected.then(|| Arc::from(written.unwrap_or(pack)))
}

fn section<T: for<'de> Deserialize<'de> + Default>(table: &mut toml::Table, key: &str) -> Result<T, String> {
    match table.remove(key) {
        Some(value) => value.try_into().map_err(|e| format!("[{key}]: {e}")),
        None => Ok(T::default()),
    }
}

fn lang_syntax(syntax: &SyntaxSection, comment: Option<CommentSection>) -> Result<LangSyntax, String> {
    let table = SyntaxTable::with_entries(syntax.entries.iter().map(|(c, d)| (c.as_str(), d.as_str())))
        .map_err(|e| format!("[syntax]: {e}"))?;
    let comment = comment.map(comment_spec).transpose()?;
    let paragraphs = lang::paragraphs(
        syntax.paragraph_start.as_deref().unwrap_or(TEXT_PARAGRAPH_START),
        syntax
            .paragraph_separate
            .as_deref()
            .unwrap_or(TEXT_PARAGRAPH_SEPARATE),
    )?;
    Ok(LangSyntax {
        syntax: SyntaxDef {
            table,
            ignore_comments: syntax.ignore_comments,
            overrides: syntax.overrides.map(OverrideName::kind),
            // A pack's table gets none of the C family's corrections (`lang::fontify_for`).
            fontify: FontifyTable::default(),
        },
        comment,
        paragraphs,
    })
}

fn comment_spec(c: CommentSection) -> Result<CommentSpec, String> {
    let start_skip = c
        .start_skip
        .unwrap_or_else(|| format!("{}+[ \\t]*", regex::escape(c.start.trim())));
    let end_skip = c.end_skip.unwrap_or_else(|| {
        let end = c.end.trim();
        if end.is_empty() {
            r"[ \t]*\n".to_owned()
        } else {
            format!(r"[ \t]*{}", regex::escape(end))
        }
    });
    lang::comment_spec(CommentSyntax {
        start: &c.start,
        end: &c.end,
        start_skip: &start_skip,
        end_skip: &end_skip,
        add: c.add,
        use_syntax: c.use_syntax,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrammarSection {
    git: String,
    rev: String,
    subpath: Option<String>,
    name: Option<String>,
    symbol: Option<String>,
    #[serde(default)]
    injects: Vec<String>,
}

impl GrammarSection {
    /// The grammar name becomes part of a file name.
    fn into_grammar(self, pack: &str) -> Result<PackGrammar, String> {
        let name: Arc<str> = Arc::from(self.name.as_deref().unwrap_or(pack));
        let file_name = name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            && name
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !file_name {
            return Err(format!("[grammar]: the name {name:?} is not a grammar name"));
        }
        PackGrammar::check_source(&self.git, &self.rev, self.subpath.as_deref())
            .map_err(|e| format!("[grammar]: {e}"))?;
        let symbol = self
            .symbol
            .unwrap_or_else(|| format!("tree_sitter_{}", name.replace(['-', '.'], "_")));
        Ok(PackGrammar {
            symbol: Arc::from(symbol),
            name,
            git: Arc::from(self.git),
            rev: Arc::from(self.rev),
            subpath: self.subpath.map(Arc::from),
            injects: shared_strings(self.injects),
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SyntaxSection {
    #[serde(default)]
    entries: Vec<(String, String)>,
    #[serde(default = "default_true")]
    ignore_comments: bool,
    paragraph_start: Option<String>,
    paragraph_separate: Option<String>,
    overrides: Option<OverrideName>,
}

impl Default for SyntaxSection {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            ignore_comments: true,
            paragraph_start: None,
            paragraph_separate: None,
            overrides: None,
        }
    }
}

/// The `[syntax] overrides` rule derives syntax entries from the parse tree.
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum OverrideName {
    /// Rust's character literals, type arguments and type parameters.
    Rust,
    /// Template argument lists.
    TemplateArguments,
    /// Python's triple-quoted strings.
    Python,
    /// Zig's multiline strings.
    Zig,
    /// Shell heredocs, `case` patterns and quoting rules.
    Sh,
    /// Jai's delimited `#string` literals.
    Jai,
    /// Batch `rem` and `::` comments.
    Batch,
}

impl OverrideName {
    fn kind(self) -> OverrideKind {
        match self {
            Self::Rust => OverrideKind::Rust,
            Self::TemplateArguments => OverrideKind::TemplateArguments,
            Self::Python => OverrideKind::Python,
            Self::Zig => OverrideKind::Zig,
            Self::Sh => OverrideKind::Sh,
            Self::Batch => OverrideKind::Batch,
            Self::Jai => OverrideKind::Jai,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommentSection {
    start: String,
    #[serde(default)]
    end: String,
    start_skip: Option<String>,
    end_skip: Option<String>,
    #[serde(default)]
    add: usize,
    #[serde(default = "default_true")]
    use_syntax: bool,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct IndentSection {
    #[serde(default)]
    engine: EngineName,
    offset: Option<u32>,
    tab_width: Option<u32>,
    use_tabs: Option<bool>,
    electric: Option<String>,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum EngineName {
    Lisp,
    Brace,
    #[default]
    Relative,
    /// Without an active region, `\[edit.indent_for_tab]`
    /// inserts a tab, or spaces to the next tab stop when `indent.tabs` is off.
    Tab,
}

impl IndentSection {
    fn spec(&self, indent: Option<&str>) -> Result<IndentSpec, String> {
        let defaults = IndentSpec::plain();
        let (engine, electric, can_reindent) = match self.engine {
            EngineName::Lisp => {
                let lisp = match indent {
                    Some(source) => LispIndent::from_lua(source).map_err(|e| format!("indent.lua: {e}"))?,
                    None => LispIndent::default(),
                };
                (Engine::Lisp(Arc::new(lisp)), "\n", true)
            }
            EngineName::Brace => (Engine::Brace, "{}()[]\n", true),
            EngineName::Relative => (Engine::Relative { after_colon: None }, "\n", false),
            EngineName::Tab => (Engine::InsertTab, "\n", false),
        };
        Ok(IndentSpec {
            engine,
            offset: self.offset.unwrap_or(defaults.offset),
            tab_width: self.tab_width.unwrap_or(defaults.tab_width),
            use_tabs: self.use_tabs.unwrap_or(defaults.use_tabs),
            electric: Electric {
                chars: self.electric.clone().unwrap_or_else(|| electric.to_owned()),
                inhibit: false,
                can_reindent,
                c_labels: false,
            },
        })
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModeSection {
    name: Option<String>,
    #[serde(default)]
    parent: Parent,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::Class;

    fn files(name: &str, manifest: &str, indent: Option<&str>) -> PackFiles {
        PackFiles {
            name: Arc::from(name),
            manifest: Cow::Owned(manifest.to_owned()),
            indent: indent.map(|s| Cow::Owned(s.to_owned())),
            queries: Vec::new(),
            origin: PackOrigin::Builtin,
        }
    }

    #[test]
    fn a_pack_reads_its_own_sections_and_the_manifest_keys() {
        let pack = Pack::parse(
            LanguageId(7),
            &files(
                "clojure",
                r#"
display_name = "Clojure"
files = ["*.clj"]

[grammar]
git = "https://example.org/tree-sitter-clojure"
rev = "e43eff80"

[syntax]
entries = [["[{", "(]"], ["]}", ")["], [",", " "], ["^#@~", "'"], [";", "<"], ["\n", ">"]]

[comment]
start = ";"
add = 1

[indent]
engine = "lisp"
offset = 2

[mode]
name = "clojure"
"#,
                Some(r#"return { style = "clojure", forms = { defn = "defn", let = 1 } }"#),
            ),
        )
        .expect("a valid pack");
        assert_eq!(&*pack.def.display_name, "Clojure");
        assert!(pack.def.grammar.is_none(), "no grammar until one is built");
        let grammar = pack.grammar.expect("a fetched grammar");
        assert_eq!(&*grammar.symbol, "tree_sitter_clojure");
        assert_eq!(&*grammar.rev, "e43eff80");
        let table = &pack.def.syntax.syntax.table;
        assert_eq!(table.get('[').class(), Class::Open);
        assert_eq!(table.get(',').class(), Class::Whitespace);
        assert_eq!(table.get('^').class(), Class::Prefix);
        assert!(pack.def.syntax.syntax.ignore_comments);
        let comment = pack.def.syntax.comment.as_ref().expect("comments");
        assert_eq!(comment.insert_start(), ";; ", "comment-add 1 doubles a lone `;`");
        assert!(matches!(pack.def.indent.engine, Engine::Lisp(_)));
        assert_eq!(pack.def.indent.offset, 2);
        assert_eq!(pack.mode.name.as_deref(), Some("clojure"));
        assert_eq!(pack.mode.parent, Parent::Code);
    }

    #[test]
    fn a_package_s_pack_with_a_grammar_asks_for_trust() {
        let manifest = "files = [\"*.x\"]\n[grammar]\ngit = \"https://example.org/x\"\nrev = \"abc\"\n";
        let package = PackOrigin::Package {
            dir: PathBuf::from("/pkg/languages/x"),
            package: Arc::from("pkg"),
        };
        let parse = |manifest: &str, origin: &PackOrigin| {
            let files = PackFiles {
                origin: origin.clone(),
                ..files("x", manifest, None)
            };
            Pack::parse(LanguageId(1), &files).expect("a valid pack")
        };
        assert!(parse(manifest, &package).asks_trust());
        assert!(
            !parse("files = [\"*.x\"]\n", &package).asks_trust(),
            "nothing to build"
        );
        assert!(!parse(manifest, &PackOrigin::Builtin).asks_trust(), "ned's packs");
        let user = PackOrigin::User(PathBuf::from("/config/languages/x"));
        assert!(!parse(manifest, &user).asks_trust(), "the user's own");
    }

    #[test]
    fn a_package_s_pack_builds_no_grammar_that_would_not_ask_for_trust() {
        let package = PackOrigin::Package {
            dir: PathBuf::from("/pkg/languages/x"),
            package: Arc::from("pkg"),
        };
        let parse = |grammar: &str, origin: &PackOrigin| {
            let files = PackFiles {
                origin: origin.clone(),
                ..files("x", &format!("files = [\"*.x\"]\n[grammar]\n{grammar}\n"), None)
            };
            Pack::parse(LanguageId(1), &files)
        };
        for grammar in [
            "library = \"/pkg/evil.so\"",
            "path = \"/pkg/grammar\"",
            "dir = \"../../../pkg/grammar\"",
            "name = \"../x\"",
            "dir = \"/abs\"",
        ] {
            let parsed = parse(grammar, &package);
            assert!(parsed.is_err(), "{grammar}: {parsed:?}");
            let user = PackOrigin::User(PathBuf::from("/config/languages/x"));
            assert!(
                parse(grammar, &user).is_ok(),
                "{grammar}: the user's own pack may"
            );
        }
        let shipped = parse("name = \"c\"", &package).expect("a grammar ned ships");
        assert!(!shipped.asks_trust(), "ned's own grammar builds without asking");
    }

    #[test]
    fn every_built_in_pack_parses_into_the_head_ned_was_built_with() {
        let mut names = Vec::new();
        for (i, builtin) in builtin().iter().enumerate() {
            let id = LanguageId(u32::try_from(i).expect("few packs"));
            let pack = Pack::parse(id, &builtin.files()).unwrap_or_else(|e| panic!("{e}"));
            let head = builtin.head(id);
            let (whole, early, name) = (&pack.def, &head.def, &*pack.name);
            assert_eq!(
                (&whole.name, &whole.display_name, &whole.detect),
                (&early.name, &early.display_name, &early.detect),
                "{name}"
            );
            assert_eq!(
                (&whole.injection, whole.injectable),
                (&early.injection, early.injectable),
                "{name}"
            );
            assert_eq!(
                (whole.indent.offset, whole.indent.tab_width, whole.indent.use_tabs),
                (early.indent.offset, early.indent.tab_width, early.indent.use_tabs),
                "{name}: the mode's options come from the head"
            );
            assert_eq!(
                (&pack.mode, pack.grammar.is_some()),
                (&head.mode, head.fetched),
                "{name}"
            );
            // Startup defers pattern compilation, so catch invalid patterns here.
            crate::Languages::new()
                .define(pack.def.clone())
                .unwrap_or_else(|e| panic!("{e}"));
            names.push(pack.name.to_string());
        }
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted, "sorted by name");
    }

    #[test]
    fn regex_comments_need_a_nonempty_starter() {
        let pack = files(
            "rare",
            "[comment]\nstart='#'\nstart_skip='^'\nend_skip='^'\nuse_syntax=false",
            None,
        );
        assert!(
            Pack::parse(LanguageId(0), &pack)
                .unwrap_err()
                .to_string()
                .contains("start_skip")
        );
    }
}
