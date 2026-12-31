// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Mode-line presses run the segment's command in its window.

use super::commands::{
    CLOSE_TAB, MINOR_MODE_MENU, SELECT_SPACE, SELECT_TAB, TOGGLE_MINOR_MODES, VISIT_PROJECT_ROOT,
};
use super::*;
use crate::command::args::{ArgValue, Args};
use crate::command::dispatch::ResolvedCall;
use crate::files::encoding;
use crate::files::marks;
use crate::help::DESCRIBE_MINOR_MODE;
use crate::keymap::describe::BindingInputs;
use crate::space::{self, SpaceId};
use crate::view::tab;

impl ModeLines {
    pub(super) fn on_click(&self, name: &str) -> Option<&Rc<dyn ScriptFn>> {
        self.lua
            .get(name)
            .filter(|segment| !segment.disabled)?
            .on_click
            .as_ref()
    }

    pub(super) fn target(&self, view: ViewId, target: u16) -> Option<&Target> {
        let groups = &self.rows.get(&view)?.shown.groups;
        groups.targets.get(usize::from(target))
    }

    fn resolve(&self, view: ViewId, hit: HitTarget) -> Option<Target> {
        match hit {
            HitTarget::Agent(id) => Some(Target::Agent(id)),
            HitTarget::Segment(i) => self
                .target(view, i)
                .filter(|t| !matches!(t, Target::Agent(_)))
                .cloned(),
            _ => None,
        }
    }

    fn over_tabs(&self) -> Option<ViewId> {
        let (view, HitTarget::Segment(segment)) = self.hovered? else {
            return None;
        };
        matches!(self.target(view, segment)?, Target::Tab(_) | Target::TabMark(..)).then_some(view)
    }

    fn menu_waits(&self) -> bool {
        self.menu
            .as_ref()
            .is_some_and(|(_, cancel)| !cancel.is_cancelled())
    }
}

pub fn clicked(ed: &Editor, view: ViewId, segment: u16) -> Option<Rc<dyn ScriptFn>> {
    let state = ed.ext.get::<ModeLines>()?;
    match state.target(view, segment)? {
        Target::Segment(name) => state.on_click(name).cloned(),
        Target::MinorsToggle
        | Target::Lighter(_)
        | Target::Agent(_)
        | Target::Activity(_)
        | Target::Tab(_)
        | Target::TabMark(..)
        | Target::Space(_)
        | Target::Loose
        | Target::Mark(_)
        | Target::ConflictNote
        | Target::Unsaved => None,
    }
}

pub(super) enum Press {
    Script(Rc<dyn ScriptFn>),
    Command(&'static str, Option<Args>),
    CloseMenu,
    /// Ignores later left presses in a multi-click on a lighter so they don't close the menu just opened.
    Nothing,
}

/// A Lua segment's active `on_click` takes precedence over a built-in command for any button.
pub(super) fn pressed(
    ed: &Editor,
    view: ViewId,
    hit: HitTarget,
    button: MouseButton,
    clicks: u8,
) -> Option<Press> {
    let state = ed.ext.get::<ModeLines>()?;
    let named = |indicator: Indicator| {
        let name = match indicator {
            Indicator::Mode(mode) => Arc::clone(&ed.reg.modes.get(mode)?.name),
            Indicator::Feature(name) => Arc::from(name),
        };
        Some(Args(smallvec::smallvec![ArgValue::Text(name)]))
    };
    let lighter_button = matches!(button, MouseButton::Left | MouseButton::Middle);
    let index = |i: usize| {
        Some(Args(smallvec::smallvec![ArgValue::Number(
            i64::try_from(i).ok()?
        )]))
    };
    match (&state.resolve(view, hit)?, button) {
        (Target::Segment(name), _) => state
            .on_click(name)
            .cloned()
            .map(Press::Script)
            .or_else(|| builtin_command(name, button).map(|command| Press::Command(command, None))),
        (Target::Agent(id), MouseButton::Left) => {
            let args = Args(smallvec::smallvec![ArgValue::Value(Value::Handle(
                Handle::Session(*id)
            ))]);
            Some(Press::Command("agents.switch", Some(args)))
        }
        (Target::Agent(_), _) => None,
        (Target::Activity(source), MouseButton::Left) => {
            activity::command(ed, ed.views.get(view)?.buffer, source).map(|name| Press::Command(name, None))
        }
        (Target::Tab(i) | Target::TabMark(i, _), MouseButton::Left) => {
            Some(Press::Command(SELECT_TAB, Some(index(*i)?)))
        }
        (Target::Tab(i) | Target::TabMark(i, _), MouseButton::Middle) => {
            Some(Press::Command(CLOSE_TAB, Some(index(*i)?)))
        }
        (Target::Activity(_) | Target::Tab(_) | Target::TabMark(..), _) => None,
        (Target::Space(id), MouseButton::Left) => {
            let frame = crate::view::ops::locate(ed, view)?.frame;
            if space::space_of(ed, frame) == *id {
                return Some(Press::Command(SWITCH_SPACE, None));
            }
            let name = Args(smallvec::smallvec![ArgValue::Text(space::name(ed, *id)?)]);
            Some(Press::Command(SELECT_SPACE, Some(name)))
        }
        (Target::Loose, MouseButton::Left) => Some(Press::Command(mark_states(ed)?.show_loose?, None)),
        (Target::Space(_) | Target::Loose, _) => None,
        (Target::ConflictNote, MouseButton::Left) => {
            let buffer = ed.views.get(view)?.buffer;
            marks::command(ed, buffer, marks::FileMark::Conflict, button)
                .map(|name| Press::Command(name, None))
        }
        (Target::ConflictNote, _) => None,
        (Target::Mark(mark), _) => {
            let buffer = ed.views.get(view)?.buffer;
            marks::command(ed, buffer, *mark, button).map(|name| Press::Command(name, None))
        }
        (Target::Unsaved, MouseButton::Left) => Some(Press::Command(SAVE_SOME, None)),
        (Target::Unsaved, _) => None,
        (Target::MinorsToggle, MouseButton::Left) => Some(Press::Command(TOGGLE_MINOR_MODES, None)),
        (Target::Lighter(_), MouseButton::Left) if clicks > 1 => Some(Press::Nothing),
        (Target::Lighter(_), _) if lighter_button && state.menu_waits() => Some(Press::CloseMenu),
        (Target::Lighter(indicator), MouseButton::Left) => {
            Some(Press::Command(MINOR_MODE_MENU, Some(named(*indicator)?)))
        }
        (Target::Lighter(indicator), MouseButton::Middle) => {
            Some(Press::Command(DESCRIBE_MINOR_MODE, Some(named(*indicator)?)))
        }
        (Target::MinorsToggle | Target::Lighter(_), _) => None,
    }
}

pub(super) fn builtin_command(name: &str, button: MouseButton) -> Option<&'static str> {
    match (name, button) {
        ("file", MouseButton::Left) => Some("buffer.previous"),
        ("file", MouseButton::Right) => Some("buffer.next"),
        ("project", MouseButton::Left) => Some(VISIT_PROJECT_ROOT),
        ("encoding", MouseButton::Left) => Some(ENCODING_ACTIONS),
        ("eol", MouseButton::Left) => Some("file.set_line_endings"),
        ("lsp", MouseButton::Left) => Some("lsp.menu"),
        ("tooling", MouseButton::Left) => Some("lsp.diagnostics_list"),
        ("blob", MouseButton::Left) => Some("git.blob_visit_file"),
        ("branch", MouseButton::Left) => Some("git.branches_pick"),
        _ => None,
    }
}

pub(super) fn segment_takes_presses(ed: &Editor, name: &str) -> bool {
    let scripted = ed
        .ext
        .get::<ModeLines>()
        .is_some_and(|s| s.on_click(name).is_some());
    scripted
        || [MouseButton::Left, MouseButton::Right]
            .into_iter()
            .filter_map(|button| builtin_command(name, button))
            .any(|command| ed.reg.commands.id(command).is_some())
}

/// Defer Lua `on_click(view, button)` until the editor borrow ends.
/// Unhandled events go to the window model's sink ([`crate::view::pointer::Pointer`]).
#[derive(Clone, Copy, Debug, Default)]
pub struct ModeLinePointer;

fn wheel_tab_command(rows: f32) -> &'static str {
    if rows > 0.0 { "tab.next" } else { "tab.previous" }
}

pub(super) const ENCODING_ACTIONS: &str = "file.encoding_actions";

const SAVE_SOME: &str = "file.save_some";

const SWITCH_SPACE: &str = "space.switch";

/// Wheel events identify the window but omit the position, so remember the last target.
pub(super) fn track_hover(ed: &mut Editor, ev: &InputEvent) {
    let (point, over) = match ev {
        InputEvent::Pointer {
            kind: PointerKind::Move,
            frame,
            pos,
            hit:
                Some(Hit {
                    area: HitArea::ModeLine,
                    target,
                    view: Some(view),
                    ..
                }),
            ..
        } => (Some((*frame, *pos)), Some((*view, *target))),
        InputEvent::Pointer {
            kind: PointerKind::Move | PointerKind::Leave,
            ..
        } => (None, None),
        _ => return,
    };
    state(ed).pointer = point;
    set_hover(ed, over);
}

/// Tracks changes beneath a still pointer before the frame publishes its echo and highlight.
pub(in crate::redisplay) fn refresh_hover(
    ed: &mut Editor,
    frame: FrameId,
    bar: Option<&ned_display::FrameModeLine>,
    echo: ned_display::RectPx,
    metrics: &MetricsTable,
) -> bool {
    let Some(lines) = ed.ext.get::<ModeLines>() else {
        return false;
    };
    let Some((over_frame, (x, y))) = lines.pointer else {
        return false;
    };
    if over_frame != frame {
        return false;
    }
    let (x, y) = (x as i32, y as i32);
    // Other segments can have multi-row descriptions. Agent dots always use the actual bar.
    let over_grown_echo = matches!(lines.hovered, Some((_, HitTarget::Segment(_))))
        && lines.mark_echo.is_some()
        && echo.contains(x, y)
        && ed.frames[frame].echo.rows > 1;
    let over = bar
        .filter(|bar| bar.rect.contains(x, y) || over_grown_echo)
        .map(|bar| {
            let target = bar.row.map.target_at((x - bar.rect.x) as u32);
            (bar.view, target)
        });
    let changed = set_hover(ed, over);
    if changed {
        refresh_agent_echo(ed, frame, metrics);
    }
    changed
}

/// Only a user-set lock needs key substitution. The route epoch tracks changes
/// to modes, layers and transients.
#[derive(PartialEq, Eq)]
pub(super) struct MarkDescription {
    buffer: BufferId,
    mark: marks::FileMark,
    loading: bool,
    read_only: Option<marks::ReadOnlyWhy>,
    keys: Option<(u64, BindingInputs)>,
}

impl MarkDescription {
    fn at(ed: &Editor, view: ViewId, mark: marks::FileMark) -> Option<Self> {
        let buffer = ed.views.get(view)?.buffer;
        let b = ed.buffers.get(buffer)?;
        let loading = b.flags.contains(crate::buffer::BufferFlags::LOADING);
        let read_only = marks::read_only_why(ed, buffer);
        let keys = if mark == marks::FileMark::ReadOnly && read_only == Some(marks::ReadOnlyWhy::Made) {
            Some((ed.route().load(), BindingInputs::of(ed, view)?))
        } else {
            None
        };
        Some(Self {
            buffer,
            mark,
            loading,
            read_only,
            keys,
        })
    }
}

fn set_hover(ed: &mut Editor, over: Option<(ViewId, HitTarget)>) -> bool {
    let over = over.filter(|(_, t)| matches!(t, HitTarget::Segment(_) | HitTarget::Agent(_)));
    let lines = state(ed);
    let changed = std::mem::replace(&mut lines.hovered, over) != over;
    if lines.over_tabs().is_none() {
        lines.tab_wheel = None;
    }
    if changed || matches!(over, Some((_, HitTarget::Segment(_)))) {
        echo_mark(ed, over, changed);
    }
    changed
}

/// Refresh before measuring the echo area and limit the message to one row
/// so a new failure notice cannot move the dot under a stationary pointer.
pub(crate) fn refresh_agent_echo(ed: &mut Editor, frame: FrameId, metrics: &MetricsTable) {
    let Some(lines) = ed.ext.get::<ModeLines>() else {
        return;
    };
    let Some((_, HitTarget::Agent(id))) = lines.hovered else {
        return;
    };
    if lines.pointer.map(|(f, _)| f) != Some(frame) {
        return;
    }
    let said = mark_states(ed)
        .and_then(|marks| (marks.agent_about)(ed, id))
        .map(|text| {
            let cols = crate::redisplay::frame_layout::echo_text_cols(&ed.frames[frame], metrics);
            (frame, crate::redisplay::echo::one_row(text, cols))
        });
    // Entering a dot and a change of its state both take precedence over a completion notice.
    show_echo(ed, said, true);
}

/// Clear the echo on leaving only if no newer message replaced it.
fn echo_mark(ed: &mut Editor, over: Option<(ViewId, HitTarget)>, changed: bool) {
    let resolved = over.and_then(|(view, hit)| {
        let target = ed.ext.get::<ModeLines>()?.resolve(view, hit)?;
        let frame = crate::view::ops::locate(ed, view)?.frame;
        Some((view, frame, target))
    });
    if let Some((view, frame, Target::Mark(mark))) = resolved {
        let inputs = MarkDescription::at(ed, view, mark);
        let lines = state(ed);
        if !changed
            && inputs.is_some()
            && lines.described_mark == inputs
            && (lines.mark_echo.is_some() || ed.frames[frame].echo.message.is_some())
        {
            return;
        }
        state(ed).described_mark = inputs;
    } else {
        state(ed).described_mark = None;
    }
    let said = resolved.and_then(|(view, frame, target)| {
        let said = match &target {
            Target::Mark(mark) => marks::describe(ed, ed.views.get(view)?.buffer, *mark, Some(view)),
            Target::TabMark(i, mark) => {
                let tab = ed.frames.get(frame)?.tabs.get(*i)?;
                marks::describe(ed, ed.views.get(tab.selected)?.buffer, *mark, None)
            }
            Target::Tab(i) if opt(ed, TABS, BufferId::default(), view) == TabsShown::Dots => {
                let tab = ed.frames.get(frame)?.tabs.get(*i)?;
                let mut said = tab::name(ed, tab).to_string();
                if let Some(tag) = tab::tag(ed, tab) {
                    said = format!("{said} ({tag})");
                }
                if let Some(state) = tab_state(ed, tab).filter(|state| !state.about.is_empty()) {
                    let name = tab::name(ed, tab);
                    let detail = state
                        .about
                        .strip_prefix(&*name)
                        .and_then(|s| s.strip_prefix(' '))
                        .unwrap_or(&state.about);
                    said = format!("{said}   {detail}");
                }
                said
            }
            Target::Space(id) => space_echo(ed, frame, *id)?,
            Target::Loose => format!("{}; click to show it here", loose_state(ed, frame)?.about),
            Target::Segment(name) => segment_echo(ed, view, name)?,
            _ => return None,
        };
        Some((frame, said))
    });
    show_echo(ed, said, changed);
}

fn show_echo(ed: &mut Editor, said: Option<(FrameId, String)>, replace_message: bool) {
    // Only a prompt in a card leaves the echo area free for hover text.
    let said = said.filter(|(frame, _)| {
        let Some(f) = ed.frames.get(*frame) else {
            return false;
        };
        f.echo.prompts.last().is_none_or(|id| {
            ed.prompts
                .get(*id)
                .is_some_and(|p| f.echo.host_of(p.view).is_some())
        })
    });
    let left = state(ed).mark_echo.take();
    if let Some((frame, message)) = left {
        if said.as_ref().is_some_and(|(f, s)| *f == frame && s == &*message) {
            state(ed).mark_echo = Some((frame, message));
            return;
        }
        if let Some(f) = ed.frames.get_mut(frame)
            && f.echo.message.as_ref().is_some_and(|m| Arc::ptr_eq(m, &message))
        {
            f.echo.message = None;
        } else if !replace_message {
            return;
        }
    }
    if let Some((frame, text)) = said {
        if !replace_message && ed.frames.get(frame).is_some_and(|f| f.echo.message.is_some()) {
            return;
        }
        crate::prompt::echo::flash(ed, frame, &text);
        state(ed).mark_echo = ed
            .frames
            .get(frame)
            .and_then(|f| f.echo.message.clone())
            .map(|m| (frame, m));
    }
}

fn space_echo(ed: &Editor, frame: FrameId, id: SpaceId) -> Option<String> {
    let name = space::name(ed, id)?;
    let own = space::space_of(ed, frame) == id;
    let tabs = if own {
        ed.frames.get(frame)?.tabs.len()
    } else {
        space::layout(ed, id).map_or(1, |layout| layout.tabs.len())
    };
    let plural = if tabs == 1 { "" } else { "s" };
    let mut said = format!("Space {name}, {tabs} tab{plural}");
    if !own && let Some(state) = space_state(ed, frame, id) {
        said = format!("{said}   {}", state.about);
    }
    let click = if own {
        "click to switch spaces"
    } else {
        "click to switch to it"
    };
    Some(format!("{said}; {click}"))
}

fn segment_echo(ed: &Editor, view: ViewId, name: &str) -> Option<String> {
    let v = ed.views.get(view)?;
    let b = ed.buffers.get(v.buffer)?;
    match name {
        "encoding" if b.file.is_some() && is_raw(b) => Some(format!(
            "{}: the file's bytes are not text in its encoding; click to reopen it in another",
            encoding::BINARY_LABEL
        )),
        "encoding" if b.file.is_some() => Some(format!(
            "Encoding: {}; click to reopen or save in another",
            encoding::label(b.meta().encoding, b.meta().bom)
        )),
        "eol" => {
            let eol = b.meta().eol;
            Some(format!(
                "Line endings: {}, {}; click to change them",
                encoding::eol_label(eol),
                encoding::eol_description(eol)
            ))
        }
        _ => {
            let (about, _) = ed.ext.get::<ModeLines>()?.abouts.get(name)?;
            let frame = crate::view::ops::locate(ed, view).map(|at| at.frame);
            let selected = frame.and_then(|frame| crate::view::ops::selected(ed, frame)) == Some(view);
            about(&SegmentCx {
                editor: ed,
                view: v,
                buffer: b,
                selected,
            })
        }
    }
}

fn wheel_on_tabs(
    ed: &mut Editor,
    frame: FrameId,
    view: ViewId,
    rows: f32,
    discrete: bool,
) -> Option<ResolvedCall> {
    use crate::command::invocation::Prefix;
    use crate::view::pointer::WHEEL_SCROLL_LINES;

    if !rows.is_finite() || rows == 0.0 {
        return None;
    }
    let previous = state(ed).tab_wheel.take();
    let mut call = ResolvedCall::mouse(ed, wheel_tab_command(rows), None, frame, view)?;
    if !discrete {
        let threshold = opt(ed, WHEEL_SCROLL_LINES, ed.views.get(view)?.buffer, view) as f32;
        let pending = previous.filter(|(f, n)| *f == frame && n.signum() == rows.signum());
        let total = rows + pending.map_or(0.0, |(_, n)| n);
        state(ed).tab_wheel = Some((frame, total % threshold));
        let steps = (total.abs() / threshold) as i64;
        if steps == 0 {
            return None;
        }
        if steps > 1 {
            call.prefix = Some(Prefix::Number(steps));
        }
    }
    Some(call)
}

impl PointerSink for ModeLinePointer {
    fn pointer(&self, cx: &mut Cx<'_>, ev: &InputEvent) -> Option<ResolvedCall> {
        if let InputEvent::Pointer {
            kind:
                PointerKind::Press {
                    button: MouseButton::Left,
                    clicks,
                },
            hit:
                Some(Hit {
                    area: HitArea::Header,
                    target: HitTarget::Segment(0),
                    view: Some(view),
                    ..
                }),
            frame,
            ..
        } = ev
            && crate::redisplay::HeaderAction::of(cx.editor(), *view).is_some()
        {
            if *clicks != 1 {
                return None;
            }
            return ResolvedCall::mouse(
                cx.editor(),
                crate::redisplay::HeaderAction::COMMAND,
                None,
                *frame,
                *view,
            );
        }
        track_hover(cx.editor(), ev);
        if let InputEvent::Wheel {
            frame,
            view: Some(view),
            rows,
            discrete,
            ..
        } = ev
            && cx.editor().ext.get::<ModeLines>().and_then(ModeLines::over_tabs) == Some(*view)
        {
            return wheel_on_tabs(cx.editor(), *frame, *view, *rows, *discrete);
        }
        if let InputEvent::Pointer {
            kind: PointerKind::Press { button, clicks },
            hit:
                Some(Hit {
                    area: HitArea::ModeLine,
                    target,
                    view: Some(view),
                    ..
                }),
            frame,
            ..
        } = ev
            && let Some(press) = pressed(cx.editor(), *view, *target, *button, *clicks)
        {
            match press {
                Press::Script(click) => cx.defer(ScriptCall {
                    cb: click,
                    args: vec![
                        Value::Handle(Handle::View(*view)),
                        Value::from(button_name(*button)),
                    ],
                    then: None,
                }),
                Press::Command(name, args) => {
                    return ResolvedCall::mouse(cx.editor(), name, args, *frame, *view);
                }
                Press::CloseMenu => {
                    if let Some((_, cancel)) = state(cx.editor()).menu.take() {
                        cancel.cancel();
                    }
                }
                Press::Nothing => {}
            }
            return None;
        }
        crate::view::pointer::Pointer.pointer(cx, ev)
    }
}

pub(super) fn button_name(button: MouseButton) -> &'static str {
    match button {
        MouseButton::Left => "left",
        MouseButton::Middle => "middle",
        MouseButton::Right => "right",
        MouseButton::Back => "back",
        MouseButton::Forward => "forward",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt::Asker;
    use crate::prompt::buffer::{self, Kind, Opening};

    #[test]
    fn entering_a_segment_after_save_shows_its_description_but_never_over_a_question() {
        crate::files::visit::tests::with_file("hover", async |t, b, _, cancel| {
            let asker = t.update(|cx| {
                let asker = Asker::focused(cx.editor(), cancel.clone()).expect("a window");
                cx.editor().show_buffer(asker.origin, b);
                cx.edit(b).expect("editable").insert(0, "x").expect("insert");
                asker
            });
            crate::files::save::save(&t.core, b, cancel).await.expect("save");
            t.update(|cx| {
                let (frame, view) = (asker.frame, asker.origin);
                let ed = cx.editor();
                let message = ed.frames[frame].echo.message.as_deref().expect("save notice");
                assert!(message.starts_with("Wrote "));
                row(ed, view, 1024, &MetricsTable::fixed(8, 20, 15)).expect("mode line");
                let targets = &state(ed).rows[&view].shown.groups.targets;
                let index = targets
                    .iter()
                    .position(|t| matches!(t, Target::Segment(name) if &**name == "eol"))
                    .expect("line endings");
                let hit = Some((view, HitTarget::Segment(u16::try_from(index).expect("segment"))));
                assert!(set_hover(ed, hit));
                let message = ed.frames[frame]
                    .echo
                    .message
                    .as_deref()
                    .expect("hover description");
                assert!(message.starts_with("Line endings: "));
                ed.message("Newer message");
                set_hover(ed, hit);
                set_hover(ed, None);
                assert_eq!(ed.frames[frame].echo.message.as_deref(), Some("Newer message"));

                let opening = Opening::new(Kind::YesNo, "Discard edits?", Default::default());
                let (id, _reply) = buffer::open(cx, &asker, opening, None).expect("a question");
                assert!(set_hover(cx.editor(), hit));
                assert!(cx.editor().frames[frame].echo.message.is_none());
                buffer::close(cx, id, None);
            });
        });
    }
}
