// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Register built-in language packs from manifest headers at startup and parse them on first use.
//! Run git and compilers as jobs so pool workers never wait for them.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::rc::Rc;
use std::sync::Arc;
use std::time::SystemTime;

use futures_util::future::{Either, FutureExt, LocalBoxFuture, WeakShared, select};
use futures_util::lock::Mutex;
use ned_base::cpu_pool::Prio;
use ned_base::{BufferId, CancelToken, KeymapId, LanguageId, ModeId, UnitId, ViewId};
use ned_core::buffer::lifecycle::PLAIN;
use ned_core::buffer::{BufferFlags, BufferKind, Role};
use ned_core::command::{
    ArgSpec, ArgValue, Args, Choice, CmdError, CmdResult, CommandDef, Handler, Invocation, Prefix,
};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::editor::Editor;
use ned_core::event::{EventKind, Scope, Subscription};
use ned_core::keymap::places;
use ned_core::mode::activate::set_major;
use ned_core::mode::detect::detect;
use ned_core::mode::{ModeDef, ModeKind};
use ned_core::option::{OptType, OptValue, opt};
use ned_core::project::trust::{self, TrustState};
use ned_core::prompt::annotation::Field;
use ned_core::prompt::{Asker, ask_with_default, choice};
use ned_core::redisplay::modeline::{Activity, WorkNotice, set_activity};
use ned_core::registry::{OwnerClass, RegisterError, Registrar, sole_replacement};
use ned_core::runtime::waits::EntryGuard;
use ned_core::runtime::{Services, TaskScope};
use ned_core::server;
use ned_core::syntax::languages::{self, EditorLanguages, install_definition, mode_language};
use ned_core::value::{Callback, Value};
use ned_core::view::ops;
use ned_lang::grammar::dynamic::{CallResult, CompilerCall, Driver, Toolchain};
use ned_lang::grammar::install::{self, GrammarDir, Installation, Library, Mode, Status, Step};
use ned_lang::pack::{self, Builtin, Pack, PackError, PackFiles, PackGrammar, PackHead, PackMode};
use ned_lang::{Grammar, GrammarError, GrammarSpec, Grammars, LanguageDef, Languages};
use ned_platform::dirs::Dirs;
use ned_proc::{Capture, ChildContext, JobIo, JobSpec, Jobs, KillPolicy, Owner, Session};
use ned_text::Text;
use smallvec::SmallVec;

pub const INSTALL: &str = "language.install";
const CANCEL: &str = "language.install_cancel";

pub const PACKAGE_ACTIVATED: &str = "pkg.activated";

ned_core::declare_options! {
    /// Whether ned downloads and builds missing grammars without asking when you open a file.
    /// By default ned asks once per language. If you decline, use \[language.install] to install
    /// it later. A package's grammar source still needs your trust.
    pub AUTO_INSTALL: bool = "language.auto_install", default false, scopes GLOBAL;
    /// Where the language packs' grammars are fetched and built.
    /// An empty value uses `grammars/` in ned's data directory. A built grammar loads from there in
    /// later sessions without network access.
    pub GRAMMAR_DIR: Arc<str> = "language.grammar_dir", default Arc::from(""), scopes GLOBAL;
    /// Select a grammar repository by language, including languages whose grammar ships with ned.
    /// Set `{ slang = { git = "https://github.com/tree-sitter-grammars/tree-sitter-slang", rev = "<sha>" } }`
    /// with a commit of that repository. Key each entry by pack name, such as `env` for dotenv files.
    /// Use `subpath` for a grammar below the repository root, such as `grammars/ocaml`.
    /// Accept the offer on first use or run \[language.install]. Later visits use the library offline.
    /// Remove the entry to use the pack's grammar again. The pack still supplies the queries.
    /// A fork with different node names needs a user pack with matching queries.
    pub GRAMMAR_SOURCES: GrammarSources = "language.grammar_sources", default GrammarSources::default(),
        scopes GLOBAL, apply on_grammar_sources;
    /// Directory for user language packs and packs created by `language.new`.
    /// Setting it reads `<dir>/<name>/language.toml`. A user pack replaces the built-in pack of its
    /// name. When empty, \[language.new] writes under the configuration directory's `languages/` and
    /// sets this option for the session.
    pub PACKS_DIR: Arc<str> = "language.packs_dir", default Arc::from(""), scopes GLOBAL,
        apply on_packs_dir;
    /// The C compiler that builds the grammars (`cc`).
    /// For `language.install`, a grammar built as its pack is first used, and the vendored grammars: a path
    /// (`~` is your home directory), or a name looked up in `PATH` (`env.path_prepend` included), taking
    /// gcc's and clang's arguments (`-shared -fPIC -O2 …`), or by its name `zig`'s (`zig cc`) or MSVC's
    /// (`cl`, `clang-cl`); `cc` when empty, which on Windows is Visual Studio's `cl` (found as Rust finds
    /// it), else `zig`. A grammar's library records the
    /// compilers that built it, so one built with others is built again the next time it loads (one loaded
    /// already stays as it is); a change applies to the builds started from then on.
    pub CC_PROGRAM: Arc<str> = "language.cc_program", default Arc::from("cc"), scopes GLOBAL,
        example Arc::from("clang"), apply ned_core::exec::program_applier("cc");
    /// The C++ compiler of the grammars whose external scanner is C++ (`c++`).
    /// As `language.cc_program` is the C compiler's; `c++` when empty.
    pub CXX_PROGRAM: Arc<str> = "language.cxx_program", default Arc::from("c++"), scopes GLOBAL,
        example Arc::from("clang++"), apply ned_core::exec::program_applier("c++");
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GrammarSources(BTreeMap<Arc<str>, SourceOverride>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceOverride {
    pub git: Arc<str>,
    pub rev: Arc<str>,
    pub subpath: Option<Arc<str>>,
}

fn repository_name(url: &str) -> Cow<'_, str> {
    let name = url.trim_end_matches(".git");
    let path = Path::new(name);
    if path.is_absolute() {
        ned_platform::path::shown(path)
    } else {
        Cow::Borrowed(name.trim_start_matches("https://"))
    }
}

impl SourceOverride {
    fn describe(&self) -> String {
        let git = repository_name(&self.git);
        let rev: String = self.rev.chars().take(7).collect();
        match &self.subpath {
            Some(sub) => format!("{git}@{rev} ({sub})"),
            None => format!("{git}@{rev}"),
        }
    }
}

impl OptValue for GrammarSources {
    fn from_value(v: &Value) -> Option<Self> {
        let Value::Map(map) = v else {
            return matches!(v, Value::List(items) if items.is_empty()).then(Self::default);
        };
        let mut sources = BTreeMap::new();
        for (name, entry) in map.iter() {
            let Value::Map(fields) = entry else {
                return None;
            };
            let field = |key: &str| fields.get(key).and_then(Value::as_str).map(Arc::from);
            let source = SourceOverride {
                git: field("git")?,
                rev: field("rev").unwrap_or_else(|| Arc::from("HEAD")),
                subpath: field("subpath"),
            };
            // A repository or revision `git` would read as an option, or a subpath out of the tree.
            PackGrammar::check_source(&source.git, &source.rev, source.subpath.as_deref()).ok()?;
            sources.insert(Arc::clone(name), source);
        }
        Some(Self(sources))
    }

    fn to_value(&self) -> Value {
        let map = self
            .0
            .iter()
            .map(|(name, source)| {
                let mut fields = BTreeMap::new();
                fields.insert(Arc::from("git"), Value::Str(Arc::clone(&source.git)));
                fields.insert(Arc::from("rev"), Value::Str(Arc::clone(&source.rev)));
                if let Some(subpath) = &source.subpath {
                    fields.insert(Arc::from("subpath"), Value::Str(Arc::clone(subpath)));
                }
                (Arc::clone(name), Value::Map(Rc::new(fields)))
            })
            .collect();
        Value::Map(Rc::new(map))
    }

    fn opt_type() -> OptType {
        OptType::Map(Box::new(OptType::Record(Arc::from([
            (Arc::from("git"), OptType::Str),
            (Arc::from("rev"), OptType::Optional(Box::new(OptType::Str))),
            (Arc::from("subpath"), OptType::Optional(Box::new(OptType::Str))),
        ]))))
    }
}

struct Packs {
    /// The unit that defines built-in and user packs.
    unit: UnitId,
    /// The current read and the last definitions of each active package.
    packages: HashMap<Arc<str>, Package>,
    entries: Vec<Entry>,
    by_language: HashMap<LanguageId, usize>,
    by_name: HashMap<Arc<str>, usize>,
    /// Shutdown cancels this parent token to stop queued builds and running programs.
    cancel: CancelToken,
    /// Serialize builds so only one network fetch runs at a time.
    turn: Rc<Mutex<()>>,
    batches: Vec<CancelToken>,
    /// Recheck missing tools on a settings change without probing on every core turn.
    tools_revision: u64,
    /// Withdraw a first-use question if its file goes out of view.
    question: Option<Question>,
}

struct Question {
    view: ViewId,
    language: LanguageId,
    cancel: CancelToken,
}

struct Offer {
    asker: Asker,
    label: String,
    _input: EntryGuard,
}

struct Package {
    read: CancelToken,
    source: Arc<str>,
    units: HashMap<Arc<str>, UnitId>,
}

struct Entry {
    name: Arc<str>,
    display: Arc<str>,
    /// The git source selected by language.grammar_sources, ahead of the manifest.
    replacement: Option<SourceOverride>,
    content: Content,
    id: LanguageId,
    state: State,
}

enum Content {
    /// A flat built-in manifest, already defined by the language registry.
    Flat {
        def: Arc<LanguageDef>,
        grammar: Option<Box<PackGrammar>>,
    },
    Head {
        builtin: &'static Builtin,
        def: Arc<LanguageDef>,
        parsing: bool,
        /// Whether the manifest names a git source, regardless of the local checkout.
        fetched: bool,
    },
    /// The full pack, even if a user definition took precedence.
    Parsed(Arc<Pack>),
    /// The pack error has already been reported.
    Broken,
}

#[derive(Debug)]
enum State {
    /// Initial state, also restored on cancellation or a source change.
    Idle,
    /// Resume the same request once its file or the prompt becomes available.
    Waiting(Request),
    MissingTools(u64, Arc<str>),
    /// Enabling automatic installs can override a download refusal, never package trust.
    Declined,
    /// Waiting for trust, building or loading the grammar.
    Pending(CancelToken, Arc<LanguageDef>),
    Ready,
    /// Only `language.install` retries a failed build.
    Failed(Arc<str>),
}

impl Entry {
    fn in_progress(&self) -> bool {
        matches!(
            self.state,
            State::Pending(..) | State::Waiting(Request::Install(_))
        )
    }

    fn installable(&self) -> bool {
        self.replacement.is_some()
            || match &self.content {
                Content::Head { fetched, .. } => *fetched,
                Content::Flat { grammar, .. } => grammar.is_some(),
                Content::Parsed(pack) => pack.grammar.is_some(),
                Content::Broken => false,
            }
    }

    /// Include bundled grammars because users can override their sources.
    fn listed(&self) -> bool {
        self.installable() || self.definition().is_some_and(|def| def.grammar.is_some())
    }

    fn needs_install(&self) -> bool {
        self.installable() && !matches!(self.state, State::Ready) && !self.in_progress()
    }

    fn reset(&mut self) {
        if let State::Pending(cancel, _) = &self.state {
            cancel.cancel();
        }
        self.state = State::Idle;
    }

    fn definition(&self) -> Option<&LanguageDef> {
        match &self.content {
            Content::Flat { def, .. } | Content::Head { def, .. } => Some(def),
            Content::Parsed(pack) => Some(&pack.def),
            Content::Broken => None,
        }
    }

    fn package(&self) -> Option<&Arc<str>> {
        // A source selected explicitly by the user does not come from the package.
        if self.replacement.is_none()
            && let Content::Parsed(pack) = &self.content
            && let pack::PackOrigin::Package { package, .. } = &pack.origin
        {
            return Some(package);
        }
        None
    }

    fn manifest_grammar(&self) -> Option<&PackGrammar> {
        match &self.content {
            Content::Parsed(pack) => pack.grammar.as_ref(),
            Content::Flat { grammar, .. } => grammar.as_deref(),
            Content::Head { .. } | Content::Broken => None,
        }
    }

    fn build_source(&self) -> Result<PackGrammar, String> {
        if matches!(self.content, Content::Head { .. } | Content::Broken) {
            return Err(format!("the {} language pack does not parse", self.name));
        }
        match (&self.replacement, self.manifest_grammar()) {
            (Some(source), Some(grammar)) => {
                Ok(grammar.with_source(&source.git, &source.rev, source.subpath.as_deref()))
            }
            (Some(source), None) => PackGrammar::from_spec(
                &self.name,
                self.definition().and_then(|def| def.grammar.as_ref()),
                &source.git,
                &source.rev,
                source.subpath.as_deref(),
            ),
            (None, Some(grammar)) => Ok(grammar.clone()),
            (None, None) => Err(format!("the {} language pack has no grammar to build", self.name)),
        }
    }
}

impl Packs {
    fn entry(&self, name: &str) -> Option<&Entry> {
        self.by_name.get(name).map(|&i| &self.entries[i])
    }

    fn entry_mut(&mut self, name: &str) -> Option<&mut Entry> {
        let i = *self.by_name.get(name)?;
        Some(&mut self.entries[i])
    }

    fn of_language(&self, id: LanguageId) -> Option<&Entry> {
        self.by_language.get(&id).map(|&i| &self.entries[i])
    }

    fn add(&mut self, entry: Entry) -> Option<Entry> {
        let id = entry.id;
        match self.by_name.get(&entry.name) {
            Some(&i) => {
                let mut old = std::mem::replace(&mut self.entries[i], entry);
                if old.in_progress() {
                    old.reset();
                }
                if let Content::Head { parsing, .. } = &mut old.content {
                    *parsing = false;
                }
                Some(old)
            }
            None => {
                let i = self.entries.len();
                self.by_name.insert(Arc::clone(&entry.name), i);
                self.by_language.insert(id, i);
                self.entries.push(entry);
                None
            }
        }
    }

    fn remove(&mut self, id: LanguageId) {
        let Some(i) = self.by_language.remove(&id) else {
            return;
        };
        let mut removed = self.entries.swap_remove(i);
        removed.reset();
        self.by_name.remove(&removed.name);
        if let Some(moved) = self.entries.get(i) {
            self.by_name.insert(Arc::clone(&moved.name), i);
            self.by_language.insert(moved.id, i);
        }
    }

    fn missing(&self) -> Vec<Arc<str>> {
        let mut names: Vec<Arc<str>> = self
            .entries
            .iter()
            .filter(|e| e.needs_install())
            .map(|e| Arc::clone(&e.name))
            .collect();
        names.sort();
        names
    }

    fn installable_choices(&self) -> Vec<Choice> {
        let mut choices: Vec<Choice> = self
            .entries
            .iter()
            .filter(|e| e.listed())
            .map(|e| {
                let state: Arc<str> = match &e.state {
                    _ if !e.installable() => Arc::from("ships with ned"),
                    State::Idle | State::Waiting(Request::Visit) | State::Declined => Arc::from("not built"),
                    State::MissingTools(_, why) => Arc::clone(why),
                    State::Waiting(Request::Install(_)) => Arc::from("waiting for prompt"),
                    State::Pending(..) => Arc::from("in progress"),
                    State::Ready => Arc::from("built"),
                    State::Failed(why) => Arc::from(format!("failed: {why}")),
                };
                let source = e
                    .replacement
                    .as_ref()
                    .map_or_else(String::new, SourceOverride::describe);
                Choice::new(
                    Arc::clone(&e.name),
                    [Field::value(state, 0), Field::value(source, 0)],
                )
            })
            .collect();
        choices.sort_by(|a, b| a.name.cmp(&b.name));
        choices
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.command(CommandDef::anywhere(
        INSTALL,
        "Fetch and rebuild a language's grammar from its pack or language.grammar_sources, chosen by \
         pack name (such as `env` for dotenv files); run it again to retry a failed build. With \
         \\[prefix.universal], install every missing pack grammar.",
        Handler::Async(install_command),
    ))?;
    reg.command(CommandDef::anywhere(
        CANCEL,
        "Stop the grammar builds under way, a batch `language.install` included (also a press on the \
         build in the mode line).",
        Handler::Async(cancel_command),
    ))?;
    let unit = reg.unit();
    let packs = Packs {
        unit,
        packages: HashMap::new(),
        entries: Vec::new(),
        by_language: HashMap::new(),
        by_name: HashMap::new(),
        cancel: CancelToken::detached(),
        turn: Rc::new(Mutex::new(())),
        batches: Vec::new(),
        tools_revision: 0,
        question: None,
    };
    define_builtin(reg, packs);
    languages::on_use(reg, Rc::new(first_use));
    reg.background("language.install", check_windows);
    reg.extension(languages::PackagePacks(on_package));
    for name in [
        AUTO_INSTALL.name,
        CC_PROGRAM.name,
        CXX_PROGRAM.name,
        ned_core::exec::GIT_PROGRAM.name,
        ned_core::exec::PATH_PREPEND.name,
        ned_core::exec::PATH_APPEND.name,
        ned_core::exec::VARS.name,
    ] {
        if let Some(id) = reg.editor().reg.options.id(name) {
            reg.on(Subscription {
                id: Default::default(),
                kind: EventKind::OptionChanged(id),
                priority: 0,
                scope: Scope::Global,
                once: false,
                is_async: false,
                callback: Callback::Rust(Rc::new(|cx, _| {
                    if let Some(packs) = cx.editor().ext.get_mut::<Packs>() {
                        packs.tools_revision += 1;
                    }
                    Ok(Value::Nil)
                })),
                owner: unit,
            });
        }
    }
    reg.on(Subscription {
        id: Default::default(),
        kind: EventKind::Exit,
        priority: 0,
        scope: Scope::Global,
        once: true,
        is_async: false,
        callback: Callback::Rust(Rc::new(on_exit)),
        owner: unit,
    });
    Ok(())
}

fn on_exit(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    if let Some(packs) = cx.editor().ext.get::<Packs>() {
        packs.cancel.cancel();
    }
    Ok(Value::Nil)
}

/// Without local sources, use the same pinned checkout and build path as a fetched pack.
fn upstream(spec: &GrammarSpec) -> Option<PackGrammar> {
    if spec.link != ned_lang::Link::Dynamic || !matches!(spec.source, ned_lang::GrammarSource::Vendored(_)) {
        return None;
    }
    let &(name, git, dir, rev) = ned_lang::grammar::VENDORED_UPSTREAMS
        .iter()
        .find(|(name, ..)| *name == spec.name.as_ref())?;
    PackGrammar::from_spec(name, Some(spec), git, rev, (dir != ".").then_some(dir)).ok()
}

/// Mode detection needs the full rules up front, including interpreters for extensionless scripts.
fn define_builtin(reg: &mut Registrar<'_>, mut packs: Packs) {
    let mut registry = Languages::clone(languages::languages(reg.editor()));
    let fetch = ned_lang::grammar::source_roots().is_empty();
    for def in languages::languages(reg.editor()).iter() {
        let mut def = Arc::clone(def);
        let grammar = def.grammar.as_ref().filter(|_| fetch).and_then(upstream);
        if grammar.is_some() {
            // First use installs the grammar before the parser can try a missing source directory.
            Arc::make_mut(&mut def).grammar = None;
            registry.restore(def.id, Some(Arc::clone(&def)));
        }
        packs.add(Entry {
            name: Arc::clone(&def.name),
            display: Arc::clone(&def.display_name),
            replacement: None,
            id: def.id,
            content: Content::Flat {
                def,
                grammar: grammar.map(Box::new),
            },
            state: State::Idle,
        });
    }
    reg.extension(packs);
    let builtin = pack::builtin();
    let mut heads = Vec::with_capacity(builtin.len());
    for pack in builtin {
        let PackHead { def, mode, fetched } = pack.head(registry.id_for(pack.name()));
        let id = registry.define_lazily(def);
        heads.push((pack, mode, fetched, id));
    }
    reg.extension(EditorLanguages(Arc::new(registry)));
    for (pack, mode, fetched, id) in heads {
        let Some(def) = languages::languages(reg.editor()).get(id) else {
            continue;
        };
        if let Err(err) = register_mode(reg, &mode, &def) {
            let message = format!("[ned][error] language pack {}: {err}", pack.name());
            reg.editor().message(message);
        }
        if let Some(packs) = reg.editor().ext.get_mut::<Packs>() {
            packs.add(Entry {
                name: Arc::clone(&def.name),
                display: Arc::clone(&def.display_name),
                replacement: None,
                content: Content::Head {
                    builtin: pack,
                    def: Arc::clone(&def),
                    parsing: false,
                    fetched,
                },
                id,
                state: State::Idle,
            });
        }
    }
}

/// Validate the new definitions before replacing any live pack. A bad pack keeps its old unit.
fn define(cx: &mut Cx<'_>, files: &[PackFiles], mut package: Option<&mut Package>) {
    let ed = cx.editor();
    let Some(base) = ed.ext.get::<Packs>().map(|p| p.unit) else {
        return;
    };
    let before = Arc::clone(languages::languages(ed));
    let mut registry = Languages::clone(&before);
    let sources = opt(ed, GRAMMAR_SOURCES, BufferId::default(), ViewId::default());
    let mut defined = Vec::with_capacity(files.len());
    for file in files {
        let parsed = Pack::parse(registry.id_for(&file.name), file).and_then(|pack| {
            let mut def = pack.def.clone();
            if sources.0.contains_key(&pack.name) {
                def.grammar = None;
            }
            registry.define(def).map_err(|e| PackError {
                name: Arc::clone(&pack.name),
                message: e.to_string(),
            })?;
            Ok(Arc::new(pack))
        });
        match parsed {
            Ok(pack) => defined.push((file, pack)),
            Err(err) => ed.message(format!("[ned][error] {err}")),
        }
    }
    check_modes(ed, &mut registry, &mut defined, package.as_deref());
    if defined.is_empty() {
        return;
    }
    ed.ext.insert(EditorLanguages(Arc::new(registry)));
    let mut old = Vec::new();
    let mut modes = Vec::new();
    for (_, pack) in defined {
        let unit = if let Some(package) = package.as_deref_mut() {
            let unit = ed.units.open_part(Arc::clone(&package.source));
            old.extend(package.units.insert(Arc::clone(&pack.name), unit));
            unit
        } else {
            base
        };
        let mut reg = Registrar::new(ed, unit, OwnerClass::Base);
        languages::record_definition(&mut reg, &before, pack.def.id);
        if !keep_mode(&mut reg, &pack) {
            modes.push((unit, Arc::clone(&pack)));
        }
        record_pack(&mut reg, pack, &sources);
    }
    // Matching modes have a new owner. Release the other names before registering new pairs.
    for unit in old {
        ned_core::unit::rollback(cx, unit);
    }
    for (unit, pack) in modes {
        let ed = cx.editor();
        let owner = match &package {
            Some(package) => ed.units.open_part(Arc::clone(&package.source)),
            None => unit,
        };
        let mut reg = Registrar::new(ed, owner, OwnerClass::Base);
        if let Err(err) = register_mode(&mut reg, &pack.mode, &pack.def) {
            if owner != unit {
                ned_core::unit::rollback(cx, owner);
            }
            cx.editor()
                .message(format!("[ned][error] language pack {}: {err}", pack.name));
        } else if owner != unit {
            own_mode(&mut Registrar::new(ed, unit, OwnerClass::Base), owner, None);
        }
    }
}

/// A rejected replacement keeps its old mode, which can invalidate another transfer.
fn check_modes(
    ed: &mut Editor,
    registry: &mut Languages,
    defined: &mut Vec<(&PackFiles, Arc<Pack>)>,
    package: Option<&Package>,
) {
    loop {
        let replacing: HashMap<_, _> = defined
            .iter()
            .filter_map(|(_, p)| Some((*package?.units.get(&p.name)?, p.mode.name.clone())))
            .collect();
        let mut claimed = HashMap::new();
        let before = defined.len();
        defined.retain(|(file, pack)| {
            let Some(name) = &pack.mode.name else { return true };
            let owner = claimed
                .get(name)
                .map(|owner| format!("language pack {owner}"))
                .or_else(|| mode_owner(ed, name, pack.def.id, &replacing));
            let Some(owner) = owner else {
                claimed.insert(Arc::clone(name), Arc::clone(&pack.name));
                return true;
            };
            let err = RegisterError::Taken {
                what: "mode",
                name: Arc::clone(name),
                owner: owner.into(),
            };
            registry.restore(pack.def.id, languages::languages(ed).get(pack.def.id));
            let line = file
                .manifest
                .lines()
                .position(|line| {
                    line.split_once('=').is_some_and(|(field, value)| {
                        matches!(field.trim(), "name" | "mode.name") && value.contains(&**name)
                    })
                })
                .map_or(1, |i| i + 1);
            ed.message(format!(
                "[ned][error] language pack {}: {}/language.toml:{line}: {err}",
                pack.name, file.name
            ));
            false
        });
        if defined.len() == before {
            break;
        }
    }
}

fn record_pack(reg: &mut Registrar<'_>, pack: Arc<Pack>, sources: &GrammarSources) {
    let Some(packs) = reg.editor().ext.get_mut::<Packs>() else {
        return;
    };
    let id = pack.def.id;
    let previous = packs.add(Entry {
        name: Arc::clone(&pack.name),
        display: Arc::clone(&pack.def.display_name),
        replacement: sources.0.get(&pack.name).cloned(),
        content: Content::Parsed(pack),
        id,
        state: State::Idle,
    });
    reg.replacing_with_cx(id, previous, move |cx, previous| {
        if let Some(packs) = cx.editor().ext.get_mut::<Packs>() {
            if let Some(entry) = previous {
                packs.add(entry);
            } else {
                packs.remove(id);
            }
        }
    });
}

/// Keep a mode only for the same language. Built-in modes have their own lifetime.
fn keep_mode(reg: &mut Registrar<'_>, pack: &Pack) -> bool {
    let Some(name) = &pack.mode.name else { return true };
    let unit = reg.unit();
    let ed = reg.editor();
    let modes = &ed.reg.modes;
    let Some(mode) = modes
        .id(name)
        .and_then(|id| modes.get(id))
        .filter(|m| m.language == Some(pack.def.id))
    else {
        return false;
    };
    let owner = mode.owner;
    if let Some(source) = ed.units.get(unit).map(|u| Arc::clone(&u.name))
        && let Some(previous) = ed.units.move_part(owner, source)
    {
        own_mode(reg, owner, Some(previous));
    }
    true
}

/// A mode shared by several packs goes with the last one.
fn own_mode(reg: &mut Registrar<'_>, owner: UnitId, previous: Option<Arc<str>>) {
    reg.replacing_with_cx(owner, previous, move |cx, previous| {
        if let Some(source) = previous {
            cx.editor().units.move_part(owner, source);
        } else {
            ned_core::unit::rollback(cx, owner);
        }
    });
}

/// A pack keeps its own mode. A different pack can take it only if the last owner releases it.
fn mode_owner(
    ed: &Editor,
    name: &str,
    language: LanguageId,
    replacing: &HashMap<UnitId, Option<Arc<str>>>,
) -> Option<String> {
    let modes = &ed.reg.modes;
    if let Some(mode) = modes.id(name).and_then(|id| modes.get(id)) {
        let next = sole_replacement::<_, Option<Arc<str>>>(ed, &mode.owner).and_then(|u| replacing.get(&u));
        if mode.language == Some(language) || next.is_some_and(|n| n.as_deref() != Some(name)) {
            return None;
        }
    }
    places::taken_for_language(ed, name)
}

/// Injection-only packs have no major mode.
fn register_mode(reg: &mut Registrar<'_>, mode: &PackMode, def: &LanguageDef) -> Result<(), RegisterError> {
    let Some(name) = &mode.name else {
        return Ok(());
    };
    let ed = reg.editor();
    if let Some(owner) = mode_owner(ed, name, def.id, &HashMap::new()) {
        return Err(RegisterError::Taken {
            what: "mode",
            name: Arc::clone(name),
            owner: owner.into(),
        });
    }
    if ed.reg.modes.id(name).is_some() {
        return Ok(());
    }
    let parent = ed
        .reg
        .modes
        .id(mode.parent.name())
        .ok_or_else(|| RegisterError::Unknown {
            what: "mode",
            name: Arc::from(mode.parent.name()),
        })?;
    let options = ned_core::syntax::languages::indent_options(ed, def);
    let provided = options.clone();
    let mode = reg.mode(ModeDef {
        id: ModeId(0),
        name: Arc::clone(name),
        kind: ModeKind::Major,
        parent: Some(parent),
        extra_parents: SmallVec::new(),
        lighter: Some(Arc::clone(&def.display_name)),
        keymap: KeymapId(0),
        options,
        detect: def.detect.clone(),
        language: Some(def.id),
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner: reg.unit(),
        doc: Arc::from(format!(
            "Editing {} (a language pack; `{INSTALL}` builds its grammar).",
            def.display_name
        )),
    })?;
    ned_core::syntax::languages::note_language_options(reg.editor(), mode, &provided);
    Ok(())
}

/// Previews and injections need the pack definition and any cached library too.
fn first_use(cx: &mut Cx<'_>, id: LanguageId) {
    let Some(packs) = cx.editor().ext.get_mut::<Packs>() else {
        return;
    };
    let Some(&index) = packs.by_language.get(&id) else {
        return;
    };
    let entry = &mut packs.entries[index];
    // Another visit can find a tool installed outside ned since the last lookup.
    let build = entry.installable()
        && matches!(
            entry.state,
            State::Idle | State::MissingTools(..) | State::Pending(..)
        );
    match &mut entry.content {
        Content::Flat { .. } | Content::Parsed(_) if build => {
            let name = Arc::clone(&entry.name);
            ensure(cx, &name);
        }
        Content::Head {
            builtin,
            parsing: parsing @ false,
            ..
        } => {
            *parsing = true;
            let builtin = *builtin;
            let name = Arc::clone(&entry.name);
            parse_for_first_use(cx, name, builtin, id);
        }
        _ => {}
    }
}

/// Parsing a pack's TOML and Lua on the core would delay file visits.
fn parse_for_first_use(cx: &mut Cx<'_>, name: Arc<str>, builtin: &'static Builtin, id: LanguageId) {
    let cpu = cx.services().cpu.clone();
    let files = builtin.files();
    cx.spawn(TaskScope::Detached, "language pack", move |core| {
        Box::pin(async move {
            // Comments and indentation depend on this parse.
            let parse = cpu
                .run(Prio::Interactive, CancelToken::never(), move |_| {
                    Pack::parse(id, &files)
                })
                .await;
            let _ = core.update(|cx| {
                let Ok(parse) = parse else {
                    // If the pool shuts down during parsing, a later visit can try again.
                    if let Some(Content::Head { parsing, .. }) = cx
                        .editor()
                        .ext
                        .get_mut::<Packs>()
                        .and_then(|p| p.entry_mut(&name))
                        .map(|e| &mut e.content)
                    {
                        *parsing = false;
                    }
                    return;
                };
                if adopt(cx.editor(), &name, parse).is_some() {
                    ensure(cx, &name);
                }
            });
        })
    });
}

/// A build needs the grammar immediately, even if first use is still parsing the pack.
fn parsed(ed: &mut Editor, name: &str) -> Option<Arc<Pack>> {
    let parse = {
        let entry = ed.ext.get::<Packs>()?.entry(name)?;
        match &entry.content {
            Content::Parsed(pack) => return Some(Arc::clone(pack)),
            Content::Flat { .. } | Content::Broken => return None,
            Content::Head { builtin, .. } => Pack::parse(entry.id, &builtin.files()),
        }
    };
    adopt(ed, name, parse)
}

/// Keep user redefinitions and any result a build supplied while parsing was in flight.
fn adopt(ed: &mut Editor, name: &str, parse: Result<Pack, PackError>) -> Option<Arc<Pack>> {
    let (unit, id, head) = {
        let packs = ed.ext.get::<Packs>()?;
        let entry = packs.entry(name)?;
        match &entry.content {
            Content::Parsed(pack) => return Some(Arc::clone(pack)),
            Content::Flat { .. } | Content::Broken => return None,
            Content::Head { def, .. } => (packs.unit, entry.id, Arc::clone(def)),
        }
    };
    let current = languages::languages(ed).get(id);
    let untouched = current.is_some_and(|def| Arc::ptr_eq(&def, &head));
    let content = match parse {
        Ok(pack) if untouched => define_whole(ed, unit, pack),
        Ok(pack) => Content::Parsed(Arc::new(pack)),
        Err(err) => {
            ed.message(format!("[ned][error] {err}"));
            Content::Broken
        }
    };
    let entry = ed.ext.get_mut::<Packs>()?.entry_mut(name)?;
    entry.content = content;
    match &entry.content {
        Content::Parsed(pack) => Some(Arc::clone(pack)),
        _ => None,
    }
}

fn define_whole(ed: &mut Editor, unit: UnitId, pack: Pack) -> Content {
    let mut registry = Languages::clone(languages::languages(ed));
    let mut def = pack.def.clone();
    if ed
        .ext
        .get::<Packs>()
        .and_then(|p| p.entry(&pack.name))
        .is_some_and(|e| e.replacement.is_some())
    {
        def.grammar = None;
    }
    match registry.define(def) {
        Ok(id) => {
            install_definition(&mut Registrar::new(ed, unit, OwnerClass::Base), registry, id);
            Content::Parsed(Arc::new(pack))
        }
        Err(err) => {
            ed.message(format!("[ned][error] language pack {}: {err}", pack.name));
            Content::Broken
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Request {
    Visit,
    /// A single rebuild, a batch install or the first build requested by `language.new`.
    Install(Mode),
}

impl Request {
    fn mode(self) -> Mode {
        match self {
            Self::Visit => Mode::Ensure,
            Self::Install(mode) => mode,
        }
    }
}

struct Job {
    id: LanguageId,
    name: Arc<str>,
    display: Arc<str>,
    package: Option<Arc<str>>,
    grammar: PackGrammar,
    dir: GrammarDir,
    tools: Toolchain,
    tools_revision: u64,
    grammars: Grammars,
    request: Request,
    cancel: CancelToken,
    turn: Rc<Mutex<()>>,
}

fn start(cx: &mut Cx<'_>, name: &str, request: Request) -> Result<(), String> {
    let job = job(cx, name, request)?;
    cx.spawn(TaskScope::Detached, "language pack grammar", move |core| {
        Box::pin(async move {
            run(&core, job).await;
        })
    });
    Ok(())
}

fn ensure(cx: &mut Cx<'_>, name: &str) {
    if !needs_build(cx.editor(), name) {
        return;
    }
    if let Err(reason) = start(cx, name, Request::Visit) {
        failed(cx.editor(), name, &reason);
    }
}

pub(crate) fn build_new(cx: &mut Cx<'_>, name: &str) -> CmdResult {
    // Detecting an already open file may have started a cache check for this new pack.
    if let Some(entry) = cx.editor().ext.get_mut::<Packs>().and_then(|p| p.entry_mut(name)) {
        entry.reset();
    }
    start(cx, name, Request::Install(Mode::Ensure)).map_err(CmdError::user)
}

fn target(ed: &Editor, name: &str) -> Option<Arc<LanguageDef>> {
    let registry = languages::languages(ed);
    registry.get(registry.by_name(name)?)
}

fn job(cx: &mut Cx<'_>, name: &str, request: Request) -> Result<Job, String> {
    let sv = cx.services().clone();
    let ed = cx.editor();
    // A batch install can reach a pack before any buffer has used it.
    let _ = parsed(ed, name);
    let packs = ed
        .ext
        .get::<Packs>()
        .ok_or_else(|| "no language packs".to_owned())?;
    let entry = packs
        .entry(name)
        .ok_or_else(|| format!("no language pack {name}"))?;
    let target = target(ed, name).ok_or_else(|| format!("no language pack {name}"))?;
    let grammar = entry.build_source()?;
    let id = entry.id;
    let package = entry.package().cloned();
    let display = Arc::clone(&entry.display);
    let name = Arc::clone(&entry.name);
    let cancel = packs.cancel.child();
    let turn = Rc::clone(&packs.turn);
    let tools_revision = packs.tools_revision;
    let dir = grammar_dir(ed, &sv).ok_or_else(|| "no directory to build grammars in".to_owned())?;
    if let Some(entry) = ed.ext.get_mut::<Packs>().and_then(|p| p.entry_mut(&name)) {
        entry.state = State::Pending(cancel.clone(), target);
    }
    let service = languages::service(ed, &sv);
    let config = service.grammars().config();
    Ok(Job {
        id,
        name,
        display,
        package,
        grammar,
        dir,
        tools: config.runner.toolchain(&config.tools),
        tools_revision,
        grammars: service.grammars().clone(),
        request,
        cancel,
        turn,
    })
}

pub(crate) fn grammar_dir(ed: &mut Editor, sv: &Services) -> Option<GrammarDir> {
    let configured = opt(ed, GRAMMAR_DIR, BufferId::default(), ViewId::default());
    let dir = if !configured.is_empty() {
        PathBuf::from(&*configured)
    } else if let Some(dirs) = ed.ext.get::<Dirs>() {
        dirs.data().join("grammars")
    } else {
        languages::service(ed, sv).grammars().config().cache.clone()?
    };
    Some(GrammarDir::new(dir))
}

/// Only a reported build error belongs in the batch's failure list.
enum Outcome {
    Installed,
    Failed,
    Skipped,
}

async fn run(core: &AsyncCx, job: Job) -> Outcome {
    let cpu = core.services().cpu.clone();
    let activity = |action: &str| {
        let stop = core
            .read(|r| {
                let ed = r.editor();
                if job.request == Request::Visit && !shown(ed, job.id) {
                    return None;
                }
                Some(ned_core::keymap::describe::KeyNames::here(ed).key(CANCEL))
            })
            .ok()??;
        ned_core::redisplay::modeline::RunningActivity::begin_with_own_stop(
            core,
            "grammar-load",
            format!("{action} the {} grammar ({stop} to stop)", job.display).into(),
        )
        .ok()
    };
    let checking = activity("Checking");
    let status = match job.request.mode() {
        Mode::Ensure => {
            let (dir, grammar, tools) = (job.dir.clone(), job.grammar.clone(), job.tools.clone());
            let ran = cpu
                .run(Prio::Io, job.cancel.clone(), move |_| {
                    install::status(&dir, &grammar, &tools)
                })
                .await;
            match ran {
                Ok(Ok(status)) => status,
                Ok(Err(err)) => return land(core, &job, Err(err), false),
                Err(_) => return land(core, &job, Err(GrammarError::Cancelled), false),
            }
        }
        Mode::Rebuild => Status::Missing,
    };
    let built = !matches!(status, Status::Built(_));
    let permission = if built || job.package.is_some() {
        prepare_install(core, &job, &status).await
    } else {
        Ok(None)
    };
    drop(checking);
    let permission = match permission {
        Ok(None) if job.request == Request::Visit => Permission::Automatic,
        Ok(None) => Permission::Explicit,
        Ok(Some(offer)) => {
            if let Err(state) = ask(core, &job, offer).await {
                return skip(core, &job, state);
            }
            Permission::Approved
        }
        Err(state) => return skip(core, &job, state),
    };
    let library = match status {
        Status::Built(path) => Ok(Library { path, restart: false }),
        Status::Fetched | Status::Missing => match build(core, &job, permission, status).await {
            Ok(None) => return skip(core, &job, State::Waiting(job.request)),
            Ok(Some(library)) => Ok(library),
            Err(err) => Err(err),
        },
    };
    let outcome = match library {
        Ok(library) => {
            let _loading = activity("Loading");
            let (grammars, spec) = (job.grammars.clone(), job.grammar.spec(library.path.clone()));
            let loaded = cpu
                .run(Prio::Io, job.cancel.clone(), move |_| grammars.reload(&spec))
                .await;
            match loaded {
                Ok(loaded) => loaded.map(|_: Grammar| library),
                Err(_) => Err(GrammarError::Cancelled),
            }
        }
        Err(err) => Err(err),
    };
    land(core, &job, outcome, built)
}

#[derive(Clone, Copy)]
enum Permission {
    Automatic,
    Approved,
    Explicit,
}

impl Permission {
    fn allows(self, core: &AsyncCx, job: &Job) -> bool {
        core.read(|r| {
            let ed = r.editor();
            if !current(ed, job) || !has_window(ed) || server::exiting(ed) {
                return false;
            }
            match self {
                Self::Approved | Self::Explicit => true,
                // A trusted package has its own standing approval for a visible file.
                Self::Automatic => {
                    (automatic(ed) || job.package.is_some())
                        && !ned_core::session::record::restoring(ed)
                        && shown(ed, job.id)
                }
            }
        })
        .unwrap_or(false)
    }
}

/// Return None if the request lost permission while waiting for its turn.
async fn build(
    core: &AsyncCx,
    job: &Job,
    permission: Permission,
    status: Status,
) -> Result<Option<Library>, GrammarError> {
    let (turn, stop) = (pin!(job.turn.lock()), pin!(job.cancel.cancelled()));
    let Either::Left((_turn, _)) = select(turn, stop).await else {
        return Err(GrammarError::Cancelled);
    };
    job.cancel.check()?;
    if !permission.allows(core, job) {
        return Ok(None);
    }
    let what = if status == Status::Fetched {
        "Building"
    } else {
        "Fetching and building"
    };
    let _notice = core.update(|cx| {
        let source = cx
            .editor()
            .ext
            .get::<Packs>()
            .and_then(|p| p.entry(&job.name)?.replacement.as_ref())
            .map_or_else(String::new, |s| format!(" from {}", s.describe()));
        WorkNotice::say(
            cx,
            &format!(
                "{what} the {} grammar{source}: \\[{CANCEL}] stops it",
                job.display
            ),
        )
    });
    let _ = core.update(|cx| {
        set_activity(
            cx.editor(),
            INSTALL,
            Some(Activity {
                text: format!("{} grammar", job.display),
                failed: false,
                running: true,
                command: Some(CANCEL),
            }),
        )
    });
    let result = build_steps(core, job, permission).await;
    let _ = core.update(|cx| set_activity(cx.editor(), INSTALL, None));
    result
}

async fn build_steps(
    core: &AsyncCx,
    job: &Job,
    permission: Permission,
) -> Result<Option<Library>, GrammarError> {
    let cpu = core.services().cpu.clone();
    let mut installation = Installation::new(
        job.dir.clone(),
        job.grammar.clone(),
        job.tools.clone(),
        job.request.mode(),
    );
    let mut ran = None;
    loop {
        // Every step runs to its end, so that the installation always comes back to clean up after itself.
        let stepped = cpu
            .run(Prio::Io, CancelToken::never(), move |_| {
                let step = installation.step(ran);
                (installation, step)
            })
            .await;
        let Ok((back, step)) = stepped else {
            return Err(GrammarError::Cancelled);
        };
        installation = back;
        let (call, context, kill) = match step? {
            Step::Built(library) => return Ok(Some(library)),
            Step::Git(call) => (call, ChildContext::Git, KillPolicy::immediate()),
            Step::Compiler(call) => (call, ChildContext::Compile, KillPolicy::compile()),
        };
        let allowed = !matches!(context, ChildContext::Git) || permission.allows(core, job);
        if allowed && !job.cancel.is_cancelled() {
            let jobs = &core.services().jobs;
            let result = run_program(jobs, &job.display, call, context, kill, &job.cancel).await;
            // A killed program's exit status says nothing about the grammar.
            if !job.cancel.is_cancelled() {
                ran = Some(result);
                continue;
            }
        }
        let _ = cpu
            .run(Prio::Io, CancelToken::never(), move |_| installation.abandon())
            .await;
        job.cancel.check()?;
        return Ok(None);
    }
}

/// Count both streams because MSVC's `cl` writes diagnostics to stdout.
const OUTPUT_LIMIT: usize = 64 * 1024;

pub(crate) async fn run_program(
    jobs: &Jobs,
    display: &str,
    call: CompilerCall,
    context: ChildContext,
    kill: KillPolicy,
    cancel: &CancelToken,
) -> io::Result<CallResult> {
    let spec = JobSpec {
        label: format!("{display} grammar: {}", call.program.to_string_lossy()),
        program: call.program,
        args: call.args,
        cwd: call.dir,
        context,
        // MSVC's `cl` needs the installation environment to find headers.
        extra_env: call
            .env
            .into_iter()
            .map(|(name, value)| (name, Some(value)))
            .collect(),
        io: JobIo::Pipes {
            stdin: false,
            stdout: Capture::Collect { limit: OUTPUT_LIMIT },
            stderr: Capture::Collect { limit: OUTPUT_LIMIT },
        },
        input: None,
        session: Session::Group,
        owner: Owner::Feature("language packs"),
        kill,
        cancel: cancel.clone(),
        query_on_exit: false,
    };
    let finished = jobs.run(spec).await.map_err(io::Error::other)?;
    Ok(CallResult {
        success: finished.exit.success(),
        output: program_output(finished.exit.success(), &finished.stdout, &finished.stderr),
    })
}

fn program_output(success: bool, stdout: &[u8], stderr: &[u8]) -> String {
    let mut output = String::from_utf8_lossy(stdout).into_owned();
    if !success && !stderr.is_empty() {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str(&String::from_utf8_lossy(stderr));
    }
    output
}

/// Release only this request's slot. A new definition can supersede a build
/// or a trust question without changing the pack itself.
fn finish_pending(ed: &mut Editor, name: &str, cancel: &CancelToken) -> Option<LanguageId> {
    let current = target(ed, name);
    let entry = ed.ext.get_mut::<Packs>()?.entry_mut(name)?;
    let State::Pending(active, def) = &entry.state else {
        return None;
    };
    if !active.same(cancel) {
        return None;
    }
    let id = current.filter(|d| Arc::ptr_eq(d, def)).map(|d| d.id);
    entry.state = State::Idle;
    id
}

fn land(core: &AsyncCx, job: &Job, outcome: Result<Library, GrammarError>, built: bool) -> Outcome {
    let landed = core.update(|cx| {
        let Some(id) = finish_pending(cx.editor(), &job.name, &job.cancel) else {
            return Outcome::Skipped;
        };
        match outcome {
            // Leave the pack idle so the next visit can retry without an explicit install.
            Err(GrammarError::Cancelled) => Outcome::Skipped,
            outcome => {
                let installed = outcome.map_err(|err| err.to_string()).and_then(|library| {
                    install_grammar(cx.editor(), id, job, &library.path)?;
                    Ok(library.restart)
                });
                match installed {
                    Ok(restart) => {
                        if restart {
                            cx.editor().message(format!(
                                "Built the {} grammar. Restart ned to use the new build.",
                                job.display
                            ));
                        } else if built {
                            cx.editor().message(format!("Built the {} grammar", job.display));
                        }
                        ensure_injected(cx, &job.grammar.injects);
                        Outcome::Installed
                    }
                    Err(reason) => {
                        failed(cx.editor(), &job.name, &reason);
                        Outcome::Failed
                    }
                }
            }
        }
    });
    landed.unwrap_or(Outcome::Skipped)
}

fn failed(ed: &mut Editor, name: &str, reason: &str) {
    let reason: Arc<str> = Arc::from(one_line(reason));
    let Some(entry) = ed.ext.get_mut::<Packs>().and_then(|p| p.entry_mut(name)) else {
        return;
    };
    entry.state = State::Failed(Arc::clone(&reason));
    let display = Arc::clone(&entry.display);
    report_failure(ed, &display, &reason);
}

fn report_failure(ed: &mut Editor, display: &str, reason: &str) {
    ed.message(format!(
        "Cannot install the {display} grammar: {reason} (\\[{INSTALL}] to try again)"
    ));
}

fn ensure_injected(cx: &mut Cx<'_>, injects: &[Arc<str>]) {
    for name in injects {
        ensure(cx, name);
    }
}

fn one_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" | ")
}

fn install_grammar(ed: &mut Editor, id: LanguageId, job: &Job, library: &Path) -> Result<(), String> {
    set_grammar(ed, id, Some(job.grammar.spec(library.to_path_buf())))?;
    if let Some(entry) = ed.ext.get_mut::<Packs>().and_then(|p| p.entry_mut(&job.name)) {
        entry.state = State::Ready;
    }
    Ok(())
}

/// Buffers that use this language through an injection also need to parse again.
fn set_grammar(ed: &mut Editor, id: LanguageId, grammar: Option<GrammarSpec>) -> Result<(), String> {
    let current = languages::languages(ed)
        .get(id)
        .ok_or_else(|| format!("no language {id:?}"))?;
    if current.grammar != grammar {
        let mut registry = Languages::clone(languages::languages(ed));
        let mut def = LanguageDef::clone(&current);
        def.grammar = grammar;
        registry.define(def).map_err(|err| err.to_string())?;
        ed.ext.insert(EditorLanguages(Arc::new(registry)));
    }
    languages::redefined(ed, id);
    Ok(())
}

fn install_command(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        require_window(&core)?;
        if matches!(inv.prefix, Prefix::Universal(_)) {
            return install_all(&core, &inv).await;
        }
        let name = match args.get(0) {
            Some(ArgValue::Text(name) | ArgValue::Value(Value::Str(name))) => Arc::clone(name),
            _ => read_pack(&core, &inv).await?,
        };
        core.update(|cx| {
            let entry = match cx.editor().ext.get::<Packs>().and_then(|p| p.entry(&name)) {
                Some(e) if e.installable() => e,
                Some(e) if e.listed() => {
                    return Err(CmdError::user(format!(
                        "The {} grammar ships with ned; set language.grammar_sources to build another",
                        e.display
                    )));
                }
                _ => {
                    return Err(CmdError::user(format!(
                        "No language pack {name} with a grammar to build"
                    )));
                }
            };
            if entry.in_progress() {
                let display = &entry.display;
                return Err(CmdError::user(format!(
                    "The {display} grammar install is in progress: \\[{CANCEL}] stops it"
                )));
            }
            start(cx, &name, Request::Install(Mode::Rebuild))
                .map_err(|reason| CmdError::user(format!("Cannot build the {name} grammar: {reason}")))
        })?
    })
}

/// First use of a replacement definition cannot wait on its predecessor's job.
fn needs_build(ed: &mut Editor, name: &str) -> bool {
    let Some(def) = target(ed, name) else { return false };
    let Some(entry) = ed.ext.get_mut::<Packs>().and_then(|p| p.entry_mut(name)) else {
        return false;
    };
    if let State::Pending(_, old) = &entry.state
        && !Arc::ptr_eq(old, &def)
    {
        entry.reset();
    }
    def.grammar.is_none()
        && entry.installable()
        && matches!(entry.state, State::Idle | State::MissingTools(..))
}

pub(crate) fn missing(ed: &Editor, def: &LanguageDef) -> bool {
    def.grammar.is_none()
        && ed
            .ext
            .get::<Packs>()
            .and_then(|p| p.of_language(def.id))
            .is_some_and(Entry::installable)
}

async fn read_pack(core: &AsyncCx, inv: &Invocation) -> Result<Arc<str>, CmdError> {
    let (choices, current) = core.read(|r| {
        let ed = r.editor();
        let packs = ed.ext.get::<Packs>();
        let choices = packs.map(Packs::installable_choices).unwrap_or_default();
        let current = ed
            .buffers
            .get(inv.buffer)
            .and_then(|b| mode_language(ed, b.major))
            .and_then(|id| packs?.of_language(id))
            .filter(|entry| entry.listed())
            .map_or_else(|| Arc::from(""), |entry| Arc::clone(&entry.name));
        (choices, current)
    })?;
    let spec = ArgSpec::Choose {
        prompt: Arc::from("Language: "),
        source: ned_core::command::SourceSpec::Annotated(Arc::from(choices)),
    };
    match ask_with_default(core, Asker::of(inv), &spec, &current).await? {
        ArgValue::Text(name) if !name.is_empty() => Ok(name),
        _ if !current.is_empty() => Ok(current),
        _ => Err(CmdError::user("No language pack named")),
    }
}

/// Backgrounding detaches the invocation's quit token, so the batch needs its own stop token.
async fn install_all(core: &AsyncCx, inv: &Invocation) -> CmdResult {
    let names = core.read(|r| {
        r.editor()
            .ext
            .get::<Packs>()
            .map(Packs::missing)
            .unwrap_or_default()
    })?;
    let stop = CancelToken::detached();
    core.update(|cx| {
        if let Some(packs) = cx.editor().ext.get_mut::<Packs>() {
            packs.batches.push(stop.clone());
        }
    })?;
    let (mut ready, mut failed_packs) = (0, Vec::new());
    for name in &names {
        if inv.cancel.is_cancelled() || stop.is_cancelled() {
            break;
        }
        // A visit or a source change can supersede a queued install. Only an individual install
        // asks about native code from a package's untrusted repository.
        let job = core.update(|cx| {
            let ed = cx.editor();
            let entry = ed.ext.get::<Packs>()?.entry(name)?;
            if !entry.needs_install() || target(ed, name)?.grammar.is_some() {
                return None;
            }
            Some(job(cx, name, Request::Install(Mode::Ensure)))
        })?;
        let outcome = match job {
            None => continue,
            Some(Ok(job)) => run_until_quit(core, inv, job).await,
            Some(Err(reason)) => {
                core.update(|cx| failed(cx.editor(), name, &reason))?;
                Outcome::Failed
            }
        };
        match outcome {
            Outcome::Installed => ready += 1,
            Outcome::Failed => failed_packs.push(Arc::clone(name)),
            Outcome::Skipped => {}
        }
    }
    let stopped = inv.cancel.is_cancelled() || stop.is_cancelled();
    core.update(|cx| {
        if let Some(packs) = cx.editor().ext.get_mut::<Packs>() {
            packs.batches.retain(|b| !b.same(&stop));
        }
    })?;
    let mut summary = format!("Language pack grammars: {ready} ready");
    if !failed_packs.is_empty() {
        let names: Vec<&str> = failed_packs.iter().map(|n| &**n).collect();
        summary.push_str(&format!(
            ", {} failed ({}); see Messages",
            names.len(),
            names.join(", ")
        ));
    }
    if stopped {
        summary.push_str("; stopped");
    }
    core.update(|cx| cx.editor().message(summary))?;
    if stopped { Err(CmdError::Quit) } else { Ok(()) }
}

fn cancel_command(core: AsyncCx, _inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| {
            let ed = cx.editor();
            let Some(packs) = ed.ext.get_mut::<Packs>() else {
                return;
            };
            for batch in packs.batches.drain(..) {
                batch.cancel();
            }
            let mut stopped: Vec<Arc<str>> = Vec::new();
            for entry in &mut packs.entries {
                if entry.in_progress() {
                    entry.reset();
                    stopped.push(Arc::clone(&entry.display));
                }
            }
            let text = if stopped.is_empty() {
                "No grammar is being built".to_owned()
            } else {
                format!("Stopped building the {} grammar", stopped.join(", "))
            };
            set_activity(ed, INSTALL, None);
            ed.message(text);
        })?;
        Ok(())
    })
}

async fn run_until_quit(core: &AsyncCx, inv: &Invocation, job: Job) -> Outcome {
    let stop = job.cancel.clone();
    let quit = pin!(inv.cancel.cancelled());
    match select(pin!(run(core, job)), quit).await {
        Either::Left((loaded, _)) => loaded,
        Either::Right(((), build)) => {
            stop.cancel();
            build.await
        }
    }
}

fn on_grammar_sources(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let sources = args.first().and_then(GrammarSources::from_value).ok_or_else(|| {
        CmdError::user("Expected a map of grammar sources with valid git, rev and subpath values")
    })?;
    let ed = cx.editor();
    if let Some(packs) = ed.ext.get::<Packs>() {
        let changed: Vec<_> = packs
            .entries
            .iter()
            .filter(|e| e.replacement.as_ref() != sources.0.get(&e.name))
            .map(|e| e.name.clone())
            .collect();
        for name in changed {
            replace_source(ed, &name, sources.0.get(&name)).map_err(CmdError::user)?;
        }
    }
    Ok(Value::Nil)
}

/// Unknown packs pick up the override at registration.
fn replace_source(ed: &mut Editor, name: &str, source: Option<&SourceOverride>) -> Result<(), String> {
    let Some(entry) = ed.ext.get_mut::<Packs>().and_then(|p| p.entry_mut(name)) else {
        return Ok(());
    };
    entry.reset();
    entry.replacement = source.cloned();
    let grammar = if source.is_none() {
        entry.definition().and_then(|d| d.grammar.clone())
    } else {
        None
    };
    let id = entry.id;
    set_grammar(ed, id, grammar)
}

struct DirectoryRead(WeakShared<LocalBoxFuture<'static, ()>>, CancelToken);

fn on_packs_dir(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(old) = cx.editor().ext.remove::<DirectoryRead>() {
        old.1.cancel();
    }
    let Some(dir) = args.first().and_then(Value::as_str).filter(|d| !d.is_empty()) else {
        return Ok(Value::Nil);
    };
    let dir = PathBuf::from(dir);
    let cpu = cx.services().cpu.clone();
    let core = cx.core();
    let cancel = CancelToken::detached();
    let token = cancel.clone();
    let read = async move {
        if let Ok(found) = cpu
            .run(Prio::Io, token.clone(), move |_| pack::read_dir(&dir))
            .await
            && !token.is_cancelled()
        {
            let _ = core.update(|cx| {
                define_read(cx, found, None);
                packs_defined(cx);
            });
        }
    }
    .boxed_local()
    .shared();
    if let Some(pending) = read.downgrade() {
        cx.editor().ext.insert(DirectoryRead(pending, cancel));
    }
    cx.spawn(TaskScope::Detached, "language packs", move |_| Box::pin(read));
    Ok(Value::Nil)
}

pub(crate) async fn wait_for_packs(core: &AsyncCx, inv: &Invocation) -> CmdResult {
    if let Some(read) = core.read(|r| {
        r.editor()
            .ext
            .get::<DirectoryRead>()
            .and_then(|read| read.0.upgrade())
    })? {
        let activity = ned_core::redisplay::modeline::RunningActivity::begin(
            core,
            "pack-read",
            "Reading language packs".to_owned(),
        )?;
        activity.wait(inv, read).await?;
    }
    Ok(())
}

/// Only a complete scan proves that a missing pack was removed.
fn define_read(cx: &mut Cx<'_>, read: Vec<Result<PackFiles, PackError>>, mut package: Option<&mut Package>) {
    let complete = read.iter().all(Result::is_ok);
    let mut files = Vec::new();
    for pack in read {
        match pack {
            Ok(pack) => files.push(pack),
            Err(err) => cx.editor().message(format!("[ned][error] {err}")),
        }
    }
    if complete && let Some(package) = package.as_deref_mut() {
        package.units.retain(|name, unit| {
            if files.iter().any(|file| file.name == *name) {
                return true;
            }
            ned_core::unit::rollback(cx, *unit);
            false
        });
    }
    if !files.is_empty() {
        define(cx, &files, package);
    }
}

pub(crate) fn define_packs(cx: &mut Cx<'_>, files: &[PackFiles]) {
    define(cx, files, None);
    packs_defined(cx);
}

/// Start the read before other activation handlers run. Keep live definitions until it finishes.
fn on_package(cx: &mut Cx<'_>, name: &str, source: Option<(&Path, &str)>) {
    let Some(packs) = cx.editor().ext.get_mut::<Packs>() else {
        return;
    };
    let units = packs
        .packages
        .remove(name)
        .map(|old| {
            old.read.cancel();
            old.units
        })
        .unwrap_or_default();
    let Some((dir, source)) = source else {
        for unit in units.into_values() {
            ned_core::unit::rollback(cx, unit);
        }
        return;
    };
    let name: Arc<str> = Arc::from(name);
    let read = packs.cancel.child();
    packs.packages.insert(
        Arc::clone(&name),
        Package {
            read: read.clone(),
            source: Arc::from(source),
            units,
        },
    );
    let dir = dir.to_owned();
    let cpu = cx.services().cpu.clone();
    cx.spawn(TaskScope::Detached, "package language packs", move |core| {
        Box::pin(async move {
            let package = Arc::clone(&name);
            let found = cpu
                .run(Prio::Io, read.clone(), move |_| {
                    pack::read_package(&dir, &package)
                })
                .await;
            if let Ok(found) = found
                && !read.is_cancelled()
            {
                let _ = core.update(|cx| replace_package(cx, &name, found));
            }
        })
    });
}

fn replace_package(cx: &mut Cx<'_>, name: &str, found: Vec<Result<PackFiles, PackError>>) {
    let Some((name, mut package)) = cx
        .editor()
        .ext
        .get_mut::<Packs>()
        .and_then(|p| p.packages.remove_entry(name))
    else {
        return;
    };
    define_read(cx, found, Some(&mut package));
    if !package.units.is_empty()
        && let Some(packs) = cx.editor().ext.get_mut::<Packs>()
    {
        packs.packages.insert(name, package);
        packs_defined(cx);
    }
}

/// Package trust follows the repository and revision. Refusing a download follows the
/// language even when the pack changes pins or shares a repository with another pack.
const GRAMMAR_TRUST: &str = "grammar";
const GRAMMAR_INSTALL: &str = "grammar-install";

/// Cancelling one pack's offer leaves shared repository trust alone. The
/// store keeps only one revision per key, so give each offer its own key.
fn package_offer(job: &Job) -> String {
    format!("{}@{} {}", job.name, job.grammar.rev, job.grammar.git)
}

fn has_window(ed: &Editor) -> bool {
    ed.frames.keys().any(|frame| server::window_ready(ed, frame))
}

pub(crate) fn require_window(core: &AsyncCx) -> CmdResult {
    if !core.read(|r| has_window(r.editor()))? {
        return Err(CmdError::user("Open a window to install a grammar"));
    }
    Ok(())
}

fn automatic(ed: &Editor) -> bool {
    opt(ed, AUTO_INSTALL, BufferId::default(), ViewId::default())
}

fn file_language(ed: &Editor, view: ViewId) -> Option<LanguageId> {
    let buffer = ed.buffers.get(ed.views.get(view)?.buffer)?;
    if buffer.kind != BufferKind::File
        || buffer.props.role != Role::File
        || buffer.file.is_none()
        || buffer.flags.contains(BufferFlags::LOADING)
        || ned_core::compare::of_view(ed, view).is_some()
        || ed
            .ext
            .get::<ned_core::view::PreviewWindow>()
            .is_some_and(|preview| (preview.0)(ed, view))
        || !server::window_ready(ed, ed.frame_showing(view)?)
    {
        return None;
    }
    mode_language(ed, buffer.major)
}

fn selected(ed: &Editor) -> Option<ViewId> {
    let frame = server::current(ed).filter(|&frame| server::window_ready(ed, frame))?;
    ops::selected(ed, frame)
}

fn ready(cx: &mut Cx<'_>) -> bool {
    if !cx.gate().open() {
        return false;
    }
    let ed = cx.editor();
    ed.phase() == ned_display::CorePhase::Running
        && choice::can_offer(ed)
        && !crate::isearch::active_in(ed, selected(ed))
        && !ned_core::session::record::restoring(ed)
        && !server::exiting(ed)
}

fn ready_to_ask(cx: &mut Cx<'_>, request: Request) -> bool {
    // The approval key also cycles a paste. A pause does not end that command sequence.
    if request == Request::Visit && selected(cx.editor()).is_some_and(|v| ned_core::kill::yank_active(cx, v))
    {
        return false;
    }
    choice::ready_to_offer(cx)
}

/// Only a loaded host's manifest can grant automatic installation to a dependency.
/// Parser discoveries (such as a Markdown fence) never add an edge to this walk.
fn in_file(
    packs: &Packs,
    language: LanguageId,
    auto: bool,
    wants: impl Fn(&Entry) -> bool,
) -> Option<&Entry> {
    let mut languages: SmallVec<[LanguageId; 4]> = smallvec::smallvec![language];
    let mut next = 0;
    while let Some(&id) = languages.get(next) {
        next += 1;
        let Some(entry) = packs.of_language(id) else {
            continue;
        };
        if wants(entry) {
            return Some(entry);
        }
        if auto
            && matches!(entry.state, State::Ready)
            && let Some(grammar) = entry.manifest_grammar()
        {
            for name in &grammar.injects {
                if let Some(dep) = packs.entry(name)
                    && !languages.contains(&dep.id)
                {
                    languages.push(dep.id);
                }
            }
        }
    }
    None
}

/// Questions belong to the selected file. Automatic downloads may also serve visible splits.
fn find_shown(ed: &Editor, wants: impl Fn(&Entry) -> bool) -> Option<&Entry> {
    let packs = ed.ext.get::<Packs>()?;
    let focused = selected(ed);
    let auto = automatic(ed);
    let find = |view| {
        in_file(packs, file_language(ed, view)?, auto, |entry| {
            (Some(view) == focused || entry.package().is_none()) && wants(entry)
        })
    };
    if let Some(found) = focused.and_then(find) {
        return Some(found);
    }
    if !auto {
        return None;
    }
    ops::visible_windows(ed)
        .into_iter()
        .filter(|v| Some(*v) != focused)
        .find_map(find)
}

fn shown(ed: &Editor, language: LanguageId) -> bool {
    find_shown(ed, |entry| entry.id == language).is_some()
}

fn waiting(ed: &Editor) -> Option<(&Entry, Request)> {
    let packs = ed.ext.get::<Packs>()?;
    let auto = automatic(ed);
    let resume = |entry: &Entry| match entry.state {
        State::Waiting(Request::Visit) => true,
        State::Declined => auto && entry.package().is_none(),
        State::MissingTools(revision, _) => revision != packs.tools_revision,
        _ => false,
    };
    let mut has_visit = false;
    for entry in &packs.entries {
        // An explicit request can concern a language with no open file or no major mode.
        if let State::Waiting(request @ Request::Install(_)) = entry.state {
            return Some((entry, request));
        }
        has_visit |= resume(entry);
    }
    if !has_visit {
        return None;
    }
    let entry = find_shown(ed, |entry| {
        resume(entry) && target(ed, &entry.name).is_some_and(|def| def.grammar.is_none())
    })?;
    Some((entry, Request::Visit))
}

/// Switching windows or closing a prompt need not attach the syntax state again.
fn check_windows(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    if let Some(packs) = ed.ext.get::<Packs>()
        && let Some(q) = &packs.question
    {
        if !ed.prompts.is_empty()
            && (selected(ed) != Some(q.view)
                || !shown(ed, q.language)
                || (automatic(ed)
                    && packs
                        .of_language(q.language)
                        .is_none_or(|e| e.package().is_none())))
        {
            q.cancel.cancel();
        }
        return;
    }
    if !ready(cx) || selected(cx.editor()).is_none() {
        return;
    }
    let ed = cx.editor();
    let Some((entry, request)) = waiting(ed) else {
        return;
    };
    let name = Arc::clone(&entry.name);
    let may_ask = entry.package().is_some() || (request == Request::Visit && !automatic(ed));
    if may_ask && !ready_to_ask(cx, request) {
        return;
    }
    if let Err(reason) = start(cx, &name, request) {
        failed(cx.editor(), &name, &reason);
    }
}

fn untrusted() -> State {
    State::Failed("its package's grammar source is not trusted".into())
}

fn install_question(display: &str, git: &str) -> String {
    format!("Install the {display} grammar from {}?", repository_name(git))
}

/// Only a single-pack install may ask again after a package trust refusal.
fn question(cx: &mut Cx<'_>, job: &Job) -> Result<Option<String>, State> {
    let grammar = &job.grammar;
    if let Some(package) = &job.package {
        let store = &cx.services().store;
        let dismissed = || {
            let offer = package_offer(job);
            trust::decision(store, Path::new(&offer), GRAMMAR_INSTALL, &grammar.rev) == TrustState::Denied
        };
        return match trust::decision(store, Path::new(&*grammar.git), GRAMMAR_TRUST, &grammar.rev) {
            TrustState::Trusted => Ok(None),
            _ if job.request == Request::Install(Mode::Ensure) => Err(untrusted()),
            decision if job.request == Request::Visit && (decision == TrustState::Denied || dismissed()) => {
                Err(State::Declined)
            }
            _ => Ok(Some(format!(
                "Package {package}'s language pack {} builds native code from {} at {}. Trust it?",
                job.name, grammar.git, grammar.rev
            ))),
        };
    }
    if job.request != Request::Visit || automatic(cx.editor()) {
        return Ok(None);
    }
    if trust::decision(
        &cx.services().store,
        Path::new(&*job.name),
        GRAMMAR_INSTALL,
        &job.name,
    ) == TrustState::Denied
    {
        return Err(State::Declined);
    }
    Ok(Some(install_question(&job.display, &grammar.git)))
}

/// Check the same programs and child search paths the build will use, including MSVC and Zig.
#[expect(clippy::disallowed_methods, reason = "looks up programs on the I/O pool")]
async fn check_tools(core: &AsyncCx, job: &Job, fetch: bool) -> Result<(), String> {
    let jobs = core.services().jobs.clone();
    if !jobs.available() {
        return Err("ned cannot start external programs".to_owned());
    }
    let tools = job.tools.clone();
    let dir = job.dir.root().to_owned();
    core.services()
        .cpu
        .run(Prio::Io, job.cancel.clone(), move |_| {
            let find = |program: &std::ffi::OsStr, context, what| {
                let path = jobs.search_path(context);
                ned_proc::find_program(program, path.as_deref(), &dir)
                    .map_err(|err| format!("cannot run {what} ({}): {err}", program.to_string_lossy()))
            };
            if fetch {
                find(&tools.git, ChildContext::Git, "git")?;
            }
            find(
                &Driver::of(&tools.cc, false).program,
                ChildContext::Compile,
                "the C compiler",
            )?;
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())?
}

fn current(ed: &Editor, job: &Job) -> bool {
    let Some(entry) = ed.ext.get::<Packs>().and_then(|packs| packs.entry(&job.name)) else {
        return false;
    };
    matches!(&entry.state, State::Pending(token, def)
        if token.same(&job.cancel) && !token.is_cancelled()
            && target(ed, &job.name).is_some_and(|d| Arc::ptr_eq(&d, def)))
}

fn may_start(cx: &mut Cx<'_>, job: &Job) -> bool {
    if job.request == Request::Visit {
        ready(cx) && shown(cx.editor(), job.id)
    } else {
        has_window(cx.editor())
    }
}

async fn prepare_install(core: &AsyncCx, job: &Job, status: &Status) -> Result<Option<Offer>, State> {
    let cached = matches!(status, Status::Built(_));
    if !cached {
        if !core.update(|cx| may_start(cx, job)).unwrap_or(false) {
            return Err(State::Waiting(job.request));
        }
        check_tools(core, job, *status == Status::Missing)
            .await
            .map_err(|reason| State::MissingTools(job.tools_revision, reason.into()))?;
    }
    if job.package.is_some()
        || (job.request == Request::Visit && !core.read(|r| automatic(r.editor())).unwrap_or(false))
    {
        trust::stores_ready(core).await;
    }
    // Recheck focus, the source and the prompt stack after the disk reads. No other task
    // runs between this update and the first poll of the question.
    core.update(|cx| {
        if !current(cx.editor(), job) {
            return Err(State::Idle);
        }
        let label = question(cx, job);
        if cached && matches!(label, Ok(None)) {
            return Ok(None);
        }
        if !may_start(cx, job) {
            return Err(State::Waiting(job.request));
        }
        let Some(label) = label? else { return Ok(None) };
        if !ready(cx) || selected(cx.editor()).is_none() || !ready_to_ask(cx, job.request) {
            return Err(State::Waiting(job.request));
        }
        let map = match job.request {
            Request::Visit => choice::OFFER_MAP,
            Request::Install(_) => choice::TRUST_MAP,
        };
        let (asker, input) =
            choice::offer(cx, job.cancel.child(), INSTALL, map).ok_or(State::Waiting(job.request))?;
        if job.request == Request::Visit
            && let Some(packs) = cx.editor().ext.get_mut::<Packs>()
        {
            packs.question = Some(Question {
                view: asker.origin,
                language: job.id,
                cancel: asker.cancel.clone(),
            });
        }
        Ok(Some(Offer {
            asker,
            label,
            _input: input,
        }))
    })
    .map_err(|_| State::Idle)?
}

async fn ask(core: &AsyncCx, job: &Job, offer: Offer) -> Result<(), State> {
    let frame = offer.asker.frame;
    let answer = choice::trusts(core, offer.asker, &offer.label).await;
    core.update(|cx| {
        if job.request == Request::Visit
            && let Some(packs) = cx.editor().ext.get_mut::<Packs>()
        {
            packs.question = None;
        }
        let ed = cx.editor();
        if !current(ed, job) {
            return Err(State::Idle);
        }
        // A withdrawn question has no answer. Closing a frame also aborts its
        // prompts with Quit. A submitted decision belongs to the original file.
        if matches!(answer, Err(CmdError::Cancelled))
            || (matches!(answer, Err(CmdError::Quit)) && !server::window_ready(ed, frame))
        {
            return Err(State::Waiting(job.request));
        }
        if job.package.is_some() {
            if job.request == Request::Visit && matches!(answer, Err(CmdError::Quit)) {
                decide_grammar(cx, GRAMMAR_INSTALL, &package_offer(job), &job.grammar.rev, false);
                return Err(State::Declined);
            }
            if let Ok(trusted) = answer {
                decide_grammar(cx, GRAMMAR_TRUST, &job.grammar.git, &job.grammar.rev, trusted);
                if !trusted && job.request == Request::Visit {
                    return Err(State::Declined);
                }
            }
            return if matches!(answer, Ok(true)) {
                Ok(())
            } else {
                Err(untrusted())
            };
        }
        match answer {
            Ok(true) => Ok(()),
            Ok(false) | Err(CmdError::Quit) => {
                decide_grammar(cx, GRAMMAR_INSTALL, &job.name, &job.name, false);
                Err(State::Declined)
            }
            Err(_) => Err(State::Waiting(job.request)),
        }
    })
    .map_err(|_| State::Idle)?
}

fn skip(core: &AsyncCx, job: &Job, state: State) -> Outcome {
    core.update(|cx| {
        let ed = cx.editor();
        if finish_pending(ed, &job.name, &job.cancel).is_none() || job.cancel.is_cancelled() {
            return Outcome::Skipped;
        }
        let reason = match &state {
            State::MissingTools(_, reason) if job.request != Request::Visit => Some(reason),
            State::Failed(reason) => Some(reason),
            _ => None,
        };
        let outcome = if let Some(reason) = reason {
            report_failure(ed, &job.display, &one_line(reason));
            Outcome::Failed
        } else {
            Outcome::Skipped
        };
        if let Some(entry) = ed.ext.get_mut::<Packs>().and_then(|p| p.entry_mut(&job.name)) {
            entry.state = state;
        }
        outcome
    })
    .unwrap_or(Outcome::Skipped)
}

fn decide_grammar(cx: &mut Cx<'_>, file: &'static str, key: &str, rev: &str, trusted: bool) {
    let part = trust::Pending {
        file,
        sha256: rev.to_string(),
        content: Arc::from(format!("{key} {rev}")),
        items: vec![format!("the grammar at {key}")],
    };
    let decision = if trusted {
        trust::Decision::Trusted
    } else {
        trust::Decision::Denied
    };
    let now = ned_store::unix_seconds(SystemTime::now());
    trust::decide(&cx.services().store, Path::new(key), &[part], decision, now);
}

/// Resolve waiting mode declarations and options before redetecting open files.
fn packs_defined(cx: &mut Cx<'_>) {
    if let Some(hook) = cx.editor().ext.get::<languages::PacksDefined>() {
        let hook = hook.0.clone();
        cx.fire(&hook, Vec::new(), Some(Box::new(|cx, _| redetect_plain(cx))));
    } else {
        redetect_plain(cx);
    }
}

/// Files opened before startup packs loaded may still be in a fallback mode.
fn redetect_plain(cx: &mut Cx<'_>) {
    let plain = ned_core::mode::named(cx.editor(), ned_core::mode::detect::TEXT_MODE);
    let visited: Vec<(BufferId, ModeId, PathBuf, Text)> = cx
        .editor()
        .buffers
        .iter()
        .filter(|(_, b)| b.major == PLAIN || Some(b.major) == plain)
        .filter_map(|(id, b)| Some((id, b.major, b.file.as_ref()?.path.clone(), b.text().clone())))
        .collect();
    for (buffer, major, path, text) in visited {
        let mode = detect(cx.editor(), Some(&path), &text).filter(|&m| m != PLAIN && m != major);
        if let Some(mode) = mode
            && let Err(err) = set_major(cx, buffer, mode)
        {
            cx.editor().report_error("set_mode", &CmdError::from(err));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_install_question_names_the_language_and_its_repository() {
        let js = pack::builtin().iter().find(|p| p.name() == "javascript").unwrap();
        let pack = Pack::parse(LanguageId(1), &js.files()).unwrap();
        let grammar = pack.grammar.unwrap();
        assert_eq!(
            install_question(&pack.def.display_name, &grammar.git),
            "Install the JavaScript grammar from github.com/tree-sitter/tree-sitter-javascript?"
        );
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let local = dir.join("tree-sitter-example");
        assert_eq!(
            install_question("Example", &local.to_string_lossy()),
            format!(
                "Install the Example grammar from {}/tree-sitter-example?",
                ned_platform::path::shown(dir)
            )
        );
    }

    #[test]
    fn dynamic_builtins_have_a_pinned_source_for_installs_without_a_checkout() {
        let languages = Languages::builtin().unwrap();
        for spec in languages.iter().filter_map(|def| def.grammar.as_ref()) {
            let source = upstream(spec);
            assert_eq!(
                source.is_some(),
                spec.link == ned_lang::Link::Dynamic,
                "{}",
                spec.name
            );
            if let Some(grammar) = source {
                assert_eq!(grammar.name, spec.name);
                assert_eq!(grammar.symbol, spec.symbol);
                assert_eq!(grammar.rev.len(), 40);
            }
        }
    }

    #[test]
    fn a_new_definition_supersedes_a_pending_pack_build() {
        let mut ed = Editor::new(ned_display::RouteEpoch::new());
        let core = ed.units.open("ned-core");
        ned_core::install(&mut Registrar::new(&mut ed, core, OwnerClass::Base)).unwrap();
        let unit = ed.units.open("packs");
        install(&mut Registrar::new(&mut ed, unit, OwnerClass::Base)).unwrap();
        parsed(&mut ed, "scheme").expect("Scheme pack");
        assert!(needs_build(&mut ed, "scheme"));
        let original = target(&ed, "scheme").unwrap();
        let cancel = CancelToken::detached();
        let packs = ed.ext.get_mut::<Packs>().unwrap();
        packs.entry_mut("scheme").unwrap().state = State::Pending(cancel.clone(), original.clone());
        assert!(!needs_build(&mut ed, "scheme"));

        let (registry, _) =
            languages::define(languages::languages(&ed), "scheme", "", &Default::default()).unwrap();
        install_definition(
            &mut Registrar::new(&mut ed, unit, OwnerClass::Base),
            registry,
            original.id,
        );
        assert!(needs_build(&mut ed, "scheme"));
        assert!(cancel.is_cancelled());
        let current = target(&ed, "scheme").unwrap();
        let next = CancelToken::detached();
        let packs = ed.ext.get_mut::<Packs>().unwrap();
        packs.entry_mut("scheme").unwrap().state = State::Pending(next.clone(), current);
        assert_eq!(finish_pending(&mut ed, "scheme", &cancel), None);
        assert!(!needs_build(&mut ed, "scheme"));

        let replacement = GrammarSpec::new("lua");
        set_grammar(&mut ed, original.id, Some(replacement.clone())).unwrap();
        assert_eq!(finish_pending(&mut ed, "scheme", &next), None);
        assert!(matches!(
            ed.ext.get::<Packs>().unwrap().entry("scheme").unwrap().state,
            State::Idle
        ));
        assert_eq!(
            target(&ed, "scheme").unwrap().grammar.as_ref(),
            Some(&replacement)
        );
        assert!(!needs_build(&mut ed, "scheme"));
    }
}
