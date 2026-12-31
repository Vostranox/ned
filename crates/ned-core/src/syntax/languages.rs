// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Language registry for built-ins and `ned.language.define`.
//! The CPU pool prepares grammars and queries. Buffers adopt prewarmed definitions on first use.

use std::io;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, LazyLock};

use ned_base::cpu_pool::Prio;
use ned_base::{BufferId, CancelToken, ErrorKind, LanguageId, ModeId, UnitId};
use ned_lang::grammar::dynamic::{CallResult, CompilerCall, LocalRunner, Runner, Toolchain};
use ned_lang::indent::{CompiledRules, Engine, IndentSpec};
use ned_lang::inject::LoadedLanguages;
use ned_lang::query::{PrepareError, QueryFiles};
use ned_lang::thing::CompiledStructure;
use ned_lang::{Grammar, GrammarConfig, Grammars, LanguageDef, Languages, Queries, QueryKind, QuerySet};
use ned_platform::dirs::Dirs;
use ned_proc::{Capture, ChildContext, JobIo, JobSpec, Jobs, KillPolicy, Owner, Session};
use ned_store::schema::recent::RecentFiles;
use parking_lot::Mutex;
use rustc_hash::FxHashMap;

use crate::buffer::lifecycle::PLAIN;
use crate::command::CmdError;
use crate::cx::{AsyncCx, Cx};
use crate::editor::Editor;
use crate::event::bus::{Scope, Subscription};
use crate::event::kinds::EventKind;
use crate::option::editing::{INDENT_TABS, TAB_WIDTH};
use crate::registry::{RegisterError, Registrar};
use crate::runtime::services::Services;
use crate::value::{Callback, Value};

static BUILTIN: LazyLock<Arc<Languages>> = LazyLock::new(|| {
    Arc::new(Languages::builtin().unwrap_or_else(|err| {
        tracing::error!(target: "ned_core", "the built-in languages do not load: {err}");
        Languages::new()
    }))
});

pub fn builtin_languages() -> &'static Arc<Languages> {
    &BUILTIN
}

#[derive(Clone, Debug)]
pub struct EditorLanguages(pub Arc<Languages>);

/// A package's checkout and load unit name on activation, or `None` on removal.
pub struct PackagePacks(pub fn(&mut Cx<'_>, &str, Option<(&Path, &str)>));

/// Resolve script declarations waiting for modes or languages from a pack read.
pub struct PacksDefined(pub Callback);

pub fn languages(ed: &Editor) -> &Arc<Languages> {
    ed.ext
        .get::<EditorLanguages>()
        .map_or(builtin_languages(), |languages| &languages.0)
}

pub fn language_def(ed: &Editor, b: BufferId) -> Option<Arc<LanguageDef>> {
    let id = mode_language(ed, ed.buffers.get(b)?.major)?;
    languages(ed).get(id)
}

/// The language of major mode `mode`, or of the nearest of its parents that has one.
pub fn mode_language(ed: &Editor, mode: ModeId) -> Option<LanguageId> {
    let mut mode = ed.reg.modes.get(mode);
    while let Some(def) = mode {
        if let Some(id) = def.language {
            return Some(id);
        }
        mode = def.parent.and_then(|parent| ed.reg.modes.get(parent));
    }
    None
}

/// Inherit syntax, structure and indentation before applying overrides. Otherwise use the
/// built-in tables for this name or the defaults of plain text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DefineExtras {
    pub inherit: Option<String>,
    pub offset: Option<u32>,
    pub tab_width: Option<u32>,
    pub use_tabs: Option<bool>,
}

/// Replaces any definition of the same name. Rejects unknown parents and invalid patterns.
pub fn define(
    languages: &Languages,
    name: &str,
    manifest: &str,
    extras: &DefineExtras,
) -> Result<(Languages, LanguageId), CmdError> {
    let invalid = |err: &dyn std::fmt::Display| CmdError::failed(ErrorKind::InvalidArgument, err);
    let mut registry = languages.clone();
    let id = registry.id_for(name);
    let mut def = LanguageDef::from_manifest(id, name, manifest).map_err(|err| invalid(&err))?;
    if let Some(base) = &extras.inherit {
        let base = registry
            .by_name(base)
            .and_then(|id| registry.get(id))
            .ok_or_else(|| invalid(&format!("no language {base} to inherit from")))?;
        def.syntax = Arc::clone(&base.syntax);
        def.structure = Arc::clone(&base.structure);
        def.indent = Arc::clone(&base.indent);
    }
    if extras.offset.is_some() || extras.tab_width.is_some() || extras.use_tabs.is_some() {
        let mut indent = IndentSpec::clone(&def.indent);
        indent.offset = extras.offset.unwrap_or(indent.offset);
        indent.tab_width = extras.tab_width.unwrap_or(indent.tab_width);
        indent.use_tabs = extras.use_tabs.unwrap_or(indent.use_tabs);
        def.indent = Arc::new(indent);
    }
    let id = registry.define(def).map_err(|err| invalid(&err))?;
    Ok((registry, id))
}

pub fn install_definition(reg: &mut Registrar<'_>, registry: Languages, id: LanguageId) {
    let before = Arc::clone(languages(reg.editor()));
    reg.editor().ext.insert(EditorLanguages(Arc::new(registry)));
    record_definition(reg, &before, id);
}

pub fn record_definition(reg: &mut Registrar<'_>, before: &Languages, id: LanguageId) {
    // Inverses run newest first. Restore the modes before refreshing the buffers.
    reg.replacing(id, before.get(id), move |ed, previous| {
        if let Some(all) = ed.ext.get_mut::<EditorLanguages>() {
            Arc::make_mut(&mut all.0).restore(id, previous);
            redefined(ed, id);
        }
    });
    if before.assigned(id)
        && let Some(def) = languages(reg.editor()).get(id)
    {
        retarget_modes(reg, &def);
        redefined(reg.editor(), id);
    }
}

/// On redefinition, remove only language-provided options. A mode may declare the same value.
#[derive(Default)]
struct FromLanguage(FxHashMap<ModeId, Vec<ned_base::OptionId>>);

pub fn note_language_options(ed: &mut Editor, mode: ModeId, options: &[(ned_base::OptionId, Value)]) {
    let provided = options.iter().map(|(option, _)| *option).collect();
    set_from_language(ed, mode, provided);
}

fn set_from_language(ed: &mut Editor, mode: ModeId, provided: Vec<ned_base::OptionId>) {
    let map = &mut ed.ext.get_or_default::<FromLanguage>().0;
    if provided.is_empty() {
        map.remove(&mode);
    } else {
        map.insert(mode, provided);
    }
}

fn retarget_modes(reg: &mut Registrar<'_>, def: &LanguageDef) {
    let ed = reg.editor();
    let modes: Vec<ModeId> = ed
        .reg
        .modes
        .iter()
        .filter(|(id, mode)| mode.language == Some(def.id) && ed.reg.modes.name_of(*id).is_some())
        .map(|(id, _)| id)
        .collect();
    let detect = &def.detect;
    let has_detection =
        !(detect.files.is_empty() && detect.interpreters.is_empty() && detect.first_line.is_none());
    let options = indent_options(ed, def);
    for mode in modes {
        let ed = reg.editor();
        let Some((old_detect, old_options)) = ed
            .reg
            .modes
            .get(mode)
            .map(|m| (m.detect.clone(), m.options.clone()))
        else {
            continue;
        };
        let old_provided = ed
            .ext
            .get::<FromLanguage>()
            .and_then(|f| f.0.get(&mode).cloned())
            .unwrap_or_default();
        let new_detect = if has_detection {
            detect.clone()
        } else {
            old_detect.clone()
        };
        let mut new_options = old_options.clone();
        new_options.retain(|(option, _)| !old_provided.contains(option));
        let mut provided = Vec::new();
        for (option, value) in &options {
            if !new_options.iter().any(|(o, _)| o == option) {
                new_options.push((*option, value.clone()));
                provided.push(*option);
            }
        }
        set_mode_parts(ed, mode, new_detect, new_options);
        set_from_language(ed, mode, provided);
        // Chained like the registry's replacement, so the mode follows the definition left in force.
        let old = (old_detect, old_options, old_provided);
        reg.replacing(mode, old, move |ed, (detect, options, provided)| {
            set_mode_parts(ed, mode, detect, options);
            set_from_language(ed, mode, provided);
        });
    }
}

fn set_mode_parts(
    ed: &mut Editor,
    mode: ModeId,
    detect: crate::mode::def::Detect,
    options: Vec<(ned_base::OptionId, Value)>,
) {
    // An older pack can take its mode with it while a language override is still live.
    if ed.reg.modes.name_of(mode).is_none() {
        return;
    }
    let Ok(patterns) = crate::mode::detect::compile(&detect) else {
        return;
    };
    let Some(def) = ed.reg.modes.get_mut(mode) else {
        return;
    };
    def.detect = detect;
    def.options = options;
    crate::mode::detect::add_mode(ed, mode, patterns);
    crate::option::store::invalidate(ed);
}

/// Repeat injection searches with the new registry. A disabled language leaves no layer,
/// and a search in flight may already have chosen the old definition.
pub fn redefined(ed: &mut Editor, id: LanguageId) {
    if let Some(svc) = ed.ext.get_mut::<LanguageService>() {
        svc.forget(id);
    }
    let buffers: Vec<BufferId> = ed
        .buffers
        .iter()
        .filter(|(_, b)| {
            b.ext.get::<super::state::SyntaxState>().is_some_and(|s| {
                s.language() == id
                    || s.queries()
                        .is_some_and(|q| q.get(QueryKind::Injections).is_some())
            })
        })
        .map(|(b, _)| b)
        .collect();
    for b in buffers {
        super::sched::detach(ed, b);
    }
}

pub type UseHook = Rc<dyn Fn(&mut Cx<'_>, LanguageId)>;

#[derive(Default)]
struct UseHooks(Vec<(UnitId, UseHook)>);

/// Run on attachment, including previews, and once per state for each injection lacking a
/// grammar so a pack can load without mode activation.
pub fn on_use(reg: &mut Registrar<'_>, hook: UseHook) {
    let unit = reg.unit();
    let ed = reg.editor();
    ed.ext.get_or_default::<UseHooks>().0.push((unit, hook));
    ed.units.record(
        unit,
        Box::new(move |cx| {
            if let Some(hooks) = cx.editor().ext.get_mut::<UseHooks>() {
                hooks.0.retain(|(owner, _)| *owner != unit);
            }
        }),
    );
}

pub(crate) fn used(cx: &mut Cx<'_>, id: LanguageId) {
    let hooks: Vec<UseHook> = cx
        .editor()
        .ext
        .get::<UseHooks>()
        .map(|hooks| hooks.0.iter().map(|(_, hook)| Rc::clone(hook)).collect())
        .unwrap_or_default();
    for hook in hooks {
        hook(cx, id);
    }
}

#[derive(Clone)]
pub struct Prepared {
    pub grammar: Grammar,
    /// Only highlights and injections are compiled up front. Other queries wait for first use.
    pub queries: Arc<QuerySet>,
    /// `None` when the predicates fail to compile.
    pub structure: Option<Arc<CompiledStructure>>,
    pub rules: Option<Arc<CompiledRules>>,
}

impl std::fmt::Debug for Prepared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Prepared")
            .field("grammar", &self.grammar.name())
            .field("structure", &self.structure.is_some())
            .field("rules", &self.rules.is_some())
            .finish_non_exhaustive()
    }
}

type Warm = Arc<Mutex<FxHashMap<LanguageId, (Arc<LanguageDef>, Prepared)>>>;

pub struct LanguageService {
    grammars: Grammars,
    queries: Arc<Queries>,
    prepared: FxHashMap<LanguageId, Prepared>,
    /// Build and load failures persist until redefinition.
    failed: FxHashMap<LanguageId, Arc<str>>,
    warm: Warm,
    prewarm: CancelToken,
}

impl std::fmt::Debug for LanguageService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LanguageService")
            .field("prepared", &self.prepared.len())
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

impl LanguageService {
    /// User queries take precedence over embedded ones. Without directories, only static and
    /// prebuilt grammars and embedded queries are available.
    fn new(dirs: Option<&Dirs>, runner: Arc<dyn Runner>) -> Self {
        let cache = dirs.map(|dirs| dirs.cache().join("grammars"));
        let files = match dirs {
            Some(dirs) => QueryFiles::with_dirs(vec![dirs.config().join("queries")]),
            None => QueryFiles::embedded(),
        };
        Self {
            grammars: Grammars::new(GrammarConfig::new(cache, runner)),
            queries: Arc::new(Queries::new(files)),
            prepared: FxHashMap::default(),
            failed: FxHashMap::default(),
            warm: Warm::default(),
            prewarm: CancelToken::detached(),
        }
    }

    pub fn grammars(&self) -> &Grammars {
        &self.grammars
    }

    pub fn queries(&self) -> &Arc<Queries> {
        &self.queries
    }

    pub fn prepared(&self, id: LanguageId) -> Option<&Prepared> {
        self.prepared.get(&id)
    }

    pub fn failure(&self, id: LanguageId) -> Option<&Arc<str>> {
        self.failed.get(&id)
    }

    pub fn resolver(&self, languages: Arc<Languages>) -> LoadedLanguages {
        LoadedLanguages {
            languages,
            grammars: self.grammars.clone(),
            queries: Arc::clone(&self.queries),
        }
    }

    pub(crate) fn insert_prepared(&mut self, id: LanguageId, prepared: Prepared) {
        self.prepared.insert(id, prepared);
    }

    /// A prewarm can finish after its definition was replaced.
    pub(crate) fn adopt(&mut self, def: &Arc<LanguageDef>) -> Option<&Prepared> {
        let id = def.id;
        if !self.prepared.contains_key(&id)
            && let Some((warmed, prepared)) = self.warm.lock().remove(&id)
            && Arc::ptr_eq(&warmed, def)
        {
            self.prepared.insert(id, prepared);
        }
        let prepared = self.prepared.get(&id)?;
        // A late prewarm can leave another set in the cache that injection resolution reads.
        self.queries
            .get(id)
            .filter(|q| Arc::ptr_eq(q, &prepared.queries))
            .map(|_| prepared)
    }

    pub fn forget(&mut self, id: LanguageId) {
        self.prepared.remove(&id);
        self.warm.lock().remove(&id);
        self.failed.remove(&id);
        self.queries.invalidate(Some(id));
    }
}

impl Drop for LanguageService {
    fn drop(&mut self) {
        self.prewarm.cancel();
    }
}

#[expect(
    clippy::expect_used,
    reason = "the service is inserted just before it is looked up"
)]
pub fn service<'e>(ed: &'e mut Editor, sv: &Services) -> &'e mut LanguageService {
    if ed.ext.get::<LanguageService>().is_none() {
        let runner = Arc::new(JobsRunner {
            jobs: sv.jobs.clone(),
            rt: sv.rt.clone(),
        });
        let service = LanguageService::new(ed.ext.get::<Dirs>(), runner);
        ed.ext.insert(service);
    }
    ed.ext
        .get_mut::<LanguageService>()
        .expect("the language service was just inserted")
}

/// The language service of an editor without services (tools and tests): grammar builds run on the
/// calling thread, into `cache` when the editor has no directories.
#[expect(
    clippy::expect_used,
    reason = "the service is inserted just before it is looked up"
)]
pub(crate) fn tool_service<'e>(
    ed: &'e mut Editor,
    cache: Option<&std::path::Path>,
) -> &'e mut LanguageService {
    if ed.ext.get::<LanguageService>().is_none() {
        let mut service = LanguageService::new(ed.ext.get::<Dirs>(), Arc::new(LocalRunner));
        if ed.ext.get::<Dirs>().is_none()
            && let Some(cache) = cache
        {
            service.grammars = Grammars::new(GrammarConfig::new(
                Some(cache.to_path_buf()),
                Arc::new(LocalRunner),
            ));
        }
        ed.ext.insert(service);
    }
    ed.ext
        .get_mut::<LanguageService>()
        .expect("the language service was just inserted")
}

/// Changing the definition during preparation returns [`CmdError::Cancelled`].
pub async fn prepare(core: &AsyncCx, id: LanguageId) -> Result<(), CmdError> {
    prepare_at(core, id, Prio::Interactive).await.map(|_| ())
}

/// Returns `None` for a language without a grammar.
pub async fn prepare_at(core: &AsyncCx, id: LanguageId, prio: Prio) -> Result<Option<Prepared>, CmdError> {
    let sv = core.services().clone();
    let start = core.update(|cx| {
        let ed = cx.editor();
        let def = languages(ed).get(id);
        let svc = service(ed, &sv);
        match def {
            None => Err(CmdError::failed(
                ErrorKind::NotFound,
                &format!("unknown language {id:?}"),
            )),
            Some(def) if def.grammar.is_none() => Ok(Err(None)),
            Some(def) => match (svc.adopt(&def).cloned(), svc.failure(id)) {
                (Some(prepared), _) => Ok(Err(Some(prepared))),
                (_, Some(reason)) => Err(CmdError::user(reason.to_string())),
                _ => Ok(Ok((def, svc.grammars.clone(), Arc::clone(&svc.queries)))),
            },
        }
    })??;
    let (def, grammars, queries) = match start {
        Ok(parts) => parts,
        Err(done) => return Ok(done),
    };
    let tok = core
        .invocation()
        .map_or_else(CancelToken::never, |inv| inv.cancel.clone());
    let job_def = Arc::clone(&def);
    let outcome = sv
        .cpu
        .run(prio, tok, move |tok| {
            prepare_blocking(&job_def, &grammars, &queries, tok)
        })
        .await?;
    core.update(|cx| {
        let ed = cx.editor();
        if !languages(ed)
            .get(id)
            .is_some_and(|current| Arc::ptr_eq(&def, &current))
        {
            return Err(CmdError::Cancelled);
        }
        let svc = service(ed, &sv);
        match outcome {
            Ok(prepared) => {
                svc.prepared.insert(id, prepared.clone());
                Ok(Some(prepared))
            }
            Err(PrepareError::Cancelled) => Err(CmdError::Cancelled),
            Err(err) => {
                let reason: Arc<str> = Arc::from(format!("{}: {err}", def.display_name));
                svc.failed.insert(id, Arc::clone(&reason));
                Err(CmdError::user(reason.to_string()))
            }
        }
    })?
}

pub(crate) fn prepare_blocking(
    def: &LanguageDef,
    grammars: &Grammars,
    queries: &Queries,
    tok: &CancelToken,
) -> Result<Prepared, PrepareError> {
    tok.check().map_err(|_| PrepareError::Cancelled)?;
    let set = queries.prepare(def, grammars)?;
    tok.check().map_err(|_| PrepareError::Cancelled)?;
    let grammar = set.grammar().clone();
    let structure = match def.structure.compile(grammar.language()) {
        Ok(compiled) => Some(Arc::new(compiled)),
        Err(err) => {
            tracing::warn!(target: "ned_core", "{}'s things do not compile: {err}", def.name);
            None
        }
    };
    let rules = match &def.indent.engine {
        Engine::Rules(set) => match set.compile(grammar.language()) {
            Ok(compiled) => Some(Arc::new(compiled)),
            Err(err) => {
                tracing::warn!(target: "ned_core", "{}'s indentation rules do not compile: {err}", def.name);
                None
            }
        },
        _ => None,
    };
    Ok(Prepared {
        grammar,
        queries: set,
        structure,
        rules,
    })
}

/// Start compilers on `ned-spawn` and block only the CPU worker building the grammar.
struct JobsRunner {
    jobs: Jobs,
    rt: tokio::runtime::Handle,
}

/// Capture both streams because MSVC's `cl` writes diagnostics to stdout.
const OUTPUT_LIMIT: usize = 64 * 1024;

impl Runner for JobsRunner {
    #[expect(
        clippy::disallowed_methods,
        reason = "a runner runs on the CPU-pool worker that builds the grammar, never on the core or the UI"
    )]
    fn run(&self, call: &CompilerCall) -> io::Result<CallResult> {
        let spec = JobSpec {
            // `Runner::toolchain` has already applied the user's program settings.
            program: call.program.clone(),
            args: call.args.clone(),
            cwd: call.dir.clone(),
            context: ChildContext::Job,
            // MSVC needs the installation's `INCLUDE`, `LIB` and `PATH`.
            extra_env: call
                .env
                .iter()
                .map(|(k, v)| (k.clone(), Some(v.clone())))
                .collect(),
            io: JobIo::Pipes {
                stdin: false,
                stdout: Capture::Collect { limit: OUTPUT_LIMIT },
                stderr: Capture::MergeIntoStdout,
            },
            input: None,
            label: format!("grammar build: {}", call.program.to_string_lossy()),
            session: Session::Group,
            owner: Owner::Feature("syntax"),
            kill: KillPolicy::compile(),
            cancel: CancelToken::never(),
            query_on_exit: false,
        };
        let finished = self.rt.block_on(self.jobs.run(spec)).map_err(io::Error::other)?;
        Ok(CallResult {
            success: finished.exit.success(),
            output: String::from_utf8_lossy(&finished.stdout).into_owned(),
        })
    }

    fn toolchain(&self, tools: &Toolchain) -> Toolchain {
        Toolchain {
            cc: self.jobs.program(&tools.cc),
            cxx: self.jobs.program(&tools.cxx),
            git: self.jobs.program(&tools.git),
        }
    }
}

fn parent_mode(language: &str) -> &'static str {
    match language {
        "markdown" | "gitcommit" | "yaml" | "toml" => "text",
        "diff" => "plain",
        _ => "code",
    }
}

/// Injection-only languages have no mode.
fn register_modes(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let builtin = Arc::clone(&BUILTIN);
    for def in builtin.iter() {
        let detect = &def.detect;
        if detect.files.is_empty() && detect.interpreters.is_empty() && detect.first_line.is_none() {
            continue;
        }
        let ed = reg.editor();
        if ed.reg.modes.id(&def.name).is_some() {
            continue;
        }
        let parent = match parent_mode(&def.name) {
            "plain" => PLAIN,
            name => ed.reg.modes.id(name).unwrap_or(PLAIN),
        };
        let doc = format!("Editing {} (a built-in language).", def.display_name);
        let mut mode = crate::mode::builtin(&def.name, parent, &doc);
        mode.language = Some(def.id);
        mode.detect = detect.clone();
        mode.lighter = Some(Arc::clone(&def.display_name));
        mode.options = indent_options(ed, def);
        let options = mode.options.clone();
        let id = reg.mode(mode)?;
        note_language_options(reg.editor(), id, &options);
    }
    Ok(())
}

/// Mode options override global ones. Omit defaults so the user's global values still apply.
pub fn indent_options(ed: &Editor, def: &LanguageDef) -> Vec<(ned_base::OptionId, Value)> {
    let (spec, plain) = (&def.indent, ned_lang::indent::IndentSpec::plain());
    [
        (spec.tab_width != plain.tab_width).then(|| (TAB_WIDTH.name, Value::Int(i64::from(spec.tab_width)))),
        (spec.use_tabs != plain.use_tabs).then(|| (INDENT_TABS.name, Value::Bool(spec.use_tabs))),
        (spec.offset != plain.offset).then(|| {
            (
                crate::syntax::state::INDENT_WIDTH.name,
                Value::Int(i64::from(spec.offset)),
            )
        }),
    ]
    .into_iter()
    .flatten()
    .filter_map(|(name, value)| Some((ed.reg.options.id(name)?, value)))
    .collect()
}

const RECENT_FILES: usize = 100;

fn prewarm_set(ed: &Editor) -> Vec<LanguageId> {
    let languages = languages(ed);
    let mut ids: Vec<LanguageId> = Vec::new();
    let mut add = |id: LanguageId| {
        if !ids.contains(&id) && languages.get(id).is_some_and(|def| def.grammar.is_some()) {
            ids.push(id);
        }
    };
    for (_, buffer) in ed.buffers.iter() {
        let detected = match crate::session::restore::placeholder_file(buffer) {
            Some(path) => languages.for_file(path, ""),
            None => mode_language(ed, buffer.major),
        };
        detected.into_iter().for_each(&mut add);
    }
    ids
}

fn recorded_languages(
    languages: &Languages,
    doc: &crate::session::doc::SessionDoc,
    ids: &mut Vec<LanguageId>,
) {
    let recorded = doc
        .buffers
        .iter()
        .filter(|entry| entry.kind == crate::session::recipe::FILE)
        .filter_map(|entry| crate::session::recipe::text_field(&entry.data, "path"));
    for path in recorded {
        if let Some(id) = languages.for_file(Path::new(path), "")
            && !ids.contains(&id)
            && languages.get(id).is_some_and(|def| def.grammar.is_some())
        {
            ids.push(id);
        }
    }
}

/// Detect by name alone so prewarming reads no files.
fn recently_used(languages: &Languages, recent: &RecentFiles, done: &[LanguageId]) -> Vec<LanguageId> {
    let mut ids = Vec::new();
    let detected = recent
        .iter()
        .take(RECENT_FILES)
        .filter_map(|file| languages.for_file(&file.path, ""))
        .filter(|&id| languages.get(id).is_some_and(|def| def.grammar.is_some()));
    for id in detected {
        if !done.contains(&id) && !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

fn prewarm(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let sv = cx.services().clone();
    let ed = cx.editor();
    let first = prewarm_set(ed);
    let all = Arc::clone(languages(ed));
    let svc = service(ed, &sv);
    let cancel = svc.prewarm.clone();
    let first: Vec<_> = first
        .into_iter()
        .filter(|id| !svc.prepared.contains_key(id))
        .collect();
    let warmer = svc.warmer(Arc::clone(&all));
    let recent = sv.store.journal::<RecentFiles>();
    let session = sv
        .store
        .document::<crate::session::doc::SessionDoc>(crate::session::doc::DOC);
    let initial = sv.cpu.run(Prio::Background, cancel.clone(), move |tok| {
        warmer.warm(&first, tok).then_some((warmer, first))
    });
    cx.spawn(
        crate::runtime::TaskScope::Detached,
        "syntax prewarm",
        move |core| {
            Box::pin(async move {
                let Ok(Some((warmer, mut ids))) = initial.await else {
                    return;
                };
                crate::project::trust::stores_ready(&core).await;
                let prepared = core
                    .update(|cx| {
                        service(cx.editor(), &sv)
                            .prepared
                            .keys()
                            .copied()
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                ids.extend(prepared);
                let done = ids.len();
                if let Ok(doc) = session.read().await {
                    recorded_languages(&all, &doc, &mut ids);
                }
                let more = recent.read(|files| recently_used(&all, files, &ids));
                ids.extend(more);
                let _ = sv
                    .cpu
                    .run(Prio::Background, cancel, move |tok| {
                        warmer.warm(&ids[done..], tok);
                        ned_platform::mem::trim_after_drops();
                    })
                    .await;
            })
        },
    );
    Ok(Value::Nil)
}

struct Warmer {
    languages: Arc<Languages>,
    grammars: Grammars,
    queries: Arc<Queries>,
    warm: Warm,
}

impl LanguageService {
    fn warmer(&self, languages: Arc<Languages>) -> Warmer {
        Warmer {
            languages,
            grammars: self.grammars.clone(),
            queries: Arc::clone(&self.queries),
            warm: Arc::clone(&self.warm),
        }
    }
}

impl Warmer {
    /// Defer other query kinds until first use to save memory. Report failures on first use.
    fn warm(&self, ids: &[LanguageId], tok: &CancelToken) -> bool {
        for &id in ids {
            let Some(def) = self.languages.get(id) else {
                continue;
            };
            if def.grammar.is_none() || self.warm.lock().contains_key(&id) {
                continue;
            }
            match prepare_blocking(&def, &self.grammars, &self.queries, tok) {
                Ok(prepared) => {
                    self.warm.lock().insert(id, (def, prepared));
                }
                Err(PrepareError::Cancelled) => return false,
                Err(err) => tracing::debug!(target: "ned_core", "prewarm of {}: {err}", def.name),
            }
        }
        !tok.is_cancelled()
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    register_modes(reg)?;
    reg.on(Subscription {
        id: Default::default(),
        kind: EventKind::StartupIdle,
        priority: 0,
        scope: Scope::Global,
        once: true,
        is_async: false,
        callback: Callback::Rust(Rc::new(prewarm)),
        owner: reg.unit(),
    });
    Ok(())
}
