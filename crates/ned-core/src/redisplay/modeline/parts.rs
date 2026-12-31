// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Mode line segments and their click targets.
//! Defer position text until layout so cursor motion can reuse the groups.

use std::cmp::Reverse;

use ned_base::ModeId;

use super::style::{
    BUSY_MARK, CONFLICT_MARK, ENCODING, ICONS, MODIFIED_MARK, PATH, POSITION, READ_ONLY_MARK, SPACES,
    STATE_STYLE, SpacesShown, TABS, TEXT_SIZE, TabsShown, UNSAVED_COUNT,
};
use super::*;
use crate::buffer::lifecycle::PLAIN;
use crate::decor::icon;
use crate::files::marks::{self, FileMark};
use crate::list::editable;
use crate::modal::state as modal_state;
use crate::mode::activate::active_minors;
use crate::space;
use crate::view::frame::Frame;
use crate::view::tab;

const HIGHLIGHT: &str = "mode-line-highlight";

fn hovered(ed: &Editor, view: ViewId) -> Option<HitTarget> {
    ed.ext
        .get::<ModeLines>()?
        .hovered
        .filter(|(over, _)| *over == view)
        .map(|(_, target)| target)
}

const CURRENT_TAB: &str = "●";
const OTHER_TAB: &str = "○";
const CURRENT_SPACE: &str = "◆";
const OTHER_SPACE: &str = "◇";
/// Separate sets more than individual marks but less than the gap to the position.
const SET_GAP: &str = "  ";
const MARKS_LEAD: &str = " ";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Part {
    Text(Span),
    Position(SmallVec<[FaceId; 2]>),
    /// The index into `Groups::targets` applies until a nested part overrides it.
    Seg(u16, Vec<Part>),
}

pub(super) type Seg = Option<u16>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Target {
    Segment(Arc<str>),
    MinorsToggle,
    Lighter(Indicator),
    Activity(&'static str),
    Agent(SessionId),
    Tab(usize),
    Space(space::SpaceId),
    /// The loose mark (the agents' sparkle) in the `tabs` segment.
    Loose,
    Mark(FileMark),
    ConflictNote,
    /// Hover describes the file mark, but a press acts on its tab.
    TabMark(usize, FileMark),
    Unsaved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Indicator {
    Mode(ModeId),
    Feature(&'static str),
}

#[derive(PartialEq, Eq)]
pub(super) struct Groups {
    pub(super) left: Vec<Bit>,
    pub(super) right: Vec<Bit>,
    pub(super) activity: Vec<Bit>,
    /// The same targets and spinners with optional details omitted.
    pub(super) compact_activity: Option<Vec<Bit>>,
    pub(super) remap: FaceRemap,
    pub(super) outer: FaceId,
    pub(super) fingerprint: u64,
    pub(super) targets: Vec<Target>,
    /// Which targets need a pointer hit area, including marks with hover text alone.
    /// Button dispatch checks the command separately.
    pub(super) pressed: Vec<bool>,
    pub(super) clickable: bool,
    pub(super) text_pct: u16,
    pub(super) dir: Option<std::ops::Range<usize>>,
    /// Shorten file paths from the left. Drop a tool's kind whole.
    pub(super) dir_shortens: bool,
    pub(super) current_tab: Option<usize>,
    pub(super) right_ends: Vec<usize>,
}

impl Groups {
    /// Use session IDs so a queued press survives a change of row.
    pub(super) fn hit(targets: &[Target], i: u16) -> HitTarget {
        match targets.get(usize::from(i)) {
            Some(Target::Agent(id)) => HitTarget::Agent(*id),
            _ => HitTarget::Segment(i),
        }
    }

    pub(super) fn pressable(&self, target: u16) -> bool {
        self.pressed.get(usize::from(target)).copied().unwrap_or(false)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Bit {
    Text {
        text: String,
        stack: SmallVec<[FaceId; 6]>,
        seg: Seg,
        elide: bool,
    },
    Position {
        stack: SmallVec<[FaceId; 6]>,
        seg: Seg,
    },
}

pub(super) fn groups(
    ed: &Editor,
    win: &Window,
    buffer: &Buffer,
    roles: &Roles,
    reported: &Reported<'_>,
    fingerprint: u64,
) -> Option<Groups> {
    let view = ed.views.get(win.view)?;
    let cx = Segments {
        ed,
        win,
        view,
        buffer,
        roles,
        reported,
        shown: RefCell::default(),
    };
    let base: SmallVec<[FaceId; 6]> = SmallVec::from_slice(&[roles.bar, roles.bar_size]);
    let (left, mut right) = cx.bar_sides();
    let (activity, compact_activity) = cx.activities(&base);
    // Allocate dots last so a change in their count cannot renumber a queued segment press.
    if let Some(dots) = cx.tagged(&Arc::from(bar::AGENT_DOTS)) {
        right.insert(0, vec![dots]);
    }
    let (right, right_ends) = bar::group(right, &base, false);
    let left = bar::group(left, &base, true).0;
    let targets = cx.shown.into_inner();
    let pressed: Vec<bool> = targets
        .iter()
        .map(|target| match target {
            Target::Segment(name) => pointer::segment_takes_presses(ed, name),
            Target::Activity(source) => reported
                .activities
                .iter()
                .any(|(name, activity, _)| name == source && activity.command.is_some()),
            Target::Mark(_)
            | Target::ConflictNote
            | Target::MinorsToggle
            | Target::Agent(_)
            | Target::Lighter(_)
            | Target::Tab(_)
            | Target::TabMark(..)
            | Target::Space(_)
            | Target::Loose
            | Target::Unsaved => true,
        })
        .collect();
    let clickable = pressed.contains(&true);
    let dir = bar::directory(&left, &targets);
    Some(Groups {
        left,
        right,
        activity,
        compact_activity,
        remap: if win.dimmed {
            roles.dimmed()
        } else {
            FaceRemap::default()
        },
        outer: roles.bar,
        fingerprint,
        targets,
        pressed,
        clickable,
        text_pct: u16::try_from(opt(ed, TEXT_SIZE, buffer.id, view.id)).unwrap_or(100),
        dir,
        dir_shortens: buffer.file.is_some(),
        current_tab: win.frame.and_then(|id| ed.frames.get(id)).map(|f| f.current),
        right_ends,
    })
}

impl Span {
    pub(super) fn file_mark(ed: &Editor, mark: FileMark, role: FaceId) -> Span {
        let faces: SmallVec<[FaceId; 2]> = ed.reg.faces.id(mark.face()).into_iter().chain([role]).collect();
        Span {
            text: mark.icon().glyph.to_owned(),
            faces,
            elide: false,
        }
    }
}

/// Read once for both the fingerprint and the groups. Background services can
/// change their reports between reads.
pub(super) struct Reported<'a> {
    pub(super) letter: Option<(char, FaceId)>,
    pub(super) note: Option<Arc<str>>,
    segments: BTreeMap<&'a str, Vec<Span>>,
    picture: Option<crate::image::PictureLine<'a>>,
    process: Option<&'a ModeLineProcess>,
    pub(super) activities: Vec<(&'static str, Cow<'a, Activity>, Option<&'a str>)>,
}

impl<'a> Reported<'a> {
    pub(super) fn read(ed: &'a Editor, win: &Window, view: &View, buffer: &'a Buffer) -> Self {
        let cx = SegmentCx {
            editor: ed,
            view,
            buffer,
            selected: win.selected,
        };
        let (picture, process) = match buffer.ext.get::<ModeLineProcess>() {
            Some(process) => (None, Some(process)),
            None => (
                crate::image::picture_line(ed, buffer.id, view.id),
                buffer
                    .ext
                    .get::<crate::files::sync::FileNote>()
                    .map(|note| &note.0),
            ),
        };
        Self {
            letter: bar::state_letter(ed, buffer, view.id),
            note: modal_state::note(ed, buffer),
            picture,
            process,
            segments: ed
                .ext
                .get::<ModeLines>()
                .into_iter()
                .flat_map(|state| &state.rust)
                .map(|(name, (render, _))| (&**name, render(&cx)))
                .collect(),
            activities: activity::shown(ed, buffer.id, win.frame).collect(),
        }
    }
}

/// Hash all inputs read by `groups` except the head position.
pub(super) fn fingerprint(
    ed: &Editor,
    win: &Window,
    view: &View,
    buffer: &Buffer,
    reported: &Reported<'_>,
    faces: u64,
) -> u64 {
    let mut h = FxHasher::default();
    (win.selected, win.dimmed, faces).hash(&mut h);
    let cx = SegmentCx {
        editor: ed,
        view,
        buffer,
        selected: win.selected,
    };
    if let Some(state) = ed.ext.get::<ModeLines>() {
        state.generation.hash(&mut h);
        for (name, lua) in &state.lua {
            (name, lua.disabled, lua.outputs.get(&view.id)).hash(&mut h);
        }
    }
    reported.segments.hash(&mut h);
    for shown in &reported.activities {
        shown.hash(&mut h);
    }
    if let Some(marks) = mark_states(ed) {
        (marks.agent_dots)(ed).hash(&mut h);
    }
    hovered(ed, view.id).hash(&mut h);
    // Identical labels can have different click targets, so hash the owner too.
    each_lighter(&cx, |indicator, lighter| (indicator, lighter).hash(&mut h));
    opt(ed, MINOR_MODES_EXPANDED, buffer.id, view.id).hash(&mut h);
    reported.letter.hash(&mut h);
    reported.note.hash(&mut h);
    let read_only = buffer
        .flags
        .intersects(BufferFlags::READ_ONLY | BufferFlags::LOADING);
    (buffer.name(), read_only, buffer.file.is_some(), buffer.modified()).hash(&mut h);
    buffer.props.tag(buffer.name()).hash(&mut h);
    opt(ed, ICONS, buffer.id, view.id).hash(&mut h);
    let shown = marks::icons(ed, buffer, view.id);
    (
        marks::marks(ed, buffer),
        shown,
        marks::read_only_why(ed, buffer.id),
    )
        .hash(&mut h);
    opt(ed, MODIFIED_MARK, buffer.id, view.id).hash(&mut h);
    opt(ed, READ_ONLY_MARK, buffer.id, view.id).hash(&mut h);
    opt(ed, CONFLICT_MARK, buffer.id, view.id).hash(&mut h);
    opt(ed, BUSY_MARK, buffer.id, view.id).hash(&mut h);
    unsaved_count(ed, buffer.id, view.id).hash(&mut h);
    let major = ed.reg.modes.get(buffer.major);
    (major.map(|m| &m.name), major.map(|m| &m.lighter)).hash(&mut h);
    editable::is_editing(ed, buffer.id).hash(&mut h);
    (&reported.picture, reported.process, view.clip.is_some()).hash(&mut h);
    buffer.ext.get::<ModeLineProcess>().is_some().hash(&mut h);
    crate::image::display(ed, buffer.id).is_some().hash(&mut h);
    opt(ed, TABS, buffer.id, view.id).name().hash(&mut h);
    opt(ed, SPACES, buffer.id, view.id).name().hash(&mut h);
    if let Some((id, frame)) = win.frame.and_then(|f| Some((f, ed.frames.get(f)?))) {
        frame.current.hash(&mut h);
        for tab in &frame.tabs {
            (tab::name(ed, tab), tab.explicit_name.is_some()).hash(&mut h);
            tab::tag(ed, tab).hash(&mut h);
            tab_marks(ed, tab).hash(&mut h);
            tab_state(ed, tab).hash(&mut h);
        }
        let own = space::space_of(ed, id);
        own.hash(&mut h);
        for space in space::ids(ed) {
            space.hash(&mut h);
            if space == own {
                space::name(ed, space).hash(&mut h);
            } else {
                space_state(ed, id, space).hash(&mut h);
            }
        }
        loose_state(ed, id).hash(&mut h);
    }
    let meta = buffer.meta();
    (
        meta.encoding.name(),
        meta.eol,
        meta.bom,
        is_raw(buffer),
        buffer.file.is_some(),
    )
        .hash(&mut h);
    opt(ed, ENCODING, buffer.id, view.id).hash(&mut h);
    opt(ed, POSITION, buffer.id, view.id).hash(&mut h);
    view.inherited_dir.hash(&mut h);
    let root = crate::project::root::lookup(ed, view.directory(buffer));
    root.map(|root| (&root.name, &root.dir)).hash(&mut h);
    buffer.file.as_ref().map(|file| &file.path).hash(&mut h);
    (&buffer.props.kind, buffer.props.role).hash(&mut h);
    opt(ed, PATH, buffer.id, view.id).hash(&mut h);
    opt(ed, STATE_STYLE, buffer.id, view.id).hash(&mut h);
    opt(ed, TEXT_SIZE, buffer.id, view.id).hash(&mut h);
    h.finish()
}

pub(super) struct Segments<'a> {
    pub(super) ed: &'a Editor,
    pub(super) win: &'a Window,
    pub(super) view: &'a View,
    pub(super) buffer: &'a Buffer,
    pub(super) roles: &'a Roles,
    pub(super) reported: &'a Reported<'a>,
    pub(super) shown: RefCell<Vec<Target>>,
}

impl Segments<'_> {
    pub(super) fn tagged(&self, name: &Arc<str>) -> Option<Part> {
        let parts = self.segment(name)?;
        let i = self.target(Target::Segment(Arc::clone(name)))?;
        let lit = pointer::segment_takes_presses(self.ed, name);
        Some(Part::Seg(i, self.lit_if_hovered(i, lit, parts)))
    }

    pub(super) fn lit_if_hovered(&self, i: u16, lit: bool, parts: Vec<Part>) -> Vec<Part> {
        if !lit || hovered(self.ed, self.win.view) != Some(Groups::hit(&self.shown.borrow(), i)) {
            return parts;
        }
        self.lit(parts)
    }

    fn lit(&self, parts: Vec<Part>) -> Vec<Part> {
        let Some(face) = self.ed.reg.faces.id(HIGHLIGHT) else {
            return parts;
        };
        parts
            .into_iter()
            .map(|part| match part {
                Part::Text(mut span) => {
                    span.faces.push(face);
                    Part::Text(span)
                }
                part => part,
            })
            .collect()
    }

    pub(super) fn target(&self, target: Target) -> Option<u16> {
        let mut shown = self.shown.borrow_mut();
        let i = u16::try_from(shown.len()).ok()?;
        shown.push(target);
        Some(i)
    }

    pub(super) fn targeted(&self, target: Target, parts: Vec<Part>) -> Vec<Part> {
        let lit = matches!(target, Target::Activity(_));
        match self.target(target) {
            Some(i) => vec![Part::Seg(i, self.lit_if_hovered(i, lit, parts))],
            None => parts,
        }
    }

    pub(super) fn segment(&self, name: &str) -> Option<Vec<Part>> {
        let state = self.ed.ext.get::<ModeLines>();
        let parts = if let Some(lua) = state.and_then(|s| s.lua.get(name)) {
            let spans = lua.outputs.get(&self.win.view)?;
            spans
                .iter()
                .map(|span| {
                    let mut span = span.clone();
                    if span.faces.is_empty() {
                        span.faces.push(self.roles.muted);
                    }
                    Part::Text(span)
                })
                .collect()
        } else if let Some(spans) = self.reported.segments.get(name) {
            spans.iter().cloned().map(Part::Text).collect()
        } else {
            self.builtin(name)?
        };
        let shows = parts.iter().any(|part| match part {
            Part::Text(span) => !span.text.trim().is_empty(),
            Part::Position(_) | Part::Seg(..) => true,
        });
        shows.then_some(parts)
    }

    pub(super) fn builtin(&self, name: &str) -> Option<Vec<Part>> {
        let (b, view) = (self.buffer.id, self.view.id);
        match name {
            "modal" => self.state(),
            "icon" => self.file_type_icon(),
            "path" => self.path(),
            "file" => Some(self.file()),
            // An image or PDF page has no line and column to report.
            "position" if crate::image::display(self.ed, b).is_some() => None,
            "position" => {
                let faces = SmallVec::from_slice(&[self.roles.muted, self.roles.position]);
                opt(self.ed, POSITION, b, view).then(|| vec![Part::Position(faces)])
            }
            "major" => self.major(),
            "minors" => self.minors(),
            bar::AGENT_DOTS => self.agent_dots(),
            "tabs" => self.marks(),
            "encoding" => self.bar_encoding(),
            _ => None,
        }
    }

    pub(super) fn file(&self) -> Vec<Part> {
        let r = self.roles;
        let name = self.buffer.name().to_string();
        let mut parts = vec![Part::Text(Span::new(name, &[r.name]))];
        for shown in marks::icons(self.ed, self.buffer, self.view.id) {
            parts.push(Part::Text(Span::new(" ", &[r.name])));
            let icon = vec![self.mark_part(shown, r.name)];
            parts.extend(self.targeted(Target::Mark(shown), icon));
        }
        parts
    }

    /// A feature or Lua replacement can leave the major segment empty.
    pub(super) fn shows_major(&self) -> bool {
        self.segment("major").is_some()
    }

    fn major(&self) -> Option<Vec<Part>> {
        let r = self.roles;
        let process = self.reported.process;
        let colour = [r.muted, r.mode];
        let mut parts = Vec::new();
        // A process can report a wait without a spinner. Never show the internal root.
        if self.buffer.major == PLAIN {
            if process.is_none_or(|p| p.spans.is_empty()) {
                return None;
            }
        } else {
            let mut name = self.ed.reg.modes.get(self.buffer.major).map_or_else(
                || "Fundamental".to_owned(),
                |mode| match &mode.lighter {
                    Some(lighter) => lighter.trim().to_owned(),
                    None => capitalized(&mode.name),
                },
            );
            if editable::is_editing(self.ed, self.buffer.id) {
                name.insert_str(0, "Editable ");
            }
            parts.push(Part::Text(Span::new(name, &colour)));
        }
        if !parts.is_empty() && (self.reported.picture.is_some() || process.is_some()) {
            parts.push(Part::Text(Span::new(" ", &colour)));
        }
        if let Some(picture) = &self.reported.picture {
            parts.push(Part::Text(Span::new(picture.text(), &colour)));
        }
        if let Some(process) = process {
            // Put status faces last so an error keeps its colour over the mode's face.
            let spans = process.spans.iter().map(|span| {
                let mut faces = SmallVec::from_slice(&colour);
                faces.extend_from_slice(&span.faces);
                Part::Text(Span {
                    text: span.text.clone(),
                    faces,
                    elide: process.running || span.elide,
                })
            });
            if self.buffer.flags.contains(BufferFlags::CONFLICT)
                && self.buffer.ext.get::<ModeLineProcess>().is_none()
            {
                parts.extend(self.targeted(Target::ConflictNote, spans.collect()));
            } else {
                parts.extend(spans);
            }
            if process.running {
                parts.push(Part::Text(Span::new(" ", &colour)));
                parts.push(self.mark_part(FileMark::Busy, r.muted));
            }
        }
        if self.view.clip.is_some() {
            parts.push(Part::Text(Span::new(" Narrow", &[r.muted, r.mode])));
        }
        Some(parts)
    }

    pub(super) fn minors(&self) -> Option<Vec<Part>> {
        let r = self.roles;
        let cx = SegmentCx {
            editor: self.ed,
            view: self.view,
            buffer: self.buffer,
            selected: self.win.selected,
        };
        let mut lighters: Vec<(Indicator, String)> = Vec::new();
        each_lighter(&cx, |indicator, lighter| {
            lighters.push((indicator, lighter.to_lowercase()));
        });
        if lighters.is_empty() {
            return None;
        }
        let expanded = opt(self.ed, MINOR_MODES_EXPANDED, self.buffer.id, self.view.id);
        let toggle = if expanded {
            String::from("⋯")
        } else {
            format!("⋯{}", lighters.len())
        };
        let mut parts = self.targeted(
            Target::MinorsToggle,
            vec![Part::Text(Span::new(toggle, &[r.muted, r.minors]))],
        );
        if expanded {
            for (indicator, lighter) in lighters {
                parts.push(Part::Text(Span::new(" ", &[])));
                let text = vec![Part::Text(Span::new(lighter, &[r.muted, r.minors]))];
                parts.extend(self.targeted(Target::Lighter(indicator), text));
            }
        }
        Some(parts)
    }

    pub(super) fn mark_part(&self, mark: FileMark, name: FaceId) -> Part {
        let r = self.roles;
        let role = match mark {
            FileMark::Modified => name,
            FileMark::Conflict => r.warn,
            FileMark::ReadOnly | FileMark::Busy => r.muted,
        };
        Part::Text(Span::file_mark(self.ed, mark, role))
    }

    pub(super) fn marks(&self) -> Option<Vec<Part>> {
        let id = self.win.frame?;
        let frame = self.ed.frames.get(id)?;
        let sets = [self.space_set(id), self.tab_set(frame), self.loose_mark(id)];
        let mut parts = Vec::new();
        for set in sets.into_iter().flatten() {
            let gap = if parts.is_empty() { MARKS_LEAD } else { SET_GAP };
            parts.push(Part::Text(Span::new(gap, &[])));
            parts.extend(set);
        }
        (!parts.is_empty()).then_some(parts)
    }

    /// Keep creation order so switching spaces leaves the marks in place.
    fn space_set(&self, frame: FrameId) -> Option<Vec<Part>> {
        let shown = opt(self.ed, SPACES, self.buffer.id, self.view.id);
        if shown == SpacesShown::Off || space::count(self.ed) < 2 {
            return None;
        }
        let own = space::space_of(self.ed, frame);
        let mut parts = Vec::new();
        for (i, id) in space::ids(self.ed).into_iter().enumerate() {
            if i > 0 {
                parts.push(Part::Text(Span::new(" ", &[])));
            }
            let (text, face) = if id == own {
                let name = space::name(self.ed, id)
                    .filter(|name| shown == SpacesShown::Names && &**name != space::MAIN);
                let text = name.map_or_else(
                    || CURRENT_SPACE.to_owned(),
                    |name| format!("{CURRENT_SPACE} {name}"),
                );
                (text, self.roles.space)
            } else {
                let state = space_state(self.ed, frame, id).and_then(|state| state.face);
                (OTHER_SPACE.to_owned(), state.unwrap_or(self.roles.space))
            };
            parts.extend(self.mark(Target::Space(id), text, face));
        }
        Some(parts)
    }

    fn tab_set(&self, frame: &Frame) -> Option<Vec<Part>> {
        let several = frame.tabs.len() > 1;
        match opt(self.ed, TABS, self.buffer.id, self.view.id) {
            TabsShown::Dots if several || frame.tabs.iter().any(|tab| tab.explicit_name.is_some()) => {
                Some(self.tab_dots(frame))
            }
            TabsShown::Names if several => Some(self.tab_names(frame)),
            TabsShown::Dots | TabsShown::Names | TabsShown::Off => None,
        }
    }

    fn agent_dots(&self) -> Option<Vec<Part>> {
        let dots = (mark_states(self.ed)?.agent_dots)(self.ed);
        if dots.shown.is_empty() {
            return None;
        }
        let mut parts = Vec::new();
        for (id, face) in dots.shown {
            if !parts.is_empty() {
                parts.push(Part::Text(Span::new(" ", &[])));
            }
            parts.extend(self.mark(Target::Agent(id), "●".to_owned(), face));
        }
        if dots.remaining > 0 {
            parts.push(Part::Text(Span::new(
                format!(" +{}", dots.remaining),
                &[self.roles.muted],
            )));
        }
        Some(parts)
    }

    fn loose_mark(&self, frame: FrameId) -> Option<Vec<Part>> {
        let face = loose_state(self.ed, frame)?.face?;
        let text = super::bar::icon_text(self.ed, icon::AGENT)?;
        Some(self.mark(Target::Loose, text, face))
    }

    fn mark(&self, target: Target, text: String, face: FaceId) -> Vec<Part> {
        let mark = vec![Part::Text(Span::new(text, &[face]))];
        match self.target(target) {
            Some(at) => vec![Part::Seg(at, self.lit_if_hovered(at, true, mark))],
            None => mark,
        }
    }

    fn tab_dots(&self, frame: &Frame) -> Vec<Part> {
        let r = self.roles;
        let mut parts = Vec::new();
        let mut named = false;
        for (i, tab) in frame.tabs.iter().enumerate() {
            let name = tab.explicit_name.as_deref();
            if i > 0 {
                let gap = if named || name.is_some() { "  " } else { " " };
                parts.push(Part::Text(Span::new(gap, &[])));
            }
            named = name.is_some();
            let (dot, colour) = if i == frame.current {
                (CURRENT_TAB, r.tab_current)
            } else {
                (OTHER_TAB, r.tab)
            };
            let colour = tab_state(self.ed, tab)
                .and_then(|state| state.face)
                .unwrap_or(colour);
            let text = name.map_or_else(|| dot.to_owned(), |name| format!("{dot} {name}"));
            parts.extend(self.mark(Target::Tab(i), text, colour));
        }
        parts
    }

    fn tab_names(&self, frame: &Frame) -> Vec<Part> {
        let r = self.roles;
        let mut parts = Vec::new();
        for (i, tab) in frame.tabs.iter().enumerate() {
            let (name, current) = (tab::name(self.ed, tab), i == frame.current);
            if i > 0 {
                parts.push(Part::Text(Span::new(" ", &[])));
            }
            let colour = if current { r.tab_current } else { r.tab };
            let (icons, tag) = (tab_marks(self.ed, tab), tab::tag(self.ed, tab));
            // Hovering any target lights the entire tab.
            let first = self.shown.borrow().len();
            let count = 1 + icons.len() + usize::from(tag.is_some());
            let lit = matches!(hovered(self.ed, self.win.view), Some(HitTarget::Segment(over))
                if (first..first + count).contains(&usize::from(over)));
            let seg = |target: Target, parts: Vec<Part>| {
                let parts = if lit { self.lit(parts) } else { parts };
                self.targeted(target, parts)
            };
            let name = vec![Part::Text(Span::new(name.to_string(), &[colour]))];
            let mut shown = seg(Target::Tab(i), name);
            // The gap before a mark belongs to its hit area.
            for mark in icons {
                let icon = vec![
                    Part::Text(Span::new(" ", &[colour])),
                    self.mark_part(mark, colour),
                ];
                shown.extend(seg(Target::TabMark(i, mark), icon));
            }
            if let Some(tag) = tag {
                let tag = vec![Part::Text(Span::new(format!(" {tag}"), &[r.kind]))];
                shown.extend(seg(Target::Tab(i), tag));
            }
            parts.extend(shown);
        }
        parts
    }
}

fn tab_marks(ed: &Editor, tab: &tab::Tab) -> SmallVec<[FileMark; 3]> {
    ed.views
        .get(tab.selected)
        .and_then(|view| Some(marks::icons(ed, ed.buffers.get(view.buffer)?, tab.selected)))
        .unwrap_or_default()
}

/// Hide the count if only the current buffer is unsaved. Its dot already says so.
pub(super) fn unsaved_count(ed: &Editor, b: BufferId, view: ViewId) -> Option<usize> {
    if !opt(ed, UNSAVED_COUNT, b, view) {
        return None;
    }
    // Counted on every redisplay, so without sorting or allocating.
    let (mut count, mut other) = (0, false);
    for (id, buffer) in ed.buffers.iter() {
        if buffer.unsaved_file() {
            count += 1;
            other |= id != b;
        }
    }
    other.then_some(count)
}

pub(super) fn each_lighter(cx: &SegmentCx<'_>, mut f: impl FnMut(Indicator, &str)) {
    fn features(cx: &SegmentCx<'_>, placement: Placement, f: &mut impl FnMut(Indicator, &str)) {
        let Some(state) = cx.editor.ext.get::<ModeLines>() else {
            return;
        };
        for (def, _) in state
            .features
            .iter()
            .filter(|(def, _)| def.placement == placement)
        {
            let Some(shown) = (def.show)(cx) else {
                continue;
            };
            let lighter = shown.trim();
            if !lighter.is_empty() {
                f(Indicator::Feature(def.name), lighter);
            }
        }
    }
    features(cx, Placement::Front, &mut f);
    for (mode, lighter) in mode_lighters(cx.editor, cx.buffer.id) {
        f(Indicator::Mode(mode), lighter);
    }
    features(cx, Placement::End, &mut f);
}

/// List modes by definition order, newest first, regardless of when they were enabled.
pub(super) fn mode_lighters(ed: &Editor, buffer: BufferId) -> SmallVec<[(ModeId, &str); 4]> {
    let mut lighted: SmallVec<[(ModeId, &str); 4]> = active_minors(ed, buffer)
        .into_iter()
        .filter_map(|mode| {
            let lighter = ed.reg.modes.get(mode)?.lighter.as_deref()?.trim();
            (!lighter.is_empty()).then_some((mode, lighter))
        })
        .collect();
    lighted.sort_unstable_by_key(|&(mode, _)| Reverse(mode));
    lighted
}

/// Preserve the lighters' original case for help and the menu even though the bar lowercases them.
pub fn indicators(ed: &Editor, view: ViewId) -> Vec<(Indicator, String)> {
    let Some(win) = window(ed, view) else {
        return Vec::new();
    };
    let (Some(v), Some(buffer)) = (ed.views.get(view), ed.buffers.get(win.buffer)) else {
        return Vec::new();
    };
    let cx = SegmentCx {
        editor: ed,
        view: v,
        buffer,
        selected: win.selected,
    };
    let mut shown = Vec::new();
    each_lighter(&cx, |indicator, lighter| {
        shown.push((indicator, lighter.to_owned()))
    });
    shown
}

pub(super) fn capitalized(name: &str) -> String {
    let mut chars = name.chars();
    chars
        .next()
        .map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect())
}

pub(super) fn is_raw(buffer: &Buffer) -> bool {
    buffer
        .ext
        .get::<crate::files::sync::FileSync>()
        .is_some_and(crate::files::sync::FileSync::is_raw)
}

pub(super) fn put_parts(bits: &mut Vec<Bit>, parts: &[Part], base: &SmallVec<[FaceId; 6]>, seg: Seg) {
    for part in parts {
        match part {
            Part::Text(span) => {
                let mut bit = text_bit(&span.text, base, &span.faces, seg);
                if let Bit::Text { elide, .. } = &mut bit {
                    *elide = span.elide;
                }
                bits.push(bit);
            }
            Part::Position(faces) => bits.push(position_bit(base, faces, seg)),
            Part::Seg(i, parts) => put_parts(bits, parts, base, Some(*i)),
        }
    }
}

pub(super) fn text_bit(text: &str, base: &SmallVec<[FaceId; 6]>, faces: &[FaceId], seg: Seg) -> Bit {
    let mut stack = base.clone();
    stack.extend_from_slice(faces);
    Bit::Text {
        text: text.to_owned(),
        stack,
        seg,
        elide: false,
    }
}

pub(super) fn position_bit(base: &SmallVec<[FaceId; 6]>, faces: &[FaceId], seg: Seg) -> Bit {
    let mut stack = base.clone();
    stack.extend_from_slice(faces);
    Bit::Position { stack, seg }
}

pub(super) fn seg_of(bit: &Bit) -> Seg {
    match bit {
        Bit::Text { seg, .. } | Bit::Position { seg, .. } => *seg,
    }
}

pub(super) fn bit_text<'a>(bit: &'a Bit, position: &'a str) -> &'a str {
    match bit {
        Bit::Text { text, .. } => text,
        Bit::Position { .. } => position,
    }
}
