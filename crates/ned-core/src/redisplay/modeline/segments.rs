// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use super::*;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Span {
    pub text: String,
    /// Its faces, bottom to top.
    pub faces: SmallVec<[FaceId; 2]>,
    /// Whether a crowded mode line can shorten this process label to keep its suffix visible.
    pub elide: bool,
}

impl Span {
    pub fn new(text: impl Into<String>, faces: &[FaceId]) -> Span {
        Span {
            text: text.into(),
            faces: SmallVec::from_slice(faces),
            elide: false,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SegmentCx<'a> {
    pub editor: &'a Editor,
    pub view: &'a View,
    pub buffer: &'a Buffer,
    /// Selection is per frame, even when another frame has keyboard focus.
    pub selected: bool,
}

pub type RustSegment = fn(&SegmentCx<'_>) -> Vec<Span>;

/// Hover text for the echo area.
pub type SegmentAbout = fn(&SegmentCx<'_>) -> Option<String>;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MarkState {
    /// Without a face, tabs and spaces still show hover details but the loose mark disappears.
    pub face: Option<FaceId>,
    /// Describe the state on hover so colour is never the only cue.
    pub about: String,
}

/// The visible agent dots, oldest session first, and the number beyond the display limit.
#[derive(Default, Hash)]
pub struct AgentDots {
    pub shown: SmallVec<[(SessionId, FaceId); 6]>,
    pub remaining: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct MarkStates {
    /// The agents working or needing attention across all tabs and spaces.
    pub agent_dots: fn(&Editor) -> AgentDots,
    pub agent_about: fn(&Editor, SessionId) -> Option<String>,
    pub tab: fn(&Editor, &Tab) -> Option<MarkState>,
    /// Only queried for spaces other than the frame's current one.
    pub space: fn(&Editor, FrameId, SpaceId) -> Option<MarkState>,
    /// The loose `•` represents what no other mark in the frame's row leads to.
    pub loose: fn(&Editor, FrameId) -> Option<MarkState>,
    pub show_loose: Option<&'static str>,
}

/// Feature lighters let states such as macro recording appear alongside minor modes.
pub type Lighter = fn(&SegmentCx<'_>) -> Option<Cow<'static, str>>;

pub type TurnOff = fn(&mut Cx<'_>, ViewId) -> CmdResult;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Placement {
    /// Before the mode names, newest first.
    Front,
    /// After the mode names, oldest first.
    End,
}

#[derive(Clone, Copy, Debug)]
pub struct LighterDef {
    pub name: &'static str,
    pub doc: &'static str,
    pub show: Lighter,
    /// `None` hides the menu and omits the minor mode label in help.
    pub off: Option<TurnOff>,
    pub placement: Placement,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Dep {
    Event(EventKind),
    Every(Duration),
}

pub(super) const MAX_FAILURES: u32 = 3;

pub(super) struct LuaSegment {
    pub(super) render: Rc<dyn ScriptFn>,
    pub(super) on_click: Option<Rc<dyn ScriptFn>>,
    pub(super) every: Option<Duration>,
    pub(super) timer: Option<TimerId>,
    pub(super) subs: Vec<SubId>,
    pub(super) outputs: HashMap<ViewId, Vec<Span>>,
    pub(super) stale: bool,
    /// Computations in a row in which it failed for some window.
    pub(super) failures: u32,
    pub(super) disabled: bool,
    pub(super) owner: UnitId,
    /// A stale handle must not remove a newer definition.
    pub(super) generation: u64,
}

/// A feature can replace a built-in segment by name.
pub fn define_rust_segment(reg: &mut Registrar<'_>, name: &str, render: RustSegment) {
    layer(reg, name, render, |lines, name, value| {
        if let Some(value) = value {
            lines.rust.insert(name, value);
        } else {
            lines.rust.remove(&name);
        }
    });
}

pub fn define_segment_about(reg: &mut Registrar<'_>, name: &str, about: SegmentAbout) {
    layer(reg, name, about, |lines, name, value| {
        if let Some(value) = value {
            lines.abouts.insert(name, value);
        } else {
            lines.abouts.remove(&name);
        }
    });
}

/// Replacing a lighter preserves its position. Rollback restores the previous live definition.
pub fn define_lighter(reg: &mut Registrar<'_>, def: LighterDef) {
    layer(reg, def.name, def, |lines, name, value| {
        let features = &mut lines.features;
        match (features.iter().position(|(d, _)| d.name == &*name), value) {
            (Some(at), Some((mut def, unit))) => {
                def.placement = features[at].0.placement;
                features[at] = (def, unit);
            }
            (None, Some(v)) => match v.0.placement {
                Placement::Front => features.insert(0, v),
                Placement::End => features.push(v),
            },
            (Some(at), None) => {
                features.remove(at);
            }
            _ => {}
        }
    });
}

/// Rolling back the current owner restores the previous live callbacks.
pub fn define_mark_states(reg: &mut Registrar<'_>, states: MarkStates) {
    layer(reg, "", states, |lines, _, value| lines.marks = value);
}

struct Layers<T>(BTreeMap<Arc<str>, Vec<(T, UnitId)>>);
impl<T> Default for Layers<T> {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}

type ShowLayer<T> = fn(&mut ModeLines, Arc<str>, Option<(T, UnitId)>);

fn layer<T: Copy + 'static>(reg: &mut Registrar<'_>, name: &str, value: T, show: ShowLayer<T>) {
    let unit = reg.unit();
    let name: Arc<str> = Arc::from(name);
    let ed = reg.editor();
    ed.ext
        .get_or_default::<Layers<T>>()
        .0
        .entry(Arc::clone(&name))
        .or_default()
        .push((value, unit));
    show(state(ed), Arc::clone(&name), Some((value, unit)));
    reg.record(move |cx| {
        let ed = cx.editor();
        let table = &mut ed.ext.get_or_default::<Layers<T>>().0;
        let Some(stack) = table.get_mut(&name) else { return };
        let Some(index) = stack.iter().rposition(|(_, owner)| *owner == unit) else {
            return;
        };
        stack.remove(index);
        if index < stack.len() {
            return;
        }
        let previous = stack.last().copied();
        if stack.is_empty() {
            table.remove(&name);
        }
        show(state(ed), name, previous);
        state(ed).rows.clear();
    });
}

pub(super) fn mark_states(ed: &Editor) -> Option<MarkStates> {
    ed.ext.get::<ModeLines>()?.marks.map(|(states, _)| states)
}

pub fn tab_state(ed: &Editor, tab: &Tab) -> Option<MarkState> {
    (mark_states(ed)?.tab)(ed, tab)
}

pub fn space_state(ed: &Editor, frame: FrameId, id: SpaceId) -> Option<MarkState> {
    (mark_states(ed)?.space)(ed, frame, id)
}

pub fn loose_state(ed: &Editor, frame: FrameId) -> Option<MarkState> {
    (mark_states(ed)?.loose)(ed, frame).filter(|state| state.face.is_some())
}

pub fn feature_lighter(ed: &Editor, name: &str) -> Option<LighterDef> {
    let state = ed.ext.get::<ModeLines>()?;
    state
        .features
        .iter()
        .find(|(def, _)| def.name == name)
        .map(|&(def, _)| def)
}

pub fn feature_names(ed: &Editor) -> Vec<&'static str> {
    ed.ext
        .get::<ModeLines>()
        .map(|state| state.features.iter().map(|(def, _)| def.name).collect())
        .unwrap_or_default()
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ModeLineProcess {
    pub spans: Vec<Span>,
    pub running: bool,
}

pub fn set_process(ed: &mut Editor, b: BufferId, spans: Vec<Span>) {
    show_process(ed, b, spans, false);
}

pub fn set_running_process(ed: &mut Editor, b: BufferId, spans: Vec<Span>) {
    show_process(ed, b, spans, true);
}

fn show_process(ed: &mut Editor, b: BufferId, spans: Vec<Span>, running: bool) {
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    if spans.is_empty() {
        buffer.ext.remove::<ModeLineProcess>();
    } else {
        buffer.ext.insert(ModeLineProcess { spans, running });
    }
}

/// Event names follow `ned.on`. Vetoes ask questions and cannot signal a refresh.
pub fn parse_dep(ed: &Editor, name: &str) -> Result<Dep, String> {
    match name {
        "timer.second" => return Ok(Dep::Every(Duration::from_secs(1))),
        "timer.minute" => return Ok(Dep::Every(Duration::from_secs(60))),
        _ => {}
    }
    let parsed = EventKind::parse(name).map_err(|err| err.to_string())?;
    if parsed.kind.runner() != Runner::Emit {
        return Err(format!(
            "`{name}` is a question, not a change: it refreshes nothing"
        ));
    }
    let mode = |m: &str| ed.reg.modes.id(m).ok_or_else(|| format!("unknown mode `{m}`"));
    let kind = match (parsed.kind, parsed.about.as_deref()) {
        (EventKind::ModeEnabled(None), Some(m)) => EventKind::ModeEnabled(Some(mode(m)?)),
        (EventKind::ModeDisabled(None), Some(m)) => EventKind::ModeDisabled(Some(mode(m)?)),
        (EventKind::AnyOptionChanged, Some(option)) => EventKind::OptionChanged(
            ed.reg
                .options
                .id(option)
                .ok_or_else(|| format!("unknown option `{option}`"))?,
        ),
        (kind, _) => kind,
    };
    Ok(Dep::Event(kind))
}

/// One missing result triggers `render(view)` for every window in each frame's current tab.
/// Use all event dependencies and the shortest timer period.
/// Returns the definition's generation, which [`remove_segment`] takes.
pub fn define_segment(
    reg: &mut Registrar<'_>,
    name: &str,
    render: Rc<dyn ScriptFn>,
    deps: &[Dep],
    on_click: Option<Rc<dyn ScriptFn>>,
) -> u64 {
    let unit = reg.unit();
    let name: Arc<str> = Arc::from(name);
    let ed = reg.editor();
    let state = state(ed);
    state.generation += 1;
    let generation = state.generation;
    let subs = subscribe(reg, &name, deps, generation);
    let segment = LuaSegment {
        render,
        on_click,
        every: deps
            .iter()
            .filter_map(|dep| match dep {
                Dep::Every(period) => Some(*period),
                Dep::Event(_) => None,
            })
            .min(),
        timer: None,
        subs,
        outputs: HashMap::new(),
        stale: true,
        failures: 0,
        disabled: false,
        owner: unit,
        generation,
    };
    let ed = reg.editor();
    let lines = super::state(ed);
    let previous = lines.lua.insert(Arc::clone(&name), segment);
    lines.rows.clear();
    if let Some(mut hidden) = previous {
        if let Some(timer) = hidden.timer.take() {
            ed.timers.cancel(timer);
        }
        ed.ext
            .get_or_default::<HiddenSegments>()
            .0
            .entry(Arc::clone(&name))
            .or_default()
            .push(hidden);
    }
    // Rollback restores the previous step before checking which segments still need it.
    reg.record(move |cx| {
        let ed = cx.editor();
        undefine_segment(ed, &name, generation);
        refresh_step(ed);
    });
    reg.background("modeline", refresh);
    generation
}

#[derive(Default)]
struct HiddenSegments(BTreeMap<Arc<str>, Vec<LuaSegment>>);

// The step belongs to the set of live script segments. Its owner may disappear first.
fn refresh_step(ed: &mut Editor) {
    let owner = state(ed).lua.values().next().map(|s| s.owner);
    let steps = &mut ed.reg.hooks.background;
    if let Some(owner) = owner {
        if let Some(step) = steps.iter_mut().find(|s| s.purpose == "modeline") {
            step.owner = owner;
        }
    } else {
        steps.retain(|s| s.purpose != "modeline");
    }
}

fn subscribe(reg: &mut Registrar<'_>, name: &Arc<str>, deps: &[Dep], generation: u64) -> Vec<SubId> {
    let unit = reg.unit();
    deps.iter()
        .filter_map(|dep| match dep {
            Dep::Event(kind) => Some(reg.on(Subscription {
                id: SubId::default(),
                kind: kind.clone(),
                priority: 0,
                scope: Scope::Global,
                once: false,
                is_async: false,
                callback: mark_generation(Arc::clone(name), Some(generation)),
                owner: unit,
            })),
            Dep::Every(_) => None,
        })
        .collect()
}

/// Restore the previous live definition only if this generation still owns the name.
fn undefine_segment(ed: &mut Editor, name: &Arc<str>, generation: u64) {
    let active = state(ed)
        .lua
        .get(name)
        .is_some_and(|s| s.generation == generation);
    let hidden = &mut ed.ext.get_or_default::<HiddenSegments>().0;
    let previous = hidden.get_mut(name).and_then(|stack| {
        if active {
            stack.pop()
        } else {
            stack.retain(|s| s.generation != generation);
            None
        }
    });
    if hidden.get(name).is_some_and(Vec::is_empty) {
        hidden.remove(name);
    }
    if !active {
        return;
    }
    if let Some(timer) = state(ed).lua.remove(name).and_then(|s| s.timer) {
        ed.timers.cancel(timer);
    }
    if let Some(mut previous) = previous {
        previous.stale = true;
        state(ed).lua.insert(Arc::clone(name), previous);
    }
    state(ed).rows.clear();
}

/// Removes the current segment if the handle still names that definition.
pub fn remove_segment(ed: &mut Editor, name: &str, generation: u64) -> bool {
    let lua = &mut state(ed).lua;
    if lua.get(name).is_none_or(|s| s.generation != generation) {
        return false;
    }
    let Some(segment) = lua.remove(name) else {
        return false;
    };
    for sub in segment.subs {
        ed.reg.subscriptions.remove(sub);
    }
    if let Some(timer) = segment.timer {
        ed.timers.cancel(timer);
    }
    ed.ext.get_or_default::<HiddenSegments>().0.remove(name);
    state(ed).rows.clear();
    refresh_step(ed);
    true
}

pub(super) fn stale_marker(name: Arc<str>) -> Callback {
    mark_generation(name, None)
}

fn mark_generation(name: Arc<str>, generation: Option<u64>) -> Callback {
    Callback::Rust(Rc::new(move |cx, _| {
        if let Some(segment) = state(cx.editor()).lua.get_mut(&name)
            && generation.is_none_or(|g| g == segment.generation)
        {
            segment.stale = true;
        }
        Ok(Value::Nil)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::OwnerClass;
    struct Render;
    impl ScriptFn for Render {
        fn call(&self, _: &AsyncCx, _: Vec<Value>) -> Result<Value, ScriptError> {
            Ok(Value::Nil)
        }
        fn start(&self, _: &AsyncCx, _: Vec<Value>, _: CancelToken) -> ScriptTask {
            Box::pin(async { Ok(Value::Nil) })
        }
        fn origin(&self) -> SourceLoc {
            SourceLoc {
                file: Arc::from("test"),
                line: 1,
            }
        }
    }

    #[test]
    fn segment_rollback_skips_closed_units_and_keeps_one_refresh_step() {
        let t = crate::server::tests::TestCore::new();
        t.update(|cx| {
            let mut register = |name: &str, order: [u64; 2]| {
                let unit = cx.editor().units.open(name);
                let mut reg = Registrar::new(cx.editor(), unit, OwnerClass::User);
                let deps = order.map(|s| Dep::Every(Duration::from_secs(s)));
                let generation = define_segment(&mut reg, "clock", Rc::new(Render), &deps, None);
                define_rust_segment(&mut reg, "rust", |_| vec![]);
                assert_eq!(
                    state(reg.editor()).lua["clock"].every,
                    Some(Duration::from_secs(1))
                );
                (unit, generation)
            };
            let (a, first) = register("a", [60, 1]);
            let (b, _) = register("b", [1, 60]);
            let (c, _) = register("c", [1, 60]);
            let marker = mark_generation(Arc::from("clock"), Some(first));
            state(cx.editor()).lua.get_mut("clock").unwrap().stale = false;
            cx.fire(&marker, vec![], None);
            assert!(!state(cx.editor()).lua["clock"].stale);
            crate::unit::rollback(cx, b);
            crate::unit::rollback(cx, c);
            assert_eq!(state(cx.editor()).lua["clock"].owner, a);
            assert_eq!(state(cx.editor()).rust["rust"].1, a);
            let steps = |ed: &Editor| {
                ed.reg
                    .hooks
                    .background
                    .iter()
                    .filter(|s| s.purpose == "modeline")
                    .count()
            };
            assert_eq!(steps(cx.editor()), 1);
            assert!(remove_segment(cx.editor(), "clock", first));
            assert_eq!(steps(cx.editor()), 0);
        });
    }
}
