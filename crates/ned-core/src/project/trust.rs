// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Pin trust to the canonical root, file and content hash. `project.trusted_dirs` bypasses pins.
//! Git programs named only by repository config are pinned at the repository top level
//! and appear in the review without triggering a prompt.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::{FutureExt, LocalBoxFuture, Shared};
use ned_base::{BufferId, CancelToken, KeymapId, Kinded, LanguageId, Prio, ViewId};
use ned_store::document::DocSchema;
pub use ned_store::schema::trust::Decision;
use ned_store::schema::trust::{Trust, TrustEntry};
use ned_store::{LoadedStores, StoreError, StoreService};
use ned_text::{DecorKind, DecorScope, Decoration, Gravity, HistoryPolicy, Text};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::buffer::{BufferFlags, BufferKind, BufferSpec};
use crate::command::StaticPlace;
use crate::command::args::Args;
use crate::command::def::{CmdError, CmdFlags, CmdResult, CommandDef, Handler};
use crate::command::invocation::Invocation;
use crate::compare::look::inline_text;
use crate::compare::model::{self, Model};
use crate::cx::{AsyncCx, Cx};
use crate::edit::open_tx::{Caps, EditError, Origin};
use crate::editor::Editor;
use crate::exec::expand_home;
use crate::files::visit::abbreviate;
use crate::mode::activate::set_major;
use crate::mode::{Detect, ModeDef, ModeKind};
use crate::option::{OptType, OptValue, TAB_WIDTH, store};
use crate::project::config::{self, CONFIG_FILE, LUA_FILE, ProjectFiles, UnsafePart};
use crate::project::root::{normalize, wait_for};
use crate::project::sha256;
use crate::registry::{RegisterError, Registrar};
use crate::runtime::{CoreSender, TaskScope};
use crate::syntax::languages::{self, languages};
use crate::syntax::snippet::SnippetFaces;
use crate::value::Value;
use crate::view::display_rule::{DisplayAction, DisplayParams, display_buffer};

pub const TRUST_DOC: &str = "trust";

/// The store document of the content trusted last, for the review's diff.
const REVIEWED_DOC: &str = "trust-reviewed";

pub const REVIEW_MODE: &str = "project-trust";

const TRUST_KIND: &str = "trust";

pub const GIT_CONFIG: &str = ".git/config";

#[derive(Clone, Debug, Default)]
pub struct GitOptions {
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, Option<OsString>)>,
}

pub trait RepositoryPrograms {
    /// `None` covers both a missing repository and one with nothing to review.
    fn pending(&self, core: AsyncCx, dir: PathBuf) -> LocalBoxFuture<'static, Option<(PathBuf, Pending)>>;

    /// Exclude untrusted programs. Fail if staging requires one.
    fn options(
        &self,
        core: AsyncCx,
        dir: PathBuf,
        stage: bool,
        cancel: CancelToken,
    ) -> LocalBoxFuture<'static, Result<GitOptions, CmdError>>;

    /// A trust decision or `project.trusted_dirs` changed.
    fn decided(&self, cx: &mut Cx<'_>);
}

#[derive(Clone)]
pub struct Repositories(pub Rc<dyn RepositoryPrograms>);

pub fn repository_part(listing: String, keys: Vec<String>) -> Pending {
    Pending {
        file: GIT_CONFIG,
        sha256: sha256::hex(listing.as_bytes()),
        content: Arc::from(listing),
        items: keys,
    }
}

pub fn repositories(ed: &Editor) -> Option<Rc<dyn RepositoryPrograms>> {
    ed.ext.get::<Repositories>().map(|r| Rc::clone(&r.0))
}

fn tell_repositories(cx: &mut Cx<'_>) {
    if let Some(repositories) = repositories(cx.editor()) {
        repositories.decided(cx);
    }
}

crate::declare_options! {
    /// Directories whose projects are trusted without asking (`~` is your home directory): a project whose
    /// root, its links resolved, lies in one of them applies its `.ned/project.toml` (its tasks, `[env]`,
    /// `[lsp.<m>]`, `[formatter.<m>]`, `[checker.<m>]`, options without `safe`) and runs `.ned/project.lua`
    /// whatever they say, after every change, with no pin to confirm. Programs that only a repository's own
    /// `.git/config` names run there too. What that gives up: a `git pull` or an agent that edits those files
    /// makes ned run what they say. Projects elsewhere keep the trust pinned to their content.
    pub TRUSTED_DIRS: Vec<Arc<str>> = "project.trusted_dirs", default Vec::new(), scopes GLOBAL,
        type OptType::List(Box::new(OptType::Path)), example vec![Arc::from("~/repos")],
        apply apply_trusted_dirs;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TrustState {
    Trusted,
    Denied,
    /// No decision about this content. Some settings can still apply under [`toml_changed`].
    Untrusted,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
    pub file: &'static str,
    pub sha256: String,
    pub content: Arc<str>,
    pub items: Vec<String>,
}

pub(super) fn item_names(parts: &[Pending]) -> Vec<&str> {
    parts
        .iter()
        .flat_map(|p| p.items.iter().map(String::as_str))
        .collect()
}

/// Hash only `pinned` but show the entire file in the review.
pub fn toml_part(pinned: &UnsafePart, text: Arc<str>) -> Pending {
    let mut items = pinned.items();
    if items.is_empty() {
        items.push("project.toml".to_owned());
    }
    Pending {
        file: CONFIG_FILE,
        sha256: pinned.digest(),
        content: text,
        items,
    }
}

pub fn pending(ed: &Editor, files: &ProjectFiles) -> Vec<Pending> {
    let toml = files
        .parsed()
        .zip(files.snapshot.toml.as_ref())
        .map(|(config, text)| toml_part(&config::classify(ed, config).unsafe_part, Arc::clone(text)));
    let lua = files.snapshot.lua.as_ref().map(|source| Pending {
        file: LUA_FILE,
        sha256: sha256::hex(source.as_bytes()),
        content: Arc::clone(source),
        items: vec!["project.lua".to_owned()],
    });
    toml.into_iter().chain(lua).collect()
}

pub fn decision(store: &StoreService, root: &Path, file: &str, sha: &str) -> TrustState {
    match store
        .document::<Trust>(TRUST_DOC)
        .get()
        .decision(root, Path::new(file), sha)
    {
        Some(Decision::Trusted) => TrustState::Trusted,
        Some(Decision::Denied) => TrustState::Denied,
        None => TrustState::Untrusted,
    }
}

fn apply_trusted_dirs(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let dirs = trusted_dirs(ed);
    *ed.ext.get_or_default::<SharedDirs>().0.write() = dirs;
    config::reapply_all(cx);
    tell_repositories(cx);
    Ok(Value::Nil)
}

fn trusted_dirs(ed: &Editor) -> Vec<PathBuf> {
    let dirs = ed
        .reg
        .options
        .id(TRUSTED_DIRS.name)
        .and_then(|id| Vec::<Arc<str>>::from_value(&store::value(ed, id, None, None)))
        .unwrap_or_default();
    dirs.iter()
        .map(|dir| normalize(Path::new(&expand_home(dir))))
        .filter(|dir| ned_platform::fs::ssh::is_absolute(dir))
        .collect()
}

/// Pass the canonical root so a link under a trusted directory cannot confer trust on its target.
pub fn in_trusted_dir(ed: &Editor, root: &Path) -> bool {
    trusted_dirs(ed).iter().any(|dir| root.starts_with(dir))
}

#[derive(Default)]
struct SharedDirs(Arc<RwLock<Vec<PathBuf>>>);

/// Services can check current decisions without waiting for the core thread.
#[derive(Clone)]
pub struct Decisions {
    store: StoreService,
    dirs: Arc<RwLock<Vec<PathBuf>>>,
    core: CoreSender,
    loaded: Arc<tokio::sync::OnceCell<()>>,
}

impl Decisions {
    pub fn of(cx: &mut Cx<'_>) -> Self {
        let ed = cx.editor();
        let now = trusted_dirs(ed);
        let dirs = Arc::clone(&ed.ext.get_or_default::<SharedDirs>().0);
        *dirs.write() = now;
        Self {
            store: cx.services().store.clone(),
            dirs,
            core: cx.services().core.clone(),
            loaded: Arc::default(),
        }
    }

    pub async fn state(&self, root: &Path, part: &Pending) -> TrustState {
        self.loaded
            .get_or_init(async || {
                let report = load(&self.store).await;
                self.core
                    .apply("project.trust", move |cx| tell_loaded(cx.editor(), &report));
            })
            .await;
        if self.dirs.read().iter().any(|dir| root.starts_with(dir)) {
            return TrustState::Trusted;
        }
        decision(&self.store, root, part.file, &part.sha256)
    }
}

/// Trust in `.ned/` files does not extend to build scripts. Only `project.trusted_dirs` covers them,
/// and only after `project.loaded`.
pub fn is_trusted_code(ed: &Editor, dir: &Path) -> bool {
    config::files_of(ed, dir).is_some_and(|files| in_trusted_dir(ed, &files.snapshot.canonical))
}

pub fn state(cx: &mut Cx<'_>, root: &Path, p: &Pending) -> TrustState {
    if in_trusted_dir(cx.editor(), root) {
        return TrustState::Trusted;
    }
    decision(&cx.services().store, root, p.file, &p.sha256)
}

pub fn toml_state(cx: &mut Cx<'_>, root: &Path, pinned: &UnsafePart) -> TrustState {
    if in_trusted_dir(cx.editor(), root) {
        return TrustState::Trusted;
    }
    decision(&cx.services().store, root, CONFIG_FILE, &pinned.digest())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Changed {
    /// Only tasks wait. Other settings remain trusted.
    Tasks,
    /// Only the project name and safe keys still apply.
    Programs,
}

/// Only undecided changes to a previously trusted file qualify. A denial ends that trust.
pub fn toml_changed(cx: &mut Cx<'_>, root: &Path, pinned: &UnsafePart) -> Option<Changed> {
    if toml_state(cx, root, pinned) != TrustState::Untrusted {
        return None;
    }
    let trust = cx.services().store.document::<Trust>(TRUST_DOC).get();
    let entry = trusted_entry(&trust, root, CONFIG_FILE)?;
    let reviewed = cx.services().store.document::<Reviewed>(REVIEWED_DOC).get();
    let tasks_alone = reviewed
        .text(entry)
        .and_then(|text| trusted_toml(cx.editor(), text, entry))
        .is_some_and(|earlier| earlier.same_but_tasks(pinned));
    Some(if tasks_alone {
        Changed::Tasks
    } else {
        Changed::Programs
    })
}

fn trusted_toml(ed: &Editor, text: &str, entry: &TrustEntry) -> Option<UnsafePart> {
    let config = config::parse(text).ok()?;
    let part = config::classify(ed, &config).unsafe_part;
    (part.digest() == entry.sha256).then_some(part)
}

fn trusted_entry<'a>(trust: &'a Trust, root: &Path, file: &str) -> Option<&'a TrustEntry> {
    trust
        .entries
        .iter()
        .find(|e| e.root == root && e.file == Path::new(file))
        .filter(|e| e.decision == Decision::Trusted)
}

pub fn lua_trusted(cx: &mut Cx<'_>, root: &Path, source: &str) -> bool {
    let p = Pending {
        file: LUA_FILE,
        sha256: sha256::hex(source.as_bytes()),
        content: Arc::from(""),
        items: Vec::new(),
    };
    state(cx, root, &p) == TrustState::Trusted
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reviewed {
    #[serde(default)]
    pub entries: BTreeMap<String, String>,
    #[serde(default)]
    decided: BTreeMap<String, u64>,
}

impl Reviewed {
    /// The documents save separately. Check the time here and the content pin at the caller,
    /// since two decisions can fall in the same second.
    fn text(&self, entry: &TrustEntry) -> Option<&str> {
        let key = reviewed_key(&entry.root, entry.file.to_str()?);
        if self.decided.get(&key) != Some(&entry.decided) {
            return None;
        }
        self.entries.get(&key).map(String::as_str)
    }
}

impl DocSchema for Reviewed {
    const FORMAT: &'static str = "ned.trust-reviewed";
    const VERSION: u32 = 1;
    const SAVE_DELAY: Duration = Duration::ZERO;

    fn merge(mut mine: Self, theirs: Self) -> Self {
        for (key, content) in theirs.entries {
            let Some(&at) = theirs.decided.get(&key) else {
                continue;
            };
            // As in Trust::merge, the writer keeps its own entry on a tie.
            if !mine.entries.contains_key(&key) || mine.decided.get(&key).is_none_or(|&ours| ours < at) {
                mine.decided.insert(key.clone(), at);
                mine.entries.insert(key, content);
            }
        }
        mine
    }

    fn migrate(v: serde_json::Value, from: u32) -> Result<Self, StoreError> {
        serde_json::from_value(v)
            .map_err(|err| StoreError::corrupt(Path::new(REVIEWED_DOC), format!("{from}: {err}")))
    }
}

fn reviewed_key(root: &Path, file: &str) -> String {
    format!("{}\n{file}", root.display())
}

/// Use the canonical root and a decision time in Unix seconds.
pub fn decide(store: &StoreService, root: &Path, parts: &[Pending], decision: Decision, now: u64) {
    // A revocation can advance the time for this root. All its parts share that time.
    let mut decided = now;
    store.document::<Trust>(TRUST_DOC).update(|trust| {
        for p in parts {
            decided = trust.decide(TrustEntry {
                root: root.to_path_buf(),
                file: PathBuf::from(p.file),
                sha256: p.sha256.clone(),
                decision,
                decided: now,
            });
        }
    });
    if decision == Decision::Trusted {
        store.document::<Reviewed>(REVIEWED_DOC).update(|reviewed| {
            for p in parts {
                let key = reviewed_key(root, p.file);
                reviewed.decided.insert(key.clone(), decided);
                reviewed.entries.insert(key, p.content.to_string());
            }
        });
    }
}

pub fn revoke(store: &StoreService, root: &Path) -> usize {
    let mut removed = 0;
    store.document::<Trust>(TRUST_DOC).update(|trust| {
        removed = trust.revoke(root, ned_store::unix_seconds(std::time::SystemTime::now()));
    });
    removed
}

/// Order decisions by when they were given, regardless of when reads finish.
#[derive(Default)]
struct Order {
    given: u64,
    made: HashMap<PathBuf, Made>,
}

#[derive(Default)]
struct Made {
    any: u64,
    trusting: u64,
}

/// The number of a trust decision given now. A command takes it before it reads anything.
fn give(ed: &mut Editor) -> u64 {
    let order = ed.ext.get_or_default::<Order>();
    order.given += 1;
    order.given
}

/// Check all the roots before recording any of them. Two projects can share a repository.
/// A later decision blocks a grant. Only a later grant blocks a revocation.
fn in_order(ed: &mut Editor, root: &Path, top: Option<&Path>, given: u64, trusting: bool) -> CmdResult {
    let order = ed.ext.get_or_default::<Order>();
    let roots = std::iter::once(root).chain(top);
    let mut previous = roots.clone().filter_map(|root| order.made.get(root));
    if previous.any(|made| (if trusting { made.any } else { made.trusting }) > given) {
        return Err(CmdError::Cancelled);
    }
    for root in roots {
        let made = order.made.entry(root.to_path_buf()).or_default();
        made.any = made.any.max(given);
        if trusting {
            made.trusting = given;
        }
    }
    Ok(())
}

/// A no blocks an earlier `project.trust` that is still reading.
pub(super) fn decline(ed: &mut Editor, files: &ProjectFiles) {
    let given = give(ed);
    // We just took the latest decision number, so `in_order` cannot reject it.
    let _ = in_order(ed, &files.snapshot.canonical, None, given, false);
}

struct StoresLoad(Shared<LocalBoxFuture<'static, ()>>);

/// Before `startup.idle`, wait for the stores so an unloaded document cannot look empty.
/// The load continues even if every caller stops waiting.
pub async fn stores_ready(core: &AsyncCx) {
    let load = core.update(|cx| {
        if let Some(load) = cx.editor().ext.get::<StoresLoad>() {
            return load.0.clone();
        }
        let core = core.clone();
        let load = async move {
            let report = load(&core.services().store).await;
            let _ = core.update(|cx| tell_loaded(cx.editor(), &report));
        }
        .boxed_local()
        .shared();
        cx.editor().ext.insert(StoresLoad(load.clone()));
        let alone = load.clone();
        cx.spawn(TaskScope::Detached, "project.stores", |_| alone.boxed_local());
        load
    });
    if let Ok(load) = load {
        load.await;
    }
}

/// Register both documents before the store takes its list of files to load.
async fn load(store: &StoreService) -> LoadedStores {
    store.document::<Trust>(TRUST_DOC);
    store.document::<Reviewed>(REVIEWED_DOC);
    store.load_all().await
}

fn tell_loaded(ed: &mut Editor, report: &LoadedStores) {
    // A service may have loaded the documents before the first project visit.
    if ed.ext.get::<StoresLoad>().is_none() {
        ed.ext
            .insert(StoresLoad(std::future::ready(()).boxed_local().shared()));
    }
    for file in &report.read_only {
        ed.message(format!(
            "[ned][warning] {file} is from a newer ned; changes will not be saved"
        ));
    }
    for aside in &report.renamed_corrupt {
        ed.message(format!(
            "[ned][warning] a corrupt state file was kept aside as {}",
            ned_platform::path::shown(aside)
        ));
    }
}

struct Review {
    files: ProjectFiles,
    parts: Vec<Rooted>,
    caller: Option<(ViewId, BufferId)>,
}

#[derive(Clone)]
pub(super) struct Rooted {
    root: PathBuf,
    part: Pending,
}

struct Since {
    text: Text,
    model: Model,
}

struct Shown {
    part: Pending,
    state: TrustState,
    language: Option<LanguageId>,
    since: Option<Since>,
}

fn changes(since: &Since) -> String {
    match since.model.hunks().len() {
        0 => "unchanged since trusted".to_owned(),
        1 => "1 change since trusted".to_owned(),
        n => format!("{n} changes since trusted"),
    }
}

/// Keep the reviewed text verbatim. Diff marks belong only in the display.
fn review_text(files: &ProjectFiles, shown: &[Shown]) -> (String, Vec<usize>) {
    let mut text = format!(
        "Project {}: settings that apply only when trusted\nRoot: {}\n",
        files.name,
        abbreviate(&files.snapshot.canonical)
    );
    let programs = shown.iter().any(|s| {
        s.part.items.iter().any(|i| {
            ["lsp.", "formatter.", "checker."]
                .iter()
                .any(|t| i.starts_with(t))
                || i == "env"
        })
    });
    if programs {
        text.push_str(
            "Trusted, [lsp], [formatter] and [checker] replace the programs ned runs for their modes, and\n\
             [env] reaches every process ned starts in the project.\n",
        );
    }
    if shown.iter().any(|s| s.part.file == GIT_CONFIG) {
        text.push_str(
            "Trusted, git runs the programs this repository's own configuration names, as git does\n\
             elsewhere. Your own git configuration names none of them.\n",
        );
    }
    let mut starts = Vec::with_capacity(shown.len());
    for s in shown {
        let part = &s.part;
        let was = match s.state {
            TrustState::Trusted => "trusted",
            TrustState::Denied => "denied",
            TrustState::Untrusted => "undecided",
        };
        let count = s
            .since
            .as_ref()
            .map(|since| format!(" {}", changes(since)))
            .unwrap_or_default();
        text.push_str(&format!(
            "\n── {} ({was}): {} ──{count}\n",
            part.file,
            part.items.join(", "),
        ));
        starts.push(text.len());
        text.push_str(&part.content);
        if !part.content.ends_with('\n') {
            text.push('\n');
        }
    }
    (text, starts)
}

async fn since_trusted(
    core: &AsyncCx,
    cancel: &CancelToken,
    parts: &[Rooted],
) -> Result<Vec<Option<Since>>, CmdError> {
    let trust = core.services().store.document::<Trust>(TRUST_DOC).get();
    let reviewed = core.services().store.document::<Reviewed>(REVIEWED_DOC).get();
    let pairs: Vec<Option<(String, Arc<str>)>> = core.read(|r| {
        parts
            .iter()
            .map(|Rooted { root, part }| {
                let entry = trusted_entry(&trust, root, part.file)?;
                let old = reviewed.text(entry)?;
                if part.file == CONFIG_FILE {
                    trusted_toml(r.editor(), old, entry)?;
                } else if sha256::hex(old.as_bytes()) != entry.sha256 {
                    return None;
                }
                Some((old.to_owned(), Arc::clone(&part.content)))
            })
            .collect()
    })?;
    let job = move |cancel: &CancelToken| {
        pairs
            .into_iter()
            .map(|pair| {
                let (old, new) = pair?;
                let (a, b) = (Text::from(old.as_str()), Text::from(&*new));
                let hunks = model::hunks(&a, &b, cancel).ok()?;
                let model = Model::new(hunks, a.line_count(), b.line_count())
                    .refine_blanks(&a, &b, cancel)
                    .ok()?;
                Some(Since { text: a, model })
            })
            .collect::<Vec<_>>()
    };
    Ok(core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), job)
        .await?)
}

fn look(ed: &mut Editor, b: BufferId, view: ViewId, shown: &[Shown], starts: &[usize]) -> Vec<Decoration> {
    let tab = store::opt(ed, TAB_WIDTH, b, view).max(1) as usize;
    let mut out = Vec::new();
    for (s, &at) in shown.iter().zip(starts) {
        let content = &s.part.content;
        let syntax = s.language.and_then(|id| SnippetFaces::of_language(ed, id));
        let mut part: Vec<Decoration> = syntax
            .iter()
            .flat_map(|syntax| syntax.highlight(content, 0..content.len()))
            .map(|(range, face)| Decoration {
                range,
                kind: DecorKind::Highlight { face },
                priority: 10,
                scope: DecorScope::Buffer,
                gravity: (Gravity::Left, Gravity::Left),
                evaporate: false,
                data: None,
            })
            .collect();
        if let Some(since) = &s.since {
            part.extend(inline_text(
                ed,
                &since.model,
                (&Text::from(&**content), &since.text),
                syntax,
                tab,
            ));
        }
        out.extend(part.into_iter().map(|d| Decoration {
            range: d.range.start + at..d.range.end + at,
            ..d
        }));
    }
    out
}

/// Opens the trust review in its own mode so its answer keys resolve in that window.
fn open_review(cx: &mut Cx<'_>, review: Review) -> Result<(BufferId, ViewId), CmdError> {
    let name = format!("project trust: {}", review.files.name);
    let root = review.files.root.clone();
    let ed = cx.editor();
    let b = match ed
        .buffers
        .find_matching(&name, |b| &*b.props.kind == TRUST_KIND && b.dir == root)
    {
        Some(b) => b,
        None => ed.create_buffer(BufferSpec {
            history: HistoryPolicy::None,
            flags: BufferFlags::READ_ONLY | BufferFlags::NO_LINE_NUMBERS,
            ..BufferSpec::new(&name, BufferKind::Special)
                .tool(TRUST_KIND)
                .in_dir(root)
        }),
    };
    if let Some(buffer) = cx.editor().buffers.get_mut(b) {
        buffer.ext.insert(review);
    }
    if let Some(mode) = crate::mode::named(cx.editor(), REVIEW_MODE) {
        set_major(cx, b, mode).map_err(|err| CmdError::user(err.to_string()))?;
    }
    let params = DisplayParams {
        select: true,
        ..DisplayParams::PLAIN
    };
    let view = display_buffer(cx, b, DisplayAction::Other, params)
        .ok_or_else(|| CmdError::user("No window to show the review in"))?;
    Ok((b, view))
}

pub(crate) fn fill(cx: &mut Cx<'_>, b: BufferId, text: &str) -> CmdResult {
    let refused = |err: EditError| CmdError::failed(err.kind(), &err);
    cx.editor().flush(b);
    let len = cx.editor().buffers.get(b).map_or(0, |buffer| buffer.text().len());
    let mut tx = cx
        .edit_with(b, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .map_err(refused)?;
    tx.replace(0..len, text).map_err(refused)?;
    Ok(())
}

pub(super) async fn programs(
    core: &AsyncCx,
    repositories: &dyn RepositoryPrograms,
    canonical: &Path,
) -> Option<Rooted> {
    let (root, part) = repositories
        .pending(core.clone(), canonical.to_path_buf())
        .await?;
    stores_ready(core).await;
    Some(Rooted { root, part })
}

fn rooted(files: &ProjectFiles, parts: impl IntoIterator<Item = Pending>) -> Vec<Rooted> {
    parts
        .into_iter()
        .map(|part| Rooted {
            root: files.snapshot.canonical.clone(),
            part,
        })
        .collect()
}

fn all_pending(
    ed: &Editor,
    files: &ProjectFiles,
    repository: Option<Rooted>,
) -> Result<Vec<Rooted>, CmdError> {
    let mut parts = rooted(files, pending(ed, files));
    parts.extend(repository);
    if parts.is_empty() {
        return Err(CmdError::user(format!(
            "{} has no settings that need trust",
            files.name
        )));
    }
    Ok(parts)
}

fn review_trust(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let root = config::project_here(&core, &inv).await?;
        let files = config::read(&core, &root.dir).await?;
        let work = review(&core, &inv.cancel, files);
        wait_for(&core, None, work).await?
    })
}

pub(crate) async fn review(core: &AsyncCx, cancel: &CancelToken, mut files: ProjectFiles) -> CmdResult {
    let (buffer, view, shown) = loop {
        let repository = match core.read(|r| repositories(r.editor()))? {
            Some(repos) => programs(core, &*repos, &files.snapshot.canonical).await,
            None => None,
        };
        let parts = core.read(|r| all_pending(r.editor(), &files, repository))??;
        let since = since_trusted(core, cancel, &parts).await?;
        let found: Vec<Option<LanguageId>> = core.read(|r| {
            let known = languages(r.editor());
            parts
                .iter()
                .map(|p| known.for_file_head(Path::new(p.part.file), &p.part.content))
                .collect()
        })?;
        for id in found.iter().flatten() {
            // The review can fall back to plain text if the grammar fails to load.
            let _ = languages::prepare(core, *id).await;
        }
        let opened = core.update(|cx| {
            cancel.check()?;
            if !config::is_current(cx.editor(), &files) {
                return Ok(None);
            }
            let ed = cx.editor();
            let caller = crate::list::target::selected_window(ed)
                .and_then(|view| Some((view, ed.views.get(view)?.buffer)));
            let review = Review {
                files: files.clone(),
                parts: parts.clone(),
                caller,
            };
            let (buffer, view) = open_review(cx, review)?;
            let shown: Vec<Shown> = parts
                .into_iter()
                .zip(since)
                .zip(found)
                .map(|((Rooted { root, part }, since), language)| Shown {
                    state: state(cx, &root, &part),
                    part,
                    language,
                    since,
                })
                .collect();
            Ok::<_, CmdError>(Some((buffer, view, shown)))
        })??;
        match opened {
            Some(opened) => break opened,
            None => files = config::read(core, &files.root).await?,
        }
    };
    let (text, starts) = review_text(&files, &shown);
    core.update(|cx| {
        fill(cx, buffer, &text)?;
        let ed = cx.editor();
        ed.flush(buffer);
        let decorations = look(ed, buffer, view, &shown, &starts);
        let ns = crate::decor::namespace(ed, REVIEW_MODE);
        if let Some(b) = ed.buffers.get_mut(buffer) {
            b.derived().decor.replace(ns, None, decorations);
        }
        Ok(())
    })?
}

/// The decision covers the text reviewed even if the files have since changed.
fn conclude(cx: &mut Cx<'_>, inv: &Invocation, decision: Decision) -> CmdResult {
    inv.cancel.check()?;
    let Review { files, parts, caller } = cx
        .editor()
        .buffers
        .get_mut(inv.buffer)
        .and_then(|b| b.ext.remove::<Review>())
        .ok_or_else(|| CmdError::user("Not a trust review (\\[project.review_trust])"))?;
    let given = give(cx.editor());
    record(cx, &files, &parts, decision, given)?;
    let verb = match decision {
        Decision::Trusted => "Trusted",
        Decision::Denied => "Denied",
    };
    let items = rooted_names(&parts);
    let ed = cx.editor();
    if ed.views.get(inv.view).is_some_and(|v| v.buffer == inv.buffer) {
        let focused = ed.focused_frame() == Some(inv.frame) && ed.focused_view(inv.frame) == Some(inv.view);
        let _ = crate::view::ops::quit(ed, inv.view);
        if focused
            && let Some((view, buffer)) = caller
            && ed.views.get(view).is_some_and(|v| v.buffer == buffer)
            && ed.frame_showing(view) == Some(inv.frame)
            && crate::view::ops::is_shown(ed, view)
        {
            let _ = crate::view::ops::select(ed, view);
        }
    }
    ed.kill_buffer(inv.buffer);
    ed.message(format!(
        "{verb} the settings of {} ({})",
        files.name,
        items.join(", ")
    ));
    Ok(())
}

fn record(
    cx: &mut Cx<'_>,
    files: &ProjectFiles,
    parts: &[Rooted],
    decision: Decision,
    given: u64,
) -> CmdResult {
    let canonical = files.snapshot.canonical.as_path();
    let top = parts
        .iter()
        .map(|p| p.root.as_path())
        .find(|root| *root != canonical);
    in_order(cx.editor(), canonical, top, given, decision == Decision::Trusted)?;
    let now = ned_store::unix_seconds(std::time::SystemTime::now());
    for Rooted { root, part } in parts {
        decide(
            &cx.services().store,
            root,
            std::slice::from_ref(part),
            decision,
            now,
        );
    }
    config::reapply(cx, canonical);
    tell_repositories(cx);
    Ok(())
}

fn rooted_names(parts: &[Rooted]) -> Vec<&str> {
    parts
        .iter()
        .flat_map(|p| p.part.items.iter().map(String::as_str))
        .collect()
}

fn trust_parts(cx: &mut Cx<'_>, files: &ProjectFiles, parts: &[Rooted], given: u64) -> CmdResult {
    record(cx, files, parts, Decision::Trusted, given)?;
    let items = rooted_names(parts);
    let name = config::name(cx.editor(), files);
    cx.editor()
        .message(format!("Trusted the settings of {name} ({})", items.join(", ")));
    Ok(())
}

pub(super) fn accept(cx: &mut Cx<'_>, files: &ProjectFiles, parts: &[Pending]) {
    let given = give(cx.editor());
    // No later decision can intervene between `give` and `trust_parts` in this update.
    let _ = trust_parts(cx, files, &rooted(files, parts.iter().cloned()), given);
}

fn trust(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let reviewing = core.read(|r| {
            r.editor()
                .buffers
                .get(inv.buffer)
                .is_some_and(|b| b.ext.get::<Review>().is_some())
        })?;
        if reviewing {
            return core.update(|cx| conclude(cx, &inv, Decision::Trusted))?;
        }
        decide_here(&core, &inv, |cx, files, repository, given| {
            let parts = all_pending(cx.editor(), files, repository)?;
            trust_parts(cx, files, &parts, given)
        })
        .await
    })
}

fn deny(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    conclude(cx, inv, Decision::Denied)
}

/// A command takes its number before any lookup. Its read includes the repository, so the decision
/// and the last check for cancellation happen in the update that publishes the files.
async fn decide_here(
    core: &AsyncCx,
    inv: &Invocation,
    then: impl FnOnce(&mut Cx<'_>, &ProjectFiles, Option<Rooted>, u64) -> CmdResult + 'static,
) -> CmdResult {
    let given = core.update(|cx| give(cx.editor()))?;
    let root = config::project_here(core, inv).await?;
    let repos = core.read(|r| repositories(r.editor()))?;
    config::request(core, &root.dir, repos, move |cx, files, repository| {
        then(cx, files, repository.cloned(), given)
    })
    .await?
}

fn revoke_trust(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        decide_here(&core, &inv, |cx, files, repository, given| {
            let canonical = files.snapshot.canonical.as_path();
            let top = repository
                .as_ref()
                .map(|p| p.root.as_path())
                .filter(|top| *top != canonical);
            in_order(cx.editor(), canonical, top, given, false)?;
            let mut removed = revoke(&cx.services().store, canonical);
            if let Some(top) = top {
                removed += revoke(&cx.services().store, top);
                config::reapply(cx, top);
            }
            config::reapply(cx, canonical);
            tell_repositories(cx);
            cx.editor().message(format!(
                "Forgot {removed} trust decision{} about {}",
                if removed == 1 { "" } else { "s" },
                files.name
            ));
            Ok(())
        })
        .await
    })
}

fn review_mode(ed: &Editor) -> ModeDef {
    ModeDef {
        id: ned_base::ModeId(0),
        name: Arc::from(REVIEW_MODE),
        kind: ModeKind::Major,
        parent: crate::mode::named(ed, "page"),
        extra_parents: SmallVec::new(),
        lighter: Some(Arc::from("Trust")),
        keymap: KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner: ned_base::UnitId::default(),
        doc: Arc::from(
            "The review of a project's settings that apply only when trusted: `\\<project-trust>\\[project.trust]` trusts what it \
             shows, `\\[project.deny]` denies it, `\\[window.quit]` leaves it undecided.",
        ),
    }
}

const COMMANDS: [(&str, StaticPlace, &str); 4] = [
    (
        "project.review_trust",
        StaticPlace::Anywhere,
        "Review the project settings that apply only when trusted: .ned/project.toml and .ned/project.lua, \
         verbatim, and the programs only its .git/config names, the changes since they were trusted last \
         woven in.",
    ),
    (
        "project.trust",
        StaticPlace::Modes(&["project-trust"]),
        "In a trust review (`project.review_trust`): trust the project settings the review shows. Elsewhere \
         it trusts the current project's .ned/project.toml, .ned/project.lua and .git/config programs as they are now, as `\\<question:trust-project>\\[question.yes]` to \
         its question does.",
    ),
    (
        "project.deny",
        StaticPlace::Modes(&["project-trust"]),
        "In a trust review (`project.review_trust`): deny the project settings the review shows: they never \
         apply.",
    ),
    (
        "project.revoke_trust",
        StaticPlace::Anywhere,
        "Forget every trust decision about the current project: its .ned/ files stop applying, and git runs \
         without the programs only its .git/config names.",
    ),
];

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let mode = review_mode(reg.editor());
    reg.mode(mode)?;
    let handlers = [
        (Handler::Async(review_trust), CmdFlags::BUFFER_DIRECTORY),
        (Handler::Async(trust), CmdFlags::empty()),
        (Handler::Sync(deny), CmdFlags::empty()),
        (Handler::Async(revoke_trust), CmdFlags::BUFFER_DIRECTORY),
    ];
    for ((name, place, doc), (handler, flags)) in COMMANDS.into_iter().zip(handlers) {
        reg.command(CommandDef::at(place, name, doc, handler).with_flags(flags))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(file: &'static str, sha: &str) -> Pending {
        Pending {
            file,
            sha256: sha.to_owned(),
            content: Arc::from("x"),
            items: vec!["env".to_owned()],
        }
    }

    #[test]
    fn equally_named_projects_keep_separate_reviews() {
        let t = crate::server::tests::TestCore::new();
        t.update(|cx| {
            let mut open = |path: &str| {
                open_review(
                    cx,
                    Review {
                        files: ProjectFiles {
                            root: path.into(),
                            name: Arc::from("same"),
                            ..ProjectFiles::default()
                        },
                        parts: Vec::new(),
                        caller: None,
                    },
                )
                .unwrap()
                .0
            };
            let a = open("/a");
            let b = open("/b");
            assert_ne!(a, b);
            assert_eq!(a, open("/a"));
        });
    }

    #[test]
    fn decisions_pin_the_content_and_revocation_forgets_them() {
        let store = StoreService::in_memory();
        let root = Path::new("/p");
        let toml = part(CONFIG_FILE, "aa");
        assert_eq!(decision(&store, root, CONFIG_FILE, "aa"), TrustState::Untrusted);
        decide(&store, root, std::slice::from_ref(&toml), Decision::Trusted, 1);
        assert_eq!(decision(&store, root, CONFIG_FILE, "aa"), TrustState::Trusted);
        assert_eq!(
            decision(&store, root, CONFIG_FILE, "bb"),
            TrustState::Untrusted,
            "another content is undecided"
        );
        assert_eq!(
            decision(&store, Path::new("/q"), CONFIG_FILE, "aa"),
            TrustState::Untrusted
        );
        decide(&store, root, &[toml], Decision::Denied, 2);
        assert_eq!(decision(&store, root, CONFIG_FILE, "aa"), TrustState::Denied);
        assert_eq!(revoke(&store, root), 1);
        assert_eq!(decision(&store, root, CONFIG_FILE, "aa"), TrustState::Untrusted);
    }

    #[test]
    fn lua_is_pinned_by_its_bytes() {
        let store = StoreService::in_memory();
        let root = Path::new("/p");
        let source = "ned.message('hi')\n";
        let lua = Pending {
            file: LUA_FILE,
            sha256: sha256::hex(source.as_bytes()),
            content: Arc::from(source),
            items: vec!["project.lua".to_owned()],
        };
        let trusted = |source: &str| {
            decision(&store, root, LUA_FILE, &sha256::hex(source.as_bytes())) == TrustState::Trusted
        };
        assert!(!trusted(source));
        decide(&store, root, &[lua], Decision::Trusted, 1);
        assert!(trusted(source));
        assert!(!trusted("ned.message('changed')\n"));
        let reviewed = store.document::<Reviewed>(REVIEWED_DOC).get();
        assert_eq!(
            reviewed
                .entries
                .get(&reviewed_key(root, LUA_FILE))
                .map(String::as_str),
            Some(source),
            "the trusted source is kept for the next diff"
        );
    }

    #[test]
    fn review_text_needs_its_decision_time() {
        let store = StoreService::in_memory();
        let root = Path::new("/p");
        decide(&store, root, &[part(CONFIG_FILE, "aa")], Decision::Trusted, 1);
        let trust = store.document::<Trust>(TRUST_DOC).get();
        let reviewed = store.document::<Reviewed>(REVIEWED_DOC).get();
        let entry = &trust.entries[0];
        assert_eq!(reviewed.text(entry), Some("x"));
        let text_only = serde_json::json!({ "entries": reviewed.entries });
        let reviewed = serde_json::from_value::<Reviewed>(text_only).unwrap();
        assert_eq!(reviewed.text(entry), None);
        assert!(Reviewed::merge(Reviewed::default(), reviewed).entries.is_empty());
    }

    #[test]
    fn a_review_needs_the_text_of_the_winning_decision() {
        let t = crate::server::tests::TestCore::new();
        let store = &t.core.services().store;
        let root = Path::new("/p");
        let part = repository_part("old".into(), Vec::new());
        decide(store, root, std::slice::from_ref(&part), Decision::Trusted, 1);
        let parts = [Rooted {
            root: root.into(),
            part,
        }];
        let cancel = CancelToken::detached();
        let has_diff = || {
            let review = since_trusted(&t.core, &cancel, &parts);
            tokio::task::LocalSet::new().block_on(&t.rt, review).unwrap()[0].is_some()
        };
        assert!(has_diff());
        // One document reached disk without the other.
        let trust = store.document::<Trust>(TRUST_DOC);
        trust.update(|trust| trust.entries[0].decided = 2);
        assert!(!has_diff());
        trust.update(|trust| {
            trust.entries[0].decided = 1;
            trust.entries[0].sha256 = sha256::hex(b"new");
        });
        assert!(!has_diff());
        revoke(store, root);
        assert!(!has_diff());
        decide(
            store,
            root,
            std::slice::from_ref(&parts[0].part),
            Decision::Trusted,
            1,
        );
        assert!(has_diff(), "trust after revocation uses the adjusted time");
    }

    #[test]
    fn a_toml_with_only_safe_keys_needs_trust_too() {
        let text: Arc<str> = Arc::from("name = \"tool\"\n");
        let safe = toml_part(&UnsafePart::default(), Arc::clone(&text));
        assert_eq!(safe.items, ["project.toml"], "named by itself");
        assert_eq!(safe.content, text, "the review shows the file");
        let mut part = UnsafePart::default();
        part.env.insert("A".to_owned(), "1".to_owned());
        let p = toml_part(&part, text);
        assert_eq!(p.items, ["env"]);
        assert_eq!(p.sha256, part.digest());
    }
}
