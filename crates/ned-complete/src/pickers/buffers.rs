// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Buffer and terminal switchers. Groups and visibility come from buffer properties.
//! Space membership and window history determine which eligible buffer comes first.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, FaceId, FrameId, ViewId};
use ned_core::buffer::kind::{self, Defaults, Group};
use ned_core::buffer::narrow::{Keys, Narrow};
use ned_core::buffer::state::{BufferState, STATE_CHANGED, buffer_state};
use ned_core::buffer::{Buffer, Visibility};
use ned_core::command::{Args, CmdResult, Invocation, Prefix, look_up};
use ned_core::decor::icon::buffer_icon;
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::files::marks;
use ned_core::list::index::{FileRef, LocPos, Target};
use ned_core::option::opt;
use ned_core::prompt::Asker;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::session::restore;
use ned_core::space;
use ned_core::value::{Callback, Value};
use ned_core::view::{history, ops};
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_display::Icon;
use ned_store::schema::bookmarks::Bookmarks;
use ned_store::schema::projects::Projects;
use smallvec::SmallVec;

use super::recent::{exclude_visits, file_candidate, recent_files};
use super::{Where, abbreviate, abbreviate_dir, command, files, pick_in, scope, visit};
use crate::session::{self, Choice, EmptyInput, PickerContext, PickerDef, SessionSpec, SortOrder};
use crate::source::builtin::BufferSource;
use crate::source::fixed::StaticSource;
use crate::source::multi::{MultiPart, MultiSource};
use crate::source::{Candidate, CandidateBatch, CandidateSink, Category, Source, SourceRequest, deliver};

ned_core::declare_options! {
    /// Which rows of the buffer switcher (`buffer.switch`, `terminal.switch`) show an icon before their
    /// name, dimmed, in one column: `all`, every buffer's (a file's type's, a terminal's, an agent's,
    /// git's, a directory's, help's…); `kinds`, only those of the buffers that visit no file; `none`.
    pub SWITCHER_ICONS: SwitcherIcons = "buffers.switcher_icons", default SwitcherIcons::All,
        scopes GLOBAL, flags PERSIST, example SwitcherIcons::Kinds;
    /// Whether the switchers' rows show their buffers' states after their names, in the states' colours
    /// (for example, `claude blocked`).
    pub SWITCHER_STATES: bool = "buffers.switcher_states", default true, scopes GLOBAL, flags PERSIST,
        example false;
}

ned_core::option_enum! {
    /// Which rows of the buffer switcher show an icon (`buffers.switcher_icons`).
    pub enum SwitcherIcons {
        /// Every buffer's.
        All = "all",
        /// Those of the buffers that visit no file.
        Kinds = "kinds",
        /// None.
        Off = "none",
    }
}

pub const NAME: &str = "buffers";

pub const TERMINALS: &str = "terminals";

/// `buffer.kill` includes hidden buffers without narrowing.
pub const NAMES: &str = "buffer-names";

/// A row's title and project-relative directory can both differ from its file name.
pub(crate) fn location_buffer(ed: &Editor, dir: &Path, input: &str) -> Option<(BufferId, usize)> {
    ned_core::files::location::interpretations(Path::new(input)).find_map(|(name, _)| {
        let path = ned_platform::path::lexical(&ned_core::files::visit::resolve_path(dir, name));
        let id = ed.buffers.visiting(&path).or_else(|| {
            ed.buffers
                .iter()
                .find_map(|(id, b)| (restore::placeholder_file(b) == Some(path.as_path())).then_some(id))
        })?;
        Some((id, name.as_os_str().len()))
    })
}

/// The bookmark source tags its rows independently of the configured narrowing key.
const BOOKMARK: &str = "Bookmark";

struct Part {
    name: &'static str,
    key: char,
    category: Category,
    candidates: Vec<Candidate>,
}

impl Part {
    fn of(name: &'static str, key: char, category: Category, candidates: Vec<Candidate>) -> Part {
        let candidates = if matches!(category, Category::File | Category::Directory) {
            candidates.into_iter().map(Candidate::as_path).collect()
        } else {
            candidates
        };
        Part {
            name,
            key,
            category,
            candidates,
        }
    }
}

impl Source for Part {
    fn name(&self) -> &str {
        self.name
    }

    fn category(&self) -> Category {
        self.category.clone()
    }

    fn narrow_key(&self) -> Option<char> {
        Some(self.key)
    }

    fn start(&self, cx: &mut Cx<'_>, _req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        deliver(cx, sink, CandidateBatch(self.candidates.clone()));
        Ok(())
    }
}

/// Use `Category::Buffer` so `prompt.export` makes a buffer list.
struct Switcher(MultiSource);

impl Source for Switcher {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn category(&self) -> Category {
        Category::Buffer
    }

    fn narrowing(&self) -> Vec<(char, Arc<str>)> {
        self.0.narrowing()
    }

    fn is_async(&self) -> bool {
        self.0.is_async()
    }

    fn debounce(&self) -> Duration {
        self.0.debounce()
    }

    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        self.0.start(cx, req, sink)
    }
}

struct Lister<'a> {
    ed: &'a Editor,
    order: Vec<BufferId>,
    root: Option<PathBuf>,
    defaults: Defaults,
    icons: SwitcherIcons,
    states: bool,
}

impl<'a> Lister<'a> {
    fn new(ed: &'a Editor, ctx: &PickerContext) -> Lister<'a> {
        Lister {
            ed,
            order: in_space(ed, ctx, history::by_visibility(ed, ctx.view, ctx.buffer)),
            root: ned_core::project::root::cached_root(ed, &ctx.dir)
                .flatten()
                .map(|r| r.dir),
            defaults: Defaults::of(ed),
            icons: opt(ed, SWITCHER_ICONS, BufferId::default(), ViewId::default()),
            states: opt(ed, SWITCHER_STATES, BufferId::default(), ViewId::default()),
        }
    }

    fn every(&self, keep: impl Fn(&Buffer) -> bool) -> Vec<Candidate> {
        self.order
            .iter()
            .filter_map(|&id| {
                let b = self.ed.buffers.get(id)?;
                (!b.props.is_internal() && keep(b)).then(|| self.candidate(id, b))
            })
            .collect()
    }

    fn buffers(&self, visibility: Visibility, keep: impl Fn(&Buffer) -> bool) -> Vec<Candidate> {
        self.every(|b| self.defaults.visibility(&b.props) == visibility && keep(b))
    }

    fn candidate(&self, id: BufferId, b: &Buffer) -> Candidate {
        self.row(id, b, self.state(id))
    }

    fn row(&self, id: BufferId, b: &Buffer, state: Option<BufferState>) -> Candidate {
        let mut candidate = Candidate::new(Arc::clone(b.name()))
            .with_target(Target::Buffer(id))
            .with_marks(self.marks(b));
        if let Some(state) = state {
            let detail = state.detail(self.ed, id, false);
            if !matches!(self.icons, SwitcherIcons::Off) {
                let (icon, face) = state.icon.unzip();
                candidate.icon = icon.or_else(|| self.icon(b));
                candidate.icon_face = face;
            }
            candidate.marks.push((Cow::Owned(state.label), state.face));
            return candidate.with_annotation(detail);
        }
        if let Some(icon) = self.icon(b) {
            candidate = candidate.with_icon(icon);
        }
        if matches!(&*b.props.kind, kind::TERMINAL | kind::QUAKE | kind::AGENT) {
            let project = ned_core::project::root::display_name(self.ed, &b.dir);
            let place = ned_core::buffer::state::place(self.ed, id, &project, false);
            return candidate.with_annotation(place);
        }
        if let Some(shown) = file_dir(b).and_then(|dir| self.shown_dir(dir)) {
            candidate = candidate.with_dir(shown);
        }
        match b.props.tag(b.name()) {
            Some(tag) => candidate.with_annotation(tag),
            None => candidate,
        }
    }

    fn shown_dir(&self, dir: &Path) -> Option<String> {
        match self.root.as_deref().and_then(|root| dir.strip_prefix(root).ok()) {
            Some(below) if below.as_os_str().is_empty() => None,
            Some(below) => Some(format!("{}/", ned_platform::path::shown(below))),
            None => Some(abbreviate_dir(dir)),
        }
    }

    fn icon(&self, b: &Buffer) -> Option<Icon> {
        match self.icons {
            SwitcherIcons::All => Some(buffer_icon(b)),
            SwitcherIcons::Kinds => b.file.is_none().then(|| buffer_icon(b)),
            SwitcherIcons::Off => None,
        }
    }

    fn marks(&self, b: &Buffer) -> SmallVec<[(Cow<'static, str>, FaceId); 2]> {
        marks::icons(self.ed, b, ViewId::default())
            .into_iter()
            .filter_map(|mark| {
                let face = self.ed.reg.faces.id(mark.face())?;
                Some((Cow::Borrowed(mark.icon().glyph), face))
            })
            .collect()
    }

    fn state(&self, id: BufferId) -> Option<BufferState> {
        self.states.then(|| buffer_state(self.ed, id)).flatten()
    }

    /// Narrowing to a group also reveals its hidden buffers.
    fn parts(&self, keys: &Keys) -> (Vec<MultiPart>, bool) {
        let mut listed = Vec::new();
        let mut groups = Group::ALL.map(|group| {
            Part::of(
                group.title(),
                keys.key(Narrow::Group(group)),
                Category::Buffer,
                Vec::new(),
            )
        });
        for &id in &self.order {
            let Some(b) = self.ed.buffers.get(id).filter(|b| !b.props.is_internal()) else {
                continue;
            };
            let group = Group::of(self.ed, &b.props);
            let mut row = self.candidate(id, b).with_group(group.title());
            row.narrow = Some(keys.key(Narrow::Group(group)));
            if self.defaults.visibility(&b.props) == Visibility::Listed {
                listed.push(row.clone());
            }
            if let Some(part) = groups.iter_mut().find(|part| part.name == group.title()) {
                part.candidates.push(row);
            }
        }
        let has_listed = !listed.is_empty();
        let all = MultiPart {
            source: Rc::new(StaticSource::new(NAME, Category::Buffer, listed)),
            hidden: false,
        };
        let parts = std::iter::once(all)
            .chain(groups.into_iter().map(narrowed))
            .collect();
        (parts, has_listed)
    }

    fn in_project(&self, b: &ned_core::buffer::Buffer) -> bool {
        let dir = file_dir(b).unwrap_or(&b.dir);
        self.root
            .as_deref()
            .is_some_and(|root| ned_core::project::root::belongs_to(self.ed, dir, root))
    }
}

fn file_dir(b: &Buffer) -> Option<&Path> {
    match b.file {
        Some(_) => Some(&b.dir),
        None => restore::placeholder_file(b)?.parent(),
    }
}

pub(super) fn frame_of(ed: &Editor, view: ViewId) -> Option<FrameId> {
    ops::locate(ed, view)
        .map(|at| at.frame)
        .or_else(|| ed.focused_frame())
}

/// Keep the original order within each group and the current buffer last when mixing spaces.
fn in_space(ed: &Editor, ctx: &PickerContext, mut order: Vec<BufferId>) -> Vec<BufferId> {
    let Some(frame) = frame_of(ed, ctx.view) else {
        return order;
    };
    if let Some(held) = space::filter(ed, frame) {
        order.retain(|b| held.contains(b));
        return order;
    }
    let Some(held) = space::held(ed, frame) else {
        return order;
    };
    order.sort_by_key(|b| (*b == ctx.buffer, !held.contains(b)));
    order
}

fn shown(source: Part) -> MultiPart {
    MultiPart {
        source: Rc::new(source),
        hidden: false,
    }
}

fn narrowed(source: Part) -> MultiPart {
    MultiPart {
        source: Rc::new(source),
        hidden: true,
    }
}

fn build(cx: &mut Cx<'_>, ctx: &PickerContext) -> Result<SessionSpec, CmdError> {
    let Where { wide, .. } = scope(cx.editor(), ctx, NAME);
    switcher(cx, ctx, wide)
}

fn switcher(cx: &mut Cx<'_>, ctx: &PickerContext, wide: bool) -> Result<SessionSpec, CmdError> {
    let recent = if wide { recent_files(cx) } else { Vec::new() };
    let store = cx.services().store.clone();
    let ed = cx.editor();
    let keys = Keys::of(ed);
    let bookmark_part = wide.then(|| {
        shown(bookmarks(
            ed,
            keys.key(Narrow::Bookmarks),
            &store.document::<Bookmarks>("bookmarks").get(),
        ))
    });
    let lister = Lister::new(ed, ctx);
    let (mut parts, has_listed) = lister.parts(&keys);
    parts.push(narrowed(Part::of(
        "Hidden Buffer",
        keys.key(Narrow::Hidden),
        Category::Buffer,
        lister.buffers(Visibility::Hidden, |_| true),
    )));
    parts.push(narrowed(Part::of(
        "Modified Buffer",
        keys.key(Narrow::Modified),
        Category::Buffer,
        lister.buffers(Visibility::Listed, |b| b.unsaved_file()),
    )));
    if let Some(bookmarks) = bookmark_part {
        let unvisited = exclude_visits(ed, recent, |_| true);
        parts.push(shown(Part::of(
            "File",
            keys.key(Narrow::RecentFiles),
            Category::File,
            unvisited
                .iter()
                .map(|p| file_candidate(abbreviate(p), p.clone()))
                .collect(),
        )));
        parts.push(bookmarks);
        parts.push(narrowed(project_buffers(keys.key(Narrow::Project), &lister)));
        parts.push(narrowed(project_files(
            keys.key(Narrow::Project),
            lister.root.as_deref(),
            &unvisited,
        )));
        parts.push(narrowed(project_roots(
            keys.key(Narrow::Project),
            &store.document::<Projects>("projects").get(),
        )));
    } else {
        parts.push(narrowed(project_buffers(keys.key(Narrow::Project), &lister)));
    }
    let empty_input = if wide
        && !has_listed
        && frame_of(ed, ctx.view)
            .and_then(|f| space::filter(ed, f))
            .is_some()
    {
        EmptyInput::RequireQuery
    } else {
        EmptyInput::First
    };
    let source = Switcher(MultiSource::new(NAME, parts));
    Ok(SessionSpec {
        sort: SortOrder::Store,
        require_match: true,
        empty_input,
        file_locations: true,
        history: Some(Arc::from(ned_core::prompt::history::BUFFERS)),
        icons: true,
        refresh: Some(Rc::new(move |cx, ctx| switcher(cx, ctx, wide))),
        ..SessionSpec::new("Switch to: ", Rc::new(source))
    })
}

/// Prefer local terminals, then the previous terminal ahead of more urgent ones.
fn build_terminals(cx: &mut Cx<'_>, ctx: &PickerContext) -> Result<SessionSpec, CmdError> {
    let lister = Lister::new(cx.editor(), ctx);
    let mut ticking = false;
    let mut terminals: Vec<_> = lister
        .order
        .iter()
        .filter_map(|&id| {
            let b = lister.ed.buffers.get(id)?;
            let terminal = matches!(&*b.props.kind, kind::TERMINAL | kind::QUAKE | kind::AGENT);
            if !terminal || b.props.is_internal() {
                return None;
            }
            // A retained ACP thread keeps its kind after the Live entry goes away.
            let state = if &*b.props.kind == kind::AGENT {
                let state = buffer_state(lister.ed, id)?;
                lister.states.then_some(state)
            } else {
                lister.state(id)
            };
            ticking |= state.as_ref().is_some_and(|state| state.clock.is_some());
            let rank = state.as_ref().map_or(0, |state| state.rank);
            let mut row = lister.row(id, b, state);
            row.menu = Some("live.actions");
            Some((id, b.last_visited, rank, row))
        })
        .collect();
    let held = frame_of(lister.ed, ctx.view).and_then(|frame| space::held(lister.ed, frame));
    let local = |id: BufferId| held.is_some_and(|set| set.contains(&id));
    let previous = terminals
        .iter()
        .filter(|t| t.0 != ctx.buffer && t.1 > 0)
        .max_by_key(|t| (local(t.0), t.1))
        .map(|t| t.0);
    terminals
        .sort_by_key(|&(id, _, rank, _)| (id == ctx.buffer, !local(id), Some(id) != previous, Reverse(rank)));
    if ticking {
        tick_terminals(cx);
    }
    let terminals = terminals
        .into_iter()
        .map(|(_, _, _, candidate)| candidate)
        .collect();
    let key = Keys::of(cx.editor()).key(Narrow::Group(Group::Terminals));
    let source = Part::of("Terminal", key, Category::Buffer, terminals);
    Ok(SessionSpec {
        sort: SortOrder::Store,
        require_match: true,
        history: Some(Arc::from(ned_core::prompt::history::BUFFERS)),
        empty_input: EmptyInput::First,
        keymap: Some("picker:live".into()),
        icons: true,
        ..SessionSpec::new("Terminal: ", Rc::new(source))
    })
}

/// Rebuilding an open switcher rearms the clock only if a row still needs updates.
fn tick_terminals(cx: &mut Cx<'_>) {
    struct Tick;
    if cx.editor().ext.get::<Tick>().is_some() {
        return;
    }
    let at = cx.services().clock.now() + Duration::from_secs(1);
    let ed = cx.editor();
    ed.ext.insert(Tick);
    ed.timers.add_redraw(
        at,
        Callback::Rust(Rc::new(|cx: &mut Cx<'_>, _: &[Value]| {
            cx.editor().ext.remove::<Tick>();
            states_changed(cx, &[])
        })),
    );
}

fn project_buffers(key: char, lister: &Lister<'_>) -> Part {
    Part::of(
        "Project Buffer",
        key,
        Category::Buffer,
        lister.buffers(Visibility::Listed, |b| lister.in_project(b)),
    )
}

fn bookmarks(ed: &mut Editor, key: char, bookmarks: &Bookmarks) -> Part {
    // A slot store sets `stored` until the user names the pin. Omit these unnamed pins.
    let candidates = bookmarks
        .bookmarks
        .iter()
        .filter(|bm| !bm.stored && matches!(bm.kind.as_str(), "file" | "dir"))
        .map(|bm| super::pins::switch_candidate(ed, bm))
        .collect();
    Part::of(BOOKMARK, key, Category::Bookmark, candidates)
}

fn project_files(key: char, root: Option<&Path>, unvisited: &[PathBuf]) -> Part {
    let candidates = root.map_or_else(Vec::new, |root| {
        unvisited
            .iter()
            .filter_map(|p| {
                let part = ned_platform::path::shown(p.strip_prefix(root).ok()?).into_owned();
                let part = if part.is_empty() { "./".to_owned() } else { part };
                Some(file_candidate(part, p.clone()))
            })
            .collect()
    });
    Part::of("Project File", key, Category::File, candidates)
}

fn project_roots(key: char, projects: &Projects) -> Part {
    let candidates = projects
        .projects
        .iter()
        .map(|p| Candidate::new(abbreviate_dir(&p.root)).with_target(Target::Dir(p.root.clone())))
        .collect();
    Part::of("Project Root", key, Category::Directory, candidates)
}

fn switch(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let here = super::buffer_dir(&core, &inv)?;
        let wide = matches!(inv.prefix, Prefix::Universal(_));
        let asker = if core.read(|r| ned_core::project::root::cached_root(r.editor(), &here).is_some())? {
            Asker::of(&inv)
        } else {
            let _activity = ned_core::redisplay::modeline::RunningActivity::begin(
                &core,
                "buffer.switch",
                format!("Finding project root for {}", abbreviate_dir(&here)),
            )?;
            let ((), asker) = look_up(&core, &inv, async {
                // The switcher can still list buffers without a project.
                let _ = ned_core::project::root::find_root(&core, &here).await;
                Ok(())
            })
            .await?;
            asker
        };
        let at = Where { dir: here, wide };
        match pick_in(&core, asker, NAME, at).await? {
            Choice::Candidate(candidate) => act(&core, &inv, candidate).await,
            Choice::Input(name) if !name.is_empty() => {
                let found = core.read(|r| r.editor().buffers.by_name(&name))?;
                let b = found.ok_or_else(|| CmdError::user(format!("No buffer named {name}")))?;
                core.update(|cx| visit::show(cx.editor(), inv.view, b).map(drop))?
            }
            Choice::Input(_) => Err(CmdError::user("No matching buffer")),
        }
    })
}

async fn act(core: &AsyncCx, inv: &Invocation, candidate: Candidate) -> CmdResult {
    if candidate.group.as_deref() == Some(BOOKMARK) {
        return super::pins::goto_named(core, inv, &candidate.text).await;
    }
    if let (Some(Target::Buffer(b)), Some(location)) = (&candidate.target, candidate.location)
        && core.read(|r| {
            r.editor()
                .buffers
                .get(*b)
                .and_then(restore::placeholder_file)
                .is_some()
        })?
    {
        return ned_core::files::visit::find_restored_at(core, inv.view, *b, location, &inv.cancel)
            .await
            .map(drop);
    }
    match candidate.target {
        Some(Target::Dir(root)) => {
            let at = Where {
                dir: root,
                wide: false,
            };
            match pick_in(core, Asker::of(inv), files::NAME, at).await? {
                Choice::Candidate(file) => {
                    visit::find_at(core, inv, &visit::path_of(&file, Path::new("/")), file.location).await
                }
                Choice::Input(_) => Ok(()),
            }
        }
        Some(Target::Location {
            file: FileRef::Path(path),
            at: LocPos::Byte(0),
            ..
        }) if candidate.path => visit::find_at(core, inv, &path, candidate.location).await,
        Some(Target::Buffer(b)) => core.update(|cx| {
            let ed = cx.editor();
            let view = visit::show(ed, inv.view, b)?;
            if let Some(location) = candidate.location
                && let Some(b) = ed.views.get(view).map(|v| v.buffer)
                && ed.buffers.get(b).is_some_and(|buffer| buffer.file.is_some())
            {
                ned_core::files::location::apply(location, ed, view, b);
            }
            Ok(())
        })?,
        Some(target) => visit::jump(core, inv, &target).await,
        None => Ok(()),
    }
}

/// Open both documents before the startup load or the first wide switcher sees empty lists.
fn open_documents(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let store = &cx.services().store;
    store.document::<Bookmarks>("bookmarks");
    store.document::<Projects>("projects");
    Ok(Value::Nil)
}

fn build_names(cx: &mut Cx<'_>, ctx: &PickerContext) -> Result<SessionSpec, CmdError> {
    let ed = cx.editor();
    Ok(SessionSpec {
        history: Some(Arc::from(ned_core::prompt::history::BUFFERS)),
        require_match: true,
        default: ed.buffers.get(ctx.buffer).map(|b| Arc::clone(b.name())),
        ..SessionSpec::new("Buffer: ", Rc::new(BufferSource::of(ed, ctx.view)))
    })
}

fn states_changed(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    session::rebuild(cx, TERMINALS);
    session::rebuild(cx, NAME);
    session::rebuild(cx, NAMES);
    Ok(Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    session::define_picker(
        reg,
        PickerDef {
            name: Arc::from(NAME),
            build: Rc::new(build),
        },
    )?;
    session::define_picker(
        reg,
        PickerDef {
            name: Arc::from(TERMINALS),
            build: Rc::new(build_terminals),
        },
    )?;
    session::define_picker(
        reg,
        PickerDef {
            name: Arc::from(NAMES),
            build: Rc::new(build_names),
        },
    )?;
    reg.on(Subscription {
        id: Default::default(),
        kind: EventKind::StartupIdle,
        priority: 0,
        scope: Scope::Global,
        once: true,
        is_async: false,
        callback: Callback::Rust(Rc::new(open_documents)),
        owner: reg.unit(),
    });
    for kind in [
        EventKind::Feature(Arc::from(STATE_CHANGED)),
        EventKind::BufferRenamed,
    ] {
        super::subscribe(reg, kind, states_changed);
    }
    command(
        reg,
        "buffer.switch",
        "Switch to a buffer; with \\[prefix.universal] also to recent files, bookmarks and projects.\nUse `PATH:N` for line N, `PATH:N:C` for column C, or `PATH:N-M` to select whole lines.\n\nOn empty input, \\<picker>\\[prompt.submit_input] visits the first listed buffer, preferring the most recent other buffer no window shows.\n\nNarrowing keys: \\{buffers.narrow_keys}.",
        switch,
    )
}
