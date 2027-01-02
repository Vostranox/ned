// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Only tool and thought sections use the keys of `foldable-sections`. Folding keeps their bodies searchable.

use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use ned_base::{BufferId, ItemKey, Pos, SessionId, ViewId};
use ned_core::command::dispatch::run_nested;
use ned_core::command::{ArgValue, Args, CmdFlags, CommandDef, Handler, Invocation, StaticPlace};
use ned_core::decor;
use ned_core::event::hooks::HookErrors;
use ned_core::keymap::layer::{self, LayerDef, LayerWhen};
use ned_core::keymap::map::{self, Predicate};
use ned_core::keymap::resolve::KeyCtx;
use ned_core::mode::activate::set_minor;
use ned_core::prompt::annotation::cut;
use ned_core::redisplay::modeline::{self, Span};
use ned_core::redisplay::view::KeepLineVisible;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::section::Toggled;
use ned_core::section::apply::{FOLD_NAMESPACE, FRINGE_FACE, NAMESPACE};
use ned_core::section::visibility::{SECTION_MAP, ToggleItem};
use ned_core::view::pointer::OnHover;
use ned_core::view::side::style;
use ned_core::{AsyncCx, CmdError, CmdResult, Cx, Editor};
use ned_platform::path::{self, Style};
use ned_text::{
    DecorFilter, DecorKind, DecorLayer, DecorScope, Decoration, FoldPlaceholder, FringeBitmap, FringeItem,
    FringeSide, Gravity, Reveal, SelectionSet, StyledText,
};
use rustc_hash::FxHashMap;

use super::session::{self, Phase};
use super::{buffer, elicitation, permission};
use crate::composer::COMPOSER_MODE;
use crate::session::AgentState;
use crate::{composer, context, hub, notify};

const CONVERSATION: &str = "agent-conversation";
pub(super) const TRANSCRIPT: &str = "on-agent-transcript";
pub(super) const SECTION: &str = "on-agent-tool-output";

pub(super) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.keymap(TRANSCRIPT);
    let section = reg.keymap(SECTION_MAP);
    map::define(reg, SECTION, None, Some(&[section]))?;
    map::define_predicate(reg, "agents.can_stop", Predicate::Key(can_stop))?;
    map::define_predicate(reg, "agents.outside_prompt", Predicate::Key(outside_prompt))?;
    map::define_predicate(reg, "agents.prompt_up", Predicate::Key(|k| at_edge(k, true)))?;
    map::define_predicate(reg, "agents.history_down", Predicate::Key(|k| at_edge(k, false)))?;
    reg.command(CommandDef::at(
        StaticPlace::States(&[CONVERSATION]),
        "agents.prompt_up",
        "Go to the last option of a pending ACP question. Without a question, recall the previous prompt.",
        Handler::Sync(|cx, inv, _| prompt_up(cx, inv)),
    ))?;
    reg.command(
        CommandDef::at(
            StaticPlace::Internal,
            "agents.type_in_prompt",
            "Continue typing or pasting at the end of the prompt in an ACP conversation.",
            Handler::Async(|core, inv, args| Box::pin(type_in_prompt(core, inv, args))),
        )
        .with_flags(CmdFlags::YANK),
    )?;
    for (name, doc, handler) in [
        (
            "agents.previous_request",
            "Show the previous request at the top of the window in an ACP conversation.",
            Handler::Sync(|cx, inv, _| super::render::request(cx.editor(), inv, false)),
        ),
        (
            "agents.next_request",
            "Show the next request at the top of the window in an ACP conversation.",
            Handler::Sync(|cx, inv, _| super::render::request(cx.editor(), inv, true)),
        ),
    ] {
        reg.command(CommandDef::at(
            StaticPlace::Modes(&[COMPOSER_MODE]),
            name,
            doc,
            handler,
        ))?;
    }
    let keymap = reg.keymap(CONVERSATION);
    layer::register(
        reg,
        LayerDef {
            name: Arc::from(CONVERSATION),
            priority: layer::priority::SPAN - 1,
            keymap,
            when: LayerWhen::When(Predicate::Key(|k| {
                buffer::thread(k.editor(), k.buffer()).is_some()
            })),
            owner: Default::default(),
            registered: 0,
        },
    )
}

fn can_stop(k: &KeyCtx<'_>) -> bool {
    let ed = k.editor();
    let b = k.buffer();
    let Some(id) = hub::session_in(ed, b) else {
        return false;
    };
    super::sessions::busy(ed, id)
        && (empty_draft(ed, b)
            || hub::acp_ref(ed, id)
                .and_then(|link| link.turn.as_ref())
                .is_some_and(|turn| turn.cancelled)
                && super::draft::returned(ed, b).is_some())
}

pub(super) fn empty_draft(ed: &Editor, b: BufferId) -> bool {
    let Some((_, start)) = buffer::boundaries(ed, b) else {
        return false;
    };
    !context::attaching(ed, b)
        && context::attached(ed, b).is_empty()
        && ed.buffers.get(b).is_some_and(|buf| start == buf.text().len())
}

fn question(ed: &Editor, b: BufferId) -> Option<&permission::Question> {
    permission::open(ed, hub::session_in(ed, b)?)
}

/// The composer covers a whole terminal draft, but also the read-only part of an ACP conversation.
fn outside_prompt(k: &KeyCtx<'_>) -> bool {
    let ed = k.editor();
    let b = k.buffer();
    let Some(mode) = ned_core::mode::named(ed, COMPOSER_MODE) else {
        return true;
    };
    if !ed.buffers.get(b).is_some_and(|buf| buf.minors.contains(&mode)) {
        return true;
    }
    buffer::boundaries(ed, b).is_some_and(|(_, start)| {
        k.view()
            .and_then(|v| ed.views.get(v))
            .is_none_or(|view| view.sels.primary().head < start)
    })
}

fn at_edge(k: &KeyCtx<'_>, up: bool) -> bool {
    let ed = k.editor();
    let b = k.buffer();
    let Some((_, start)) = buffer::boundaries(ed, b) else {
        return false;
    };
    let Some(view) = k.view().and_then(|v| ed.views.get(v)) else {
        return false;
    };
    let head = view.sels.primary().head;
    let Some(buf) = ed.buffers.get(b) else {
        return false;
    };
    let text = buf.text();
    if up && (question(ed, b).is_some() || elicitation::last_option(ed, b).is_some()) {
        return head == start && start == text.len();
    }
    (start..=text.len()).contains(&head)
        && text.line_of(head) == text.line_of(if up { start } else { text.len() })
        && (start == text.len() || composer::showing_history(buf, start))
}

fn prompt_up(cx: &mut Cx<'_>, inv: &Invocation) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let at = if let Some(question) = question(ed, inv.buffer) {
        question.last_option(ed, inv.buffer).ok_or(CmdError::Cancelled)?
    } else if let Some(at) = elicitation::last_option(ed, inv.buffer) {
        at
    } else {
        return composer::walk(cx, inv, 1);
    };
    let view = ed.views.get_mut(inv.view).ok_or(CmdError::Cancelled)?;
    view.sels = SelectionSet::new(at);
    Ok(())
}

async fn type_in_prompt(core: AsyncCx, inv: Invocation, args: Args) -> CmdResult {
    // In a text buffer clipboard.paste also runs edit.yank.
    let name = match args.get(0) {
        Some(ArgValue::Text(_)) => "edit.self_insert",
        _ => "edit.yank",
    };
    let command = core.update(|cx| {
        super::prompt::go_to(cx, inv.buffer)?;
        cx.editor().reg.commands.id(name).ok_or(CmdError::Cancelled)
    })??;
    run_nested(&core, &inv, command, inv.origin, Some(args)).await
}

pub(super) fn setup(cx: &mut Cx<'_>, b: BufferId) -> CmdResult {
    if let Some(buffer) = cx.editor().buffers.get_mut(b) {
        buffer.ext.insert(ToggleItem(toggle));
        buffer.ext.insert(OnHover(hover));
        buffer.ext.insert(KeepLineVisible(|ed, view| {
            permission::at_point(ed, view).is_some() || elicitation::at_point(ed, view).is_some()
        }));
        buffer
            .ext
            .insert(ned_core::view::pointer::OnClick(elicitation::click));
        buffer
            .ext
            .insert(ned_core::kill::PasteImage(super::images::paste));
    }
    if let Some(mode) = ned_core::mode::named(cx.editor(), COMPOSER_MODE) {
        set_minor(cx, b, mode, true, HookErrors::Report)?;
    }
    Ok(())
}

struct Hover(Arc<str>);

fn hover(cx: &mut Cx<'_>, b: BufferId, over: Option<(ViewId, Pos)>) {
    let ed = cx.editor();
    ed.flush(b);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let old = buffer.ext.remove::<Hover>();
    let ns = ed.reg.namespaces.id("agents.tool");
    let label = over.and_then(|(_, at)| {
        let filter = DecorFilter {
            namespaces: Some(vec![ns?]),
            ..DecorFilter::default()
        };
        buffer.decor().query(at..at, &filter).find_map(|(r, _, mark)| {
            r.contains(&at)
                .then_some(*mark.data.as_ref()?.downcast_ref::<&'static str>()?)
        })
    });
    if let Some(Hover(text)) = old {
        ed.clear_echo_if(&text);
    }
    if let Some(label) = label {
        let text = Arc::<str>::from(label);
        ed.echo_progress(Arc::clone(&text));
        if let Some(buffer) = ed.buffers.get_mut(b) {
            buffer.ext.insert(Hover(text));
        }
    }
}

pub(super) fn request(ed: &mut Editor, b: BufferId, key: ItemKey) {
    let ns = decor::namespace(ed, "agents.request");
    if let Some(faces) = style::faces(ed)
        && let Some(buffer) = ed.buffers.get_mut(b)
        && let Some(range) = buffer.items.range(key)
    {
        let band = super::buffer::request_band(range.clone(), faces.current.1);
        buffer.derived().decor.replace(ns, Some(range), vec![band]);
    }
}

pub(super) fn reading(ed: &Editor, b: BufferId, range: Range<Pos>) -> bool {
    let Some(buf) = ed.buffers.get(b) else {
        return false;
    };
    ed.views.iter().any(|(_, view)| {
        view.buffer == b
            && (range.contains(&buf.text().line_range(view.layout.top().block).start)
                || view.sels.as_slice().iter().any(|s| {
                    range.contains(&s.head)
                        || view.sels.region.is_active()
                            && s.mark
                                .is_some_and(|p| p.min(s.head) < range.end && p.max(s.head) >= range.start)
                }))
    })
}

pub(super) struct Steps;

fn fold_namespace(buffer: &ned_core::buffer::Buffer, key: ItemKey) -> &'static str {
    if buffer
        .items
        .get(key)
        .and_then(|row| row.payload.as_ref())
        .is_some_and(|p| p.is::<Steps>())
    {
        "agents.steps"
    } else {
        FOLD_NAMESPACE
    }
}

/// Search may have opened the fold to show a match.
pub(super) fn folded(ed: &Editor, b: BufferId, key: ItemKey) -> bool {
    let Some(buffer) = ed.buffers.get(b) else {
        return false;
    };
    let Some(range) = buffer.items.range(key) else {
        return false;
    };
    let Some(ns) = ed.reg.namespaces.id(fold_namespace(buffer, key)) else {
        return false;
    };
    let folds = DecorFilter {
        namespaces: Some(vec![ns]),
        layer: DecorLayer::Doc,
        ..DecorFilter::default()
    };
    buffer.decor().query(range.clone(), &folds).any(|(r, _, d)| {
        range.contains(&r.start) && matches!(d.kind, DecorKind::Fold { .. } | DecorKind::Conceal { .. })
    })
}

fn toggle(ed: &mut Editor, b: BufferId, key: ItemKey, hide: Option<bool>) -> Toggled {
    let hide = hide.unwrap_or_else(|| !folded(ed, b, key));
    draw_section(ed, b, key, if hide { Fold::Closed } else { Fold::Open });
    if hide { Toggled::Hidden } else { Toggled::Shown }
}

fn columns(ed: &Editor, b: BufferId) -> usize {
    ed.views
        .iter()
        .filter(|(_, v)| v.buffer == b)
        .map(|(_, v)| v.layout.text_cols())
        .filter(|&w| w > 0)
        .min()
        .unwrap_or(80) as usize
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Fold {
    Open,
    Closed,
    /// Default visibility until the reader opens or closes the section.
    Preview(u32),
}

#[derive(Default)]
pub(super) struct Folds {
    cols: usize,
    // Heading bytes and visibility. Only headings that may cross the edge need redrawing.
    headings: FxHashMap<ItemKey, (usize, Fold)>,
}

fn previous_fold(ed: &Editor, b: BufferId, key: ItemKey) -> Option<Fold> {
    ed.buffers
        .get(b)
        .and_then(|buf| buf.ext.get::<Folds>())
        .and_then(|folds| folds.headings.get(&key))
        .map(|&(_, fold)| fold)
}

/// Decide before replacing the body, while any search-revealed fold is still visible.
pub(super) fn section_fold(ed: &Editor, b: BufferId, key: ItemKey, body: Range<Pos>, preview: u32) -> Fold {
    match previous_fold(ed, b, key) {
        Some(Fold::Open) => Fold::Open,
        Some(Fold::Closed) if body.is_empty() || folded(ed, b, key) => Fold::Closed,
        _ if reading(ed, b, body) => Fold::Open,
        Some(Fold::Closed) => Fold::Closed,
        _ => Fold::Preview(preview),
    }
}

pub(super) fn resize(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let changed: Vec<_> = ed
        .views
        .iter()
        .filter_map(|(_, v)| {
            let folds = ed.buffers.get(v.buffer)?.ext.get::<Folds>()?;
            let width = columns(ed, v.buffer);
            (width != folds.cols).then_some((v.buffer, width))
        })
        .collect();
    for (b, width) in changed {
        ed.flush(b);
        let Some(folds) = ed.buffers.get_mut(b).and_then(|buf| buf.ext.get_mut::<Folds>()) else {
            continue;
        };
        if width == folds.cols {
            continue;
        }
        let min = std::mem::replace(&mut folds.cols, width).min(width);
        let redraw: Vec<_> = folds
            .headings
            .iter()
            .filter_map(|(&key, &(bytes, fold))| (fold != Fold::Open && bytes >= min).then_some((key, fold)))
            .collect();
        for (key, fold) in redraw {
            draw_section(ed, b, key, fold);
        }
    }
    let mut conversations = Vec::new();
    for view in ned_core::view::ops::visible_windows(ed) {
        if let Some(v) = ed.views.get(view)
            && buffer::thread(ed, v.buffer).is_some()
            && !conversations.contains(&v.buffer)
        {
            conversations.push(v.buffer);
        }
    }
    for b in conversations {
        super::markdown::resize(cx, b);
    }
}

/// Hide only the prefix. Copy and file lookup still read the full name from the heading.
fn title_paths(title: &str, dir: &Path) -> Vec<(Range<usize>, &'static str)> {
    let mut paths = Vec::new();
    if !title.contains(['/', '\\']) {
        return paths;
    }
    let style = Style::HOST;
    let title = path::shown_in(title, style);
    let dir = path::shown(dir);
    let home = ned_platform::dirs::home();
    let home = home.as_deref().map(path::shown);
    let mut end = 0;
    for (before, _) in title.match_indices([' ', '\'', '"', '`', '(', '[', '=']) {
        let start = before + 1;
        if start < end {
            continue;
        }
        let name = &title[start..];
        if let Some(rest) = path::below_in(name, &dir, style).and_then(|s| s.strip_prefix('/')) {
            end = title.len() - rest.len();
            paths.push((start..end, ""));
        } else if let Some(rest) = home.as_deref().and_then(|h| path::below_in(name, h, style)) {
            end = title.len() - rest.len();
            paths.push((start..end, "~"));
        }
    }
    paths
}

/// Hidden path prefixes still count toward the byte offset of the ellipsis.
fn clip_title(title: &str, paths: &[(Range<usize>, &str)], width: usize) -> Option<usize> {
    let mut visible = String::new();
    let mut from = 0;
    for (range, replacement) in paths {
        visible.push_str(&title[from..range.start]);
        visible.push_str(replacement);
        from = range.end;
    }
    visible.push_str(&title[from..]);
    let short = cut(&visible, width);
    if short == visible {
        return None;
    }
    let mut at = short.strip_suffix('…')?.len();
    for (range, replacement) in paths {
        if at <= range.start {
            break;
        }
        at += range.len() - replacement.len();
    }
    Some(at)
}

/// The reader may already have toggled a heading before its first body chunk.
pub(super) fn draw(ed: &mut Editor, b: BufferId, key: ItemKey) {
    let fold = previous_fold(ed, b, key).unwrap_or(Fold::Preview(0));
    draw_section(ed, b, key, fold);
}

pub(super) fn draw_section(ed: &mut Editor, b: BufferId, key: ItemKey, fold: Fold) {
    let hide = fold != Fold::Open;
    let preview = match fold {
        Fold::Preview(lines) => lines,
        _ => 0,
    };
    let Some(buffer) = ed.buffers.get(b) else { return };
    let name = fold_namespace(buffer, key);
    let folds = decor::namespace(ed, name);
    let cols = columns(ed, b);
    let (Some(marks), Some(face)) = (ed.reg.namespaces.id(NAMESPACE), ed.reg.faces.id(FRINGE_FACE)) else {
        return;
    };
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let Some(range) = buffer.items.range(key) else {
        return;
    };
    let text = buffer.text();
    let line = text.line_of(range.start);
    let head = text.line_range(line);
    let body = head.end + 1..range.end;
    let full = text.slice(head.clone()).to_cow();
    let paths = title_paths(&full, &buffer.dir);
    let clipped = if hide && name == FOLD_NAMESPACE && head.len() >= cols {
        clip_title(&full, &paths, cols.saturating_sub(1)).map(|at| head.start + at..head.end)
    } else {
        None
    };
    let from = text.line_range(line.saturating_add(1 + preview)).start;
    let mark_end = text.grapheme_next(range.start);
    if name == FOLD_NAMESPACE {
        let state = buffer.ext.get_or_default::<Folds>();
        if state.headings.is_empty() {
            state.cols = cols;
        }
        state.headings.insert(key, (head.len(), fold));
    }
    let decoration = |range, kind| Decoration {
        range,
        kind,
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Right, Gravity::Left),
        evaporate: true,
        data: None,
    };
    let mut heading = Vec::new();
    for (at, prefix) in paths {
        if clipped
            .as_ref()
            .is_some_and(|clip| head.start + at.end > clip.start)
        {
            break;
        }
        let replacement = (!prefix.is_empty()).then(|| StyledText::plain(prefix, None));
        heading.push(decoration(
            head.start + at.start..head.start + at.end,
            DecorKind::Conceal { replacement },
        ));
    }
    let mut hidden = Vec::new();
    if !body.is_empty() || clipped.is_some() {
        if let Some(at) = clipped {
            hidden.push(decoration(
                at,
                DecorKind::Conceal {
                    replacement: Some(StyledText::plain("…", Some(face))),
                },
            ));
        }
        let bitmap = if hide && (from < body.end || !hidden.is_empty()) {
            FringeBitmap::FoldCollapsed
        } else {
            FringeBitmap::FoldExpanded
        };
        let mark = DecorKind::Fringe {
            side: FringeSide::Left,
            item: FringeItem {
                bitmap,
                face,
                priority: 0,
            },
        };
        heading.push(decoration(range.start..mark_end, mark));
        if hide && from < body.end {
            let fold = DecorKind::Fold {
                placeholder: FoldPlaceholder::None,
                reveal: Reveal::OnSearch,
            };
            hidden.push(decoration(from..body.end, fold));
        }
    }
    let decor = buffer.derived().decor;
    decor.replace(marks, Some(head), heading);
    decor.replace(folds, Some(range), hidden);
}

pub(super) fn tool_faces(
    ed: &mut Editor,
    b: BufferId,
    key: ItemKey,
    state: AgentState,
    label: &'static str,
    command: bool,
    diff: Option<(&super::permission::Lines, u32)>,
) {
    let ns = decor::namespace(ed, "agents.tool");
    let Some(faces) = notify::faces(ed) else { return };
    let code = ed.reg.faces.id("markdown-preview-code");
    let (plus_face, minus_face) = ed
        .ext
        .get::<ned_git_ui::diff_look::LookFaces>()
        .map_or((faces.done, faces.error), |f| (f.stat_added, f.stat_removed));
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let Some(range) = buffer.items.range(key) else {
        return;
    };
    let text = buffer.text();
    let line = text.line_of(range.start);
    let end = text.line_range(line).end;
    let mark_end = text.grapheme_next(range.start);
    let face = if state == AgentState::Working {
        faces.spinner
    } else {
        faces.of(state)
    };
    let mut mark = Decoration::highlight(range.start..mark_end, face);
    mark.data = Some(Arc::new(label));
    let mut marks = vec![mark];
    if command && let Some(face) = code {
        marks.push(Decoration::highlight(mark_end + 1..end, face));
    }
    if let Some((diff, script_lines)) = diff {
        let plus = format!("+{}", diff.added);
        let minus = format!("-{}", diff.removed);
        let Some(added) = end.checked_sub(minus.len() + 1 + plus.len()) else {
            return;
        };
        marks.push(Decoration::highlight(added..added + plus.len(), plus_face));
        marks.push(Decoration::highlight(end - minus.len()..end, minus_face));
        let body = text.line_range(line + 1 + script_lines).start;
        for (r, patch) in &diff.spans {
            if let Some(face) = patch.props.face {
                marks.push(Decoration::highlight(body + r.start..body + r.end, face));
            }
        }
    }
    buffer.derived().decor.replace(ns, Some(range), marks);
}

struct ContextUsed(u128);

pub(super) fn clear_status(ed: &mut Editor, b: BufferId) {
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.ext.remove::<ContextUsed>();
    }
    modeline::set_process(ed, b, Vec::new());
}

pub(super) fn usage(ed: &mut Editor, id: SessionId, used: u64, size: u64) {
    let Some(b) = session::buffer_of(ed, id) else {
        return;
    };
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.ext.remove::<ContextUsed>();
        if size > 0 {
            let size = u128::from(size);
            buffer
                .ext
                .insert(ContextUsed((u128::from(used) * 100 + size / 2) / size));
        }
    }
    mode_line(ed, b, id);
}

/// The process segment drops secondary spans first in a narrow window.
pub(super) fn mode_line(ed: &mut Editor, b: BufferId, id: SessionId) {
    let Some(link) = hub::acp_ref(ed, id) else { return };
    let state = match link.phase {
        Phase::Ended => {
            clear_status(ed, b);
            return;
        }
        _ if hub::was_killed(ed, id) => "stopping",
        Phase::Starting => "working",
        Phase::LoggingIn | Phase::LoginTerminal(_) => "waiting",
        Phase::Ready if link.turn.as_ref().is_some_and(|turn| turn.stop_timed_out) => "unresponsive",
        Phase::Ready => match hub::state_of(ed, id) {
            Some(AgentState::Working) => "working",
            Some(AgentState::Blocked) => "waiting",
            _ => return modeline::set_process(ed, b, Vec::new()),
        },
    };
    let mut spans = vec![Span::new(format!("{} {state}", link.adapter.label), &[])];
    if let Some(ContextUsed(percent)) = ed.buffers.get(b).and_then(|buf| buf.ext.get()) {
        spans.push(Span::new(format!("  {percent}% context"), &[]));
    }
    for span in &mut spans {
        span.elide = true;
    }
    if state == "working" {
        modeline::set_running_process(ed, b, spans);
    } else {
        modeline::set_process(ed, b, spans);
    }
}
